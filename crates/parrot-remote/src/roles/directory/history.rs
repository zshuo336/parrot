// SPDX-License-Identifier: AGPL-3.0-only
use super::{request, DirectoryApplyError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(super) const MAGIC: &[u8] = b"\xffDIR\x03";
// Floors are permanent. Reserve a slot on the first write as well as an
// explicit retirement, so a full group can always advance an existing floor.
pub(super) const MAX_WINDOW_SCOPES: usize = 4096;

#[derive(Clone, Copy, Hash, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(super) enum Domain {
    Directory,
    Ownership,
    ShardWrites([u8; 32]),
}

#[derive(Serialize, Deserialize)]
pub(super) struct Retirement {
    pub domain: Domain,
    pub client: String,
    pub through: String,
}
impl Retirement {
    pub fn validate(&self) -> Result<(), DirectoryApplyError> {
        request::identity(&self.client, &self.through)?;
        if matches!(self.domain, Domain::ShardWrites(_))
            && !super::ownership::window::is_epoch(&self.through)
        {
            return Err(DirectoryApplyError::Invalid(
                "invalid shard write window".into(),
            ));
        }
        Ok(())
    }
    pub fn encode(&self) -> Result<Vec<u8>, DirectoryApplyError> {
        self.validate()?;
        let mut bytes = MAGIC.to_vec();
        bincode::serde::encode_into_std_write(self, &mut bytes, bincode::config::standard())
            .map_err(|e| DirectoryApplyError::Invalid(e.to_string()))?;
        Ok(bytes)
    }
    pub fn decode(payload: &[u8]) -> Result<Self, DirectoryApplyError> {
        let entry: Self = parrot_api::message::serde_remote_deserialize_with_limits(
            payload,
            parrot_api::message::RemoteDecodeLimits {
                max_payload_bytes: 2048,
                max_depth: 8,
                max_values: 64,
            },
        )
        .map_err(DirectoryApplyError::Invalid)?;
        entry.validate()?;
        Ok(entry)
    }
}

#[derive(Default)]
pub(super) struct Floors {
    bounds: BTreeMap<Domain, BTreeMap<String, String>>,
    window_scopes: usize,
}
impl Floors {
    pub fn free_window_slots(&self) -> usize {
        MAX_WINDOW_SCOPES - self.window_scopes
    }
    pub fn contains(&self, domain: Domain, client: &str) -> bool {
        self.bounds
            .get(&domain)
            .is_some_and(|m| m.contains_key(client))
    }
    pub fn retired(&self, domain: Domain, client: &str, id: &str) -> bool {
        self.bounds
            .get(&domain)
            .and_then(|clients| clients.get(client))
            .is_some_and(|floor| id <= floor.as_str())
    }
    pub fn ownership_retired(&self, client: &str, id: &str) -> bool {
        if id.starts_with('\x01') {
            return false;
        }
        match super::ownership::window::parts(id) {
            Some((scope, epoch, _)) => self.retired(Domain::ShardWrites(scope), client, epoch),
            None => self.retired(Domain::Ownership, client, id),
        }
    }
    pub fn reserve_window(
        &mut self,
        scope: [u8; 32],
        client: &str,
    ) -> Result<(), DirectoryApplyError> {
        let domain = Domain::ShardWrites(scope);
        if !self.contains(domain, client) {
            self.advance(Retirement {
                domain,
                client: client.into(),
                through: "0000000000000000".into(),
            })?;
        }
        Ok(())
    }
    pub fn advance(&mut self, entry: Retirement) -> Result<bool, DirectoryApplyError> {
        if self.retired(entry.domain, &entry.client, &entry.through) {
            return Ok(false);
        }
        if matches!(entry.domain, Domain::ShardWrites(_))
            && !self.contains(entry.domain, &entry.client)
        {
            if self.free_window_slots() == 0 {
                return Err(DirectoryApplyError::Capacity);
            }
            self.window_scopes += 1;
        }
        let floors = self.bounds.entry(entry.domain).or_default();
        floors.insert(entry.client, entry.through);
        Ok(true)
    }
    pub fn capture(&self) -> Vec<Retirement> {
        self.bounds
            .iter()
            .flat_map(|(&domain, map)| {
                map.iter().map(move |(client, through)| Retirement {
                    domain,
                    client: client.clone(),
                    through: through.clone(),
                })
            })
            .collect()
    }
}
