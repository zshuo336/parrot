// SPDX-License-Identifier: AGPL-3.0-only
use super::Error;
use crate::orchestrator::file_state::{regular, Access};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io::Write;
use std::{collections::BTreeMap, fs::File, io::Read, path::PathBuf};

type Generations = BTreeMap<String, [u8; 16]>;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
    plan: [u8; 32],
    attempt: [u8; 16],
    generations: Option<Generations>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    activation: Option<Decision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    activation_sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retiring: Option<bool>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    id: [u8; 16],
    digest: [u8; 32],
    sources: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    routes: Option<Box<super::RouteIntent>>,
}

pub(super) struct Journal {
    record: Record,
    storage: Storage,
    requested_routes: Option<Box<super::RouteIntent>>,
}

enum Storage {
    File { directory: PathBuf, _lock: File },
    Directory(Box<super::super::inbox_authority::ElectedRegister>),
}

impl Journal {
    pub fn open(directory: PathBuf, plan: [u8; 32], staging: bool) -> Result<Self, Error> {
        let directory = directory.canonicalize()?;
        let lock = regular(&directory.join("stage.lock"), Access::Lock)?;
        lock.try_lock()
            .map_err(|e| format!("candidate journal lock: {e}"))?;
        let path = directory.join("stage.json");
        let record = match std::fs::symlink_metadata(&path) {
            Ok(_) => {
                let file = regular(&path, Access::Read)?;
                const MAX_BYTES: u64 = 8 * 1024 * 1024;
                if file.metadata()?.len() > MAX_BYTES {
                    return Err("oversized candidate journal".into());
                }
                serde_json::from_reader(file.take(MAX_BYTES))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && staging => Record {
                plan,
                attempt: *uuid::Uuid::new_v4().as_bytes(),
                generations: None,
                activation: None,
                activation_sequence: None,
                retiring: None,
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err("missing candidate journal".into());
            }
            Err(e) => return Err(e.into()),
        };
        if record.plan != plan {
            return Err("candidate journal belongs to a different deployment plan".into());
        }
        if staging {
            Self::write_file(&directory, &record)?;
            File::open(
                directory
                    .parent()
                    .ok_or("journal requires a parent directory")?,
            )?
            .sync_all()?;
        }
        let journal = Self {
            record,
            storage: Storage::File {
                directory,
                _lock: lock,
            },
            requested_routes: None,
        };
        if !staging {
            journal.confirmed_generations()?;
        }
        Ok(journal)
    }

    pub(super) async fn replicated(
        register: super::super::inbox_authority::ElectedRegister,
        bytes: Option<Vec<u8>>,
        plan: [u8; 32],
        manifest: &crate::AppManifest,
        command: &super::Command,
    ) -> Result<Self, Error> {
        let staging = matches!(command, super::Command::Stage);
        let record = match bytes {
            Some(data) => serde_json::from_slice::<Record>(&data)?,
            None if staging => Record {
                plan,
                attempt: *uuid::Uuid::new_v4().as_bytes(),
                generations: None,
                activation: None,
                activation_sequence: None,
                retiring: None,
            },
            None => return Err("missing candidate journal in Directory".into()),
        };
        if record.plan != plan {
            return Err("Directory journal belongs to a different deployment plan".into());
        }
        if record.retiring == Some(true) && !matches!(command, super::Command::Retire) {
            return Err("Directory release is retiring".into());
        }
        let mut journal = Self {
            record,
            storage: Storage::Directory(Box::new(register)),
            requested_routes: None,
        };
        if staging {
            // Bound the largest future JSON record before creating any remote component.
            let generations = manifest
                .components
                .iter()
                .map(|c| (c.name.clone(), [255; 16]))
                .collect();
            let largest = Record {
                plan: [255; 32],
                attempt: [255; 16],
                generations: Some(generations),
                retiring: Some(true),
                activation_sequence: Some(u64::MAX),
                activation: Some(Decision {
                    id: [255; 16],
                    digest: [255; 32],
                    sources: manifest.components.iter().map(|c| c.name.clone()).collect(),
                    routes: None,
                }),
            };
            if serde_json::to_vec(&largest)?.len()
                > parrot_remote::roles::directory::ownership::MAX_VALUE_BYTES
            {
                return Err("release exceeds Directory journal capacity".into());
            }
            journal.persist().await?;
        } else {
            journal.confirmed_generations()?;
        }
        Ok(journal)
    }

    pub async fn begin_retirement(&mut self) -> Result<(), Error> {
        if self.has_pending_activation() {
            return Err("finish the pending activation before retiring this release".into());
        }
        if matches!(self.storage, Storage::Directory(_)) && self.record.retiring != Some(true) {
            self.record.retiring = Some(true);
            self.persist().await?;
        }
        Ok(())
    }

    pub fn attempt(&self) -> ([u8; 16], bool) {
        (self.record.attempt, self.record.generations.is_some())
    }

    pub fn confirmed_generations(&self) -> Result<&Generations, Error> {
        self.record
            .generations
            .as_ref()
            .ok_or_else(|| "candidate journal has not been confirmed".into())
    }

    pub fn has_pending_activation(&self) -> bool {
        self.record.activation.is_some()
    }

    pub(super) fn select_routes(
        &mut self,
        requested: Option<super::RouteIntent>,
        resume: bool,
    ) -> Result<Option<super::RouteIntent>, Error> {
        let pending = self.record.activation.as_ref();
        if resume {
            let decision = pending.ok_or("no pending activation to resume")?;
            return Ok(decision.routes.as_deref().cloned());
        }
        if let Some(stored) = pending.and_then(|decision| decision.routes.as_deref()) {
            if requested.as_ref() != Some(stored) {
                return Err(
                    "release routes differ from the pending activation; use --resume".into(),
                );
            }
        }
        if pending.is_none() && matches!(self.storage, Storage::Directory(_)) {
            self.requested_routes = requested.clone().map(Box::new);
        }
        Ok(requested)
    }

    pub async fn confirm(&mut self, actual: Generations) -> Result<(), Error> {
        if let Some(expected) = &self.record.generations {
            if expected != &actual {
                return Err("confirmed candidate generations have changed".into());
            }
            return Ok(());
        }
        self.record.generations = Some(actual);
        self.persist().await
    }

    pub async fn finish_activation(&mut self) -> Result<(), Error> {
        if self.record.activation.take().is_some() {
            self.persist().await?;
        }
        Ok(())
    }

    async fn persist(&mut self) -> Result<(), Error> {
        match &mut self.storage {
            Storage::Directory(register) => {
                register.save(serde_json::to_vec(&self.record)?).await?;
                Ok(())
            }
            Storage::File { directory, .. } => {
                let directory = directory.clone();
                let record = self.record.clone();
                tokio::task::spawn_blocking(move || Self::write_file(&directory, &record)).await?
            }
        }
    }

    fn write_file(directory: &std::path::Path, record: &Record) -> Result<(), Error> {
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(&mut file, record)?;
        file.as_file().sync_all()?;
        file.persist(directory.join("stage.json"))?;
        File::open(directory)?.sync_all()?;
        Ok(())
    }
}

#[async_trait::async_trait]
impl crate::orchestrator::ActivationJournal for Journal {
    async fn wiring_permit(
        &self,
        peer: &parrot_remote::system::ComponentPeer,
    ) -> Result<Option<parrot_remote::admin_v2::WiringPermit>, String> {
        match &self.storage {
            Storage::Directory(register) => {
                let fence = parrot_remote::admin_v2::WiringFence {
                    attempt: self.record.attempt,
                    epoch: register.current_epoch()?,
                };
                let permit = peer
                    .request_wiring_permit(fence)
                    .await
                    .map_err(|e| e.to_string())?;
                // The participant's timer must already be running when we attest the lease.
                register.confirm_wiring_lease()?;
                Ok(Some(permit))
            }
            Storage::File { .. } => Ok(None),
        }
    }
    fn pending_source(&self, component: &str) -> bool {
        self.record
            .activation
            .as_ref()
            .is_some_and(|a| a.sources.contains(component))
    }
    fn ordered(&self) -> bool {
        matches!(self.storage, Storage::Directory(_))
            || self.record.activation_sequence.is_some()
            || self.record.activation.is_some()
    }
    async fn decide(
        &mut self,
        groups: &BTreeMap<&str, Vec<parrot_remote::component_instance::ComponentWiring>>,
    ) -> Result<[u8; 16], String> {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        serde_json::to_writer(&mut hash, &(self.record.plan, self.record.attempt, groups))
            .map_err(|e| e.to_string())?;
        let digest = hash.finalize().into();
        let sources = groups
            .values()
            .flatten()
            .map(|w| w.source.component.clone())
            .collect();
        if self.record.activation.is_none() {
            let sequence = self
                .record
                .activation_sequence
                .unwrap_or(0)
                .checked_add(1)
                .ok_or("activation sequence exhausted")?;
            let mut id = *uuid::Uuid::new_v4().as_bytes();
            id[..8].copy_from_slice(&sequence.to_be_bytes());
            self.record.activation_sequence = Some(sequence);
            self.record.activation = Some(Decision {
                id,
                digest,
                sources,
                routes: self.requested_routes.take(),
            });
        }
        let decision = self.record.activation.as_ref().expect("pending activation");
        if decision.digest != digest {
            return Err("resolved wiring differs from the pending activation decision".into());
        }
        let id = decision.id;
        self.persist().await.map_err(|e| e.to_string())?;
        Ok(id)
    }
    fn published(&self, node: &str) -> Result<(), String> {
        let mut out = std::io::stdout().lock();
        writeln!(out, "published activation wiring on {node}")
            .and_then(|()| out.flush())
            .map_err(|e| e.to_string())
    }
}
