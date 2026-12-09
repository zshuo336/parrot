// SPDX-License-Identifier: AGPL-3.0-only
use super::DirEntry;
use std::{
    borrow::Borrow,
    collections::{HashMap, HashSet},
    hash::{Hash, Hasher},
};

// Only the state machine supplies records. Packing relies on the command
// limits and on the rejection of control characters (including NUL).
pub(super) trait Nodes: Default {
    fn upsert(&mut self, node: String, endpoints: Vec<String>, version: u64);
    fn remove_node(&mut self, node: &str);
    fn lookup(&self, node: &str) -> Option<DirEntry>;
    fn revision(&self, node: &str) -> Option<u64>;
    fn node_count(&self) -> usize;
}

impl Nodes for HashMap<String, DirEntry> {
    fn upsert(&mut self, node: String, endpoints: Vec<String>, version: u64) {
        let entry = self.entry(node).or_insert_with(|| DirEntry {
            endpoints: Vec::new(),
            version,
            ttl_s: 3600,
        });
        entry.endpoints = endpoints;
        entry.version = version;
    }
    fn remove_node(&mut self, node: &str) {
        self.remove(node);
    }
    fn lookup(&self, node: &str) -> Option<DirEntry> {
        self.get(node).cloned()
    }
    fn revision(&self, node: &str) -> Option<u64> {
        self.get(node).map(|entry| entry.version)
    }
    fn node_count(&self) -> usize {
        self.len()
    }
}

/// Node registrations stored in one allocation per node, including all endpoints.
#[derive(Debug, Clone, Default)]
pub struct CompactNodes {
    records: HashSet<Record>,
}

// The first two bytes give the UTF-8 key length. The version follows the key.
// A standard bincode varint stores the revision. NUL separates nonempty endpoints.
#[derive(Clone, Debug)]
struct Record(Box<[u8]>);

impl Record {
    fn new(node: &str, endpoints: &[String], version: u64) -> Self {
        let key_len = u16::try_from(node.len()).expect("validated directory key length");
        let mut revision = [0; 9];
        let width = bincode::encode_into_slice(version, &mut revision, bincode::config::standard())
            .expect("nine bytes hold any u64 varint");
        let capacity = 2
            + node.len()
            + width
            + endpoints.iter().map(String::len).sum::<usize>()
            + endpoints.len().saturating_sub(1);
        let mut bytes = Vec::with_capacity(capacity);
        bytes.extend_from_slice(&key_len.to_le_bytes());
        bytes.extend_from_slice(node.as_bytes());
        bytes.extend_from_slice(&revision[..width]);
        for (i, endpoint) in endpoints.iter().enumerate() {
            if i != 0 {
                bytes.push(0);
            }
            bytes.extend_from_slice(endpoint.as_bytes());
        }
        Self(bytes.into_boxed_slice())
    }

    fn key_end(&self) -> usize {
        2 + usize::from(u16::from_le_bytes([self.0[0], self.0[1]]))
    }

    fn key(&self) -> &[u8] {
        &self.0[2..self.key_end()]
    }

    fn version_and_width(&self) -> (u64, usize) {
        bincode::decode_from_slice(&self.0[self.key_end()..], bincode::config::standard())
            .expect("stored revision")
    }
    fn view(&self) -> PackedEntry<'_> {
        let payload = &self.0[self.key_end()..];
        let (version, width) = self.version_and_width();
        PackedEntry {
            version,
            endpoints: std::str::from_utf8(&payload[width..]).expect("stored UTF-8 endpoints"),
        }
    }
}

pub(super) struct PackedEntry<'a> {
    pub version: u64,
    pub endpoints: &'a str,
}
impl PackedEntry<'_> {
    fn to_owned(&self) -> DirEntry {
        DirEntry {
            version: self.version,
            ttl_s: 3600,
            endpoints: self
                .endpoints
                .split_terminator('\0')
                .map(str::to_owned)
                .collect(),
        }
    }
}

impl CompactNodes {
    pub(super) fn entries(&self) -> impl ExactSizeIterator<Item = (&str, PackedEntry<'_>)> {
        self.records.iter().map(|r| {
            (
                std::str::from_utf8(r.key()).expect("stored UTF-8 node"),
                r.view(),
            )
        })
    }
    pub(super) fn materialize(&self) -> HashMap<String, DirEntry> {
        self.entries()
            .map(|(k, e)| (k.to_owned(), e.to_owned()))
            .collect()
    }
}

impl Borrow<[u8]> for Record {
    fn borrow(&self) -> &[u8] {
        self.key()
    }
}
impl Hash for Record {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key().hash(state);
    }
}
impl PartialEq for Record {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}
impl Eq for Record {}

