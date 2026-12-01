// SPDX-License-Identifier: AGPL-3.0-only
use super::Error;
use crate::orchestrator::file_state::{regular, Access};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs::File, io::Read, path::PathBuf};

type Generations = BTreeMap<String, [u8; 16]>;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
    plan: [u8; 32],
    attempt: [u8; 16],
    generations: Option<Generations>,
}

pub(super) struct Journal {
    directory: PathBuf,
    record: Record,
    _lock: File,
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
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err("missing candidate journal".into());
            }
            Err(e) => return Err(e.into()),
        };
        if record.plan != plan {
            return Err("candidate journal belongs to a different deployment plan".into());
        }
        let journal = Self {
            directory,
            record,
            _lock: lock,
        };
        if !staging {
            journal.confirmed_generations()?;
            return Ok(journal);
        }
        // Also establishes durability if an earlier process exited after rename.
        journal.persist()?;
        File::open(
            journal
                .directory
                .parent()
                .ok_or("journal requires a parent directory")?,
        )?
        .sync_all()?;
        Ok(journal)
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

    pub fn confirm(&mut self, actual: Generations) -> Result<(), Error> {
        if let Some(expected) = &self.record.generations {
            if expected != &actual {
                return Err("confirmed candidate generations have changed".into());
            }
            return Ok(());
        }
        self.record.generations = Some(actual);
        self.persist()
    }

    fn persist(&self) -> Result<(), Error> {
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        serde_json::to_writer(&mut file, &self.record)?;
        file.as_file().sync_all()?;
        file.persist(self.directory.join("stage.json"))?;
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }
}
