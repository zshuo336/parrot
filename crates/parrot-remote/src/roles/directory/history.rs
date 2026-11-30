// SPDX-License-Identifier: AGPL-3.0-only
use super::{request, DirectoryApplyError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(super) const MAGIC: &[u8] = b"\xffDIR\x03";

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(super) enum Domain {
    Directory,
    Ownership,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Retirement {
    pub domain: Domain,
    pub client: String,
    pub through: String,
}
impl Retirement {
    pub fn encode(&self) -> Result<Vec<u8>, DirectoryApplyError> {
        request::identity(&self.client, &self.through)?;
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
                max_values: 16,
            },
        )
        .map_err(DirectoryApplyError::Invalid)?;
        request::identity(&entry.client, &entry.through)?;
        Ok(entry)
    }
}

#[derive(Default)]
pub(super) struct Floors {
    directory: BTreeMap<String, String>,
    ownership: BTreeMap<String, String>,
}
impl Floors {
    pub fn retired(&self, domain: Domain, client: &str, id: &str) -> bool {
        let floors = match domain {
            Domain::Directory => &self.directory,
            Domain::Ownership => &self.ownership,
        };
        floors.get(client).is_some_and(|floor| id <= floor.as_str())
    }
    pub fn advance(&mut self, entry: Retirement) -> bool {
        if self.retired(entry.domain, &entry.client, &entry.through) {
            return false;
        }
        let floors = match entry.domain {
            Domain::Directory => &mut self.directory,
            Domain::Ownership => &mut self.ownership,
        };
        floors.insert(entry.client, entry.through);
        true
    }
    pub fn capture(&self) -> Vec<Retirement> {
        [
            (Domain::Directory, &self.directory),
            (Domain::Ownership, &self.ownership),
        ]
        .into_iter()
        .flat_map(|(domain, map)| {
            map.iter().map(move |(client, through)| Retirement {
                domain,
                client: client.clone(),
                through: through.clone(),
            })
        })
        .collect()
    }
}