impl Nodes for CompactNodes {
    fn upsert(&mut self, node: String, endpoints: Vec<String>, version: u64) {
        self.records
            .replace(Record::new(&node, &endpoints, version));
    }
    fn remove_node(&mut self, node: &str) {
        self.records.remove(node.as_bytes());
    }
    fn lookup(&self, node: &str) -> Option<DirEntry> {
        self.records
            .get(node.as_bytes())
            .map(|r| r.view().to_owned())
    }
    fn revision(&self, node: &str) -> Option<u64> {
        self.records
            .get(node.as_bytes())
            .map(|r| r.version_and_width().0)
    }
    fn node_count(&self) -> usize {
        self.records.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raft::{ManualClock, StateMachine};
    use crate::roles::directory::{DirCmd, DirectoryShards};
    use crate::roles::directory::{DirQuery, DirectorySm, DirectoryState};
    use std::sync::Arc;

    #[test]
    fn compact_commands_preserve_the_full_node_domain_and_reject_invalid_updates() {
        let mut compact = DirectoryState::<CompactNodes>::default();
        let mut original = DirectorySm::default();
        let key = "界".repeat(341) + "k";
        let endpoint = "界".repeat(1365) + "e";
        let query = DirQuery::Resolve {
            prefix_or_node: key.clone(),
        };
        for (base, endpoints) in [
            (249, vec![]),
            (250, vec!["β".into(), "a".into(), "β".into()]),
            (u16::MAX as u64, vec![endpoint]),
            (u32::MAX as u64, vec!["q".to_owned(); 4096]),
            (u64::MAX - 1, vec!["end".into()]),
        ] {
            compact.version = base;
            original.version = base;
            let bytes = DirCmd::Upsert {
                node: key.clone(),
                endpoints: endpoints.clone(),
            }
            .encode()
            .unwrap();
            original.apply(&bytes).unwrap();
            compact.apply(&bytes).unwrap();
            let found = compact.query(&query).unwrap();
            assert_eq!(found.endpoints, endpoints);
            assert_eq!(found.version, base + 1);
            assert_eq!(found.ttl_s, 3600);
            assert_eq!(original.query(&query), Some(found));
            assert_eq!(compact.nodes.node_count(), 1);
        }
        let previous = compact.query(&query);
        for bad in [vec![String::new()], vec!["a\0b".into()]] {
            let invalid = DirCmd::Upsert {
                node: key.clone(),
                endpoints: bad,
            };
            let bytes =
                bincode::serde::encode_to_vec(invalid, bincode::config::standard()).unwrap();
            assert!(compact.apply(&bytes).is_err());
            assert_eq!(compact.query(&query), previous);
        }
        let remove = DirCmd::Remove { node: key }.encode().unwrap();
        assert!(compact.apply(&remove).is_err()); // exhausted revision
        compact.version = 10;
        compact.apply(&remove).unwrap();
        assert!(compact.query(&query).is_none());
        assert_eq!(compact.nodes.node_count(), 0);
    }

    #[test]
    fn compact_shards_remove_remote_border_and_service_key_references() {
        let clock = Arc::new(ManualClock::new());
        let mut shards = DirectoryShards::new_compact(4, clock.clone());
        clock.advance(1400);
        for s in shards.shards.values_mut() {
            s.raft.tick();
        }
        let node = "node".to_owned();
        let prefix = "parrot://border".to_owned();
        let key = "service".to_owned();
        let queries = [
            DirQuery::Resolve {
                prefix_or_node: node.clone(),
            },
            DirQuery::BorderFor {
                prefix: prefix.clone(),
            },
            DirQuery::NodesForKey { key: key.clone() },
        ];
        for cmd in [
            DirCmd::Upsert {
                node: node.clone(),
                endpoints: vec!["mem://origin".into()],
            },
            DirCmd::BorderDeclare {
                prefix,
                node: node.clone(),
            },
            DirCmd::KeyAggregate {
                key,
                nodes: vec![node.clone()],
            },
        ] {
            shards.propose(&cmd).unwrap();
        }
        assert_eq!(shards.apply_committed_all().unwrap(), 3);
        for q in &queries {
            assert!(shards.query_checked(q).unwrap().is_some());
        }
        shards.propose(&DirCmd::Remove { node }).unwrap();
        assert_eq!(shards.apply_committed_all().unwrap(), 4);
        assert_eq!(shards.total_nodes(), 0);
        for q in &queries {
            assert!(shards.query_checked(q).unwrap().is_none());
        }
    }
}
