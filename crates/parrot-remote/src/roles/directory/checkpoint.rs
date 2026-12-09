use super::history::{Domain, Floors, Retirement};
use super::nodes::{CompactNodes, Nodes, PackedEntry};
mod blocks;
use super::DirectoryState;
use super::{ownership, request, DirCmd, DirEntry, DirectoryApplyError, DirectoryRequestStatus};
use crate::raft::{LogEntry, RaftSnapshot};
pub(super) use blocks::encode_compressed;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    io::Write,
};

pub(super) const MAX_BYTES: usize = 16 * 1024 * 1024;
type RequestKey = (String, String);
type RequestResult = ([u8; 32], DirectoryRequestStatus);
pub(super) type Requests = HashMap<RequestKey, RequestResult>;
pub(super) struct Recovered {
    pub floors: Floors,
    pub sm: DirectoryState<CompactNodes>,
    pub requests: Requests,
    pub ownership: ownership::State,
}
#[derive(Serialize, Deserialize)]
struct Image<
    Nodes = Vec<(String, DirEntry)>,
    Borders = Vec<(String, String)>,
    Keys = Vec<(String, Vec<String>)>,
    RequestEntries = Vec<(RequestKey, RequestResult)>,
    Ownership = ownership::checkpoint::Image,
> {
    version: u8,
    index: u64,
    term: u64,
    revision: u64,
    nodes: Nodes,
    borders: Borders,
    keys: Keys,
    requests: RequestEntries,
    ownership: Ownership,
}
// Counting is independent of entry order. Only allocate the sort index once
// the complete image fits, and release it before sorting the next collection.
struct Entries<'a, K, V> {
    map: &'a HashMap<K, V>,
    ordered: bool,
}
impl<K: Ord + Serialize, V: Serialize> Serialize for Entries<'_, K, V> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.ordered {
            let mut entries: Vec<_> = self.map.iter().collect();
            entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
            serializer.collect_seq(entries)
        } else {
            serializer.collect_seq(self.map.iter())
        }
    }
}
pub(super) trait CheckpointNodes {
    fn serialize_entries<S: serde::Serializer>(
        &self,
        ordered: bool,
        serializer: S,
    ) -> Result<S::Ok, S::Error>;
}
impl CheckpointNodes for HashMap<String, DirEntry> {
    fn serialize_entries<S: serde::Serializer>(
        &self,
        ordered: bool,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        Entries { map: self, ordered }.serialize(serializer)
    }
}
impl CheckpointNodes for CompactNodes {
    fn serialize_entries<S: serde::Serializer>(
        &self,
        ordered: bool,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        if ordered {
            let mut entries: Vec<_> = self.entries().collect();
            entries.sort_unstable_by_key(|(node, _)| *node);
            serializer.collect_seq(entries)
        } else {
            serializer.collect_seq(self.entries())
        }
    }
}
impl Serialize for PackedEntry<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        struct Endpoints<'a>(&'a str);
        impl Serialize for Endpoints<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                use serde::ser::SerializeSeq;
                let endpoints = self.0.split_terminator('\0');
                let mut seq = serializer.serialize_seq(Some(endpoints.clone().count()))?;
                for endpoint in endpoints {
                    seq.serialize_element(endpoint)?;
                }
                seq.end()
            }
        }
        (Endpoints(self.endpoints), self.version, 3600u32).serialize(serializer)
    }
}
struct NodeEntries<'a, N>(Option<&'a N>, bool);
impl<N: CheckpointNodes> Serialize for NodeEntries<'_, N> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Some(nodes) => nodes.serialize_entries(self.1, serializer),
            None => serializer.collect_seq(std::iter::empty::<()>()),
        }
    }
}
pub(super) fn encode<N: CheckpointNodes>(
    index: u64,
    term: u64,
    sm: &DirectoryState<N>,
    requests: &Requests,
    ownership: &ownership::State,
    floors: &Floors,
) -> Result<Vec<u8>, DirectoryApplyError> {
    encode_image(index, term, sm, requests, ownership, floors, true)
}

fn encode_image<N: CheckpointNodes>(
    index: u64,
    term: u64,
    sm: &DirectoryState<N>,
    requests: &Requests,
    ownership: &ownership::State,
    floors: &Floors,
    include_nodes: bool,
) -> Result<Vec<u8>, DirectoryApplyError> {
    let bounds = floors.capture();
    let ownership = ownership.capture();
    let write_image = |ordered, mut writer: &mut dyn Write| {
        let image = Image {
            version: if bounds.is_empty() { 1 } else { 2 },
            index,
            term,
            revision: sm.version,
            nodes: NodeEntries(include_nodes.then_some(&sm.nodes), ordered),
            borders: Entries {
                map: &sm.borders,
                ordered,
            },
            keys: Entries {
                map: &sm.key_index,
                ordered,
            },
            requests: Entries {
                map: requests,
                ordered,
            },
            ownership: &ownership,
        };
        let config = bincode::config::standard();
        if bounds.is_empty() {
            bincode::serde::encode_into_std_write(image, &mut writer, config)
        } else {
            bincode::serde::encode_into_std_write((image, &bounds), &mut writer, config)
        }
    };
    let mut size = Counter(0);
    write_image(false, &mut size).map_err(|_| DirectoryApplyError::Capacity)?;
    let mut bytes = Vec::with_capacity(size.0);
    write_image(true, &mut bytes)
        .map_err(|error| DirectoryApplyError::Invalid(error.to_string()))?;
    Ok(bytes)
}
fn invalid() -> DirectoryApplyError {
    DirectoryApplyError::Invalid("inconsistent directory snapshot".into())
}
fn ordered<K: Ord, V>(entries: &[(K, V)]) -> bool {
    entries.windows(2).all(|pair| pair[0].0 < pair[1].0)
}
pub(super) fn decode(snapshot: &RaftSnapshot) -> Result<Recovered, DirectoryApplyError> {
    if snapshot.data.len() > MAX_BYTES {
        return Err(DirectoryApplyError::Capacity);
    }
    if snapshot.data.first() == Some(&3) {
        blocks::decode_compressed(snapshot)
    } else {
        decode_image(snapshot.index, snapshot.term, &snapshot.data, true)
    }
}

fn decode_image(
    index: u64,
    term: u64,
    data: &[u8],
    allow_nodes: bool,
) -> Result<Recovered, DirectoryApplyError> {
    let limits = parrot_api::message::RemoteDecodeLimits {
        max_payload_bytes: MAX_BYTES,
        max_values: 2 * MAX_BYTES,
        max_depth: 24,
    };
    use parrot_api::message::serde_remote_deserialize_with_limits as decode;
    let mut floors = Floors::default();
    let image: Image = match data.first() {
        Some(1) => decode(data, limits).map_err(DirectoryApplyError::Invalid)?,
        Some(2) => {
            let (image, bounds): (Image, Vec<Retirement>) =
                decode(data, limits).map_err(DirectoryApplyError::Invalid)?;
            if bounds.is_empty()
                || !bounds
                    .windows(2)
                    .all(|p| (p[0].domain, &p[0].client) < (p[1].domain, &p[1].client))
            {
                return Err(invalid());
            }
            for bound in bounds {
                bound.validate()?;
                floors.advance(bound)?;
            }
            image
        }
        _ => return Err(invalid()),
    };
    if image.index != index
        || image.term != term
        || image.index == 0
        || image.term == 0
        || image.revision > image.index
        || (!allow_nodes && !image.nodes.is_empty())
        || !ordered(&image.nodes)
        || !ordered(&image.borders)
        || !ordered(&image.keys)
        || !ordered(&image.requests)
    {
        return Err(invalid());
    }
    let mut nodes = CompactNodes::default();
    for (node, entry) in image.nodes {
        restore_node(&mut nodes, node, entry, image.revision)?;
    }
    for (prefix, node) in &image.borders {
        DirCmd::BorderDeclare {
            prefix: prefix.clone(),
            node: node.clone(),
        }
        .encode()?;
    }
    for (key, nodes) in &image.keys {
        DirCmd::KeyAggregate {
            key: key.clone(),
            nodes: nodes.clone(),
        }
        .encode()?;
    }
    let mut positions = HashSet::new();
    let mut revisions = HashSet::new();
    for ((client, id), (_, status)) in &image.requests {
        request::identity(client, id)?;
        let DirectoryRequestStatus::Applied {
            index,
            term,
            revision,
        } = status
        else {
            return Err(invalid());
        };
        if floors.retired(Domain::Directory, client, id)
            || *index == 0
            || *index > image.index
            || *term == 0
            || *term > image.term
            || *revision == 0
            || *revision > image.revision
            || !positions.insert(*index)
            || !revisions.insert(*revision)
        {
            return Err(invalid());
        }
    }
    let ownership = image.ownership.restore(image.index, image.term)?;
    ownership.check_window_scopes(&floors)?;
    ownership.check_positions(&mut positions)?;
    Ok(Recovered {
        floors,
        sm: DirectoryState {
            nodes,
            borders: image.borders.into_iter().collect(),
            key_index: image.keys.into_iter().collect(),
            version: image.revision,
        },
        requests: image.requests.into_iter().collect(),
        ownership,
    })
}
fn restore_node(
    nodes: &mut CompactNodes,
    node: String,
    entry: DirEntry,
    revision: u64,
) -> Result<(), DirectoryApplyError> {
    if entry.version == 0 || entry.version > revision || entry.ttl_s != 3600 {
        return Err(invalid());
    }
    let cmd = DirCmd::Upsert {
        node,
        endpoints: entry.endpoints,
    };
    cmd.validate_encoded_size()?;
    if let DirCmd::Upsert { node, endpoints } = cmd {
        nodes.upsert(node, endpoints, entry.version);
    }
    Ok(())
}

pub(super) fn validate_replay(
    snapshot: Option<&RaftSnapshot>,
    entries: &[LogEntry],
) -> Result<(), String> {
    let recovered = snapshot
        .map(decode)
        .transpose()
        .map_err(|error| error.to_string())?;
    let mut revision = recovered.as_ref().map_or(0, |state| state.sm.version);
    let (mut known, mut floors): (HashSet<_>, Floors) = recovered
        .map_or_else(Default::default, |state| {
            (state.requests.into_keys().collect(), state.floors)
        });
    for entry in entries {
        let changes = match request::decode(&entry.cmd).map_err(|error| error.to_string())? {
            request::StoredCommand::ReadBarrier => false,
            request::StoredCommand::Ownership(r) => {
                if let Some((scope, _, _)) = ownership::window::parts(&r.id) {
                    floors
                        .reserve_window(scope, &r.client)
                        .map_err(|e| e.to_string())?;
                }
                false
            }
            request::StoredCommand::Plain(_) => true,
            request::StoredCommand::Request(request) => {
                !floors.retired(Domain::Directory, &request.client, &request.id)
                    && known.insert((request.client, request.id))
            }
            request::StoredCommand::Retire(retirement) => {
                floors.advance(retirement).map_err(|e| e.to_string())?;
                false
            }
        };
        revision = revision
            .checked_add(u64::from(changes))
            .ok_or_else(|| DirectoryApplyError::RevisionExhausted.to_string())?;
    }
    Ok(())
}
struct Counter(usize);
impl Write for Counter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > MAX_BYTES - self.0 {
            return Err(std::io::Error::other("directory snapshot capacity"));
        }
        self.0 += bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::DirectorySm;
    use super::*;
    use crate::raft::StateMachine;

    fn image() -> Image {
        let mut sm = DirectorySm::default();
        sm.apply(
            &DirCmd::Upsert {
                node: "worker".into(),
                endpoints: vec!["mem://worker".into()],
            }
            .encode()
            .unwrap(),
        )
        .unwrap();
        let requests = HashMap::from([(
            ("client".into(), "request".into()),
            (
                [1; 32],
                DirectoryRequestStatus::Applied {
                    index: 1,
                    term: 1,
                    revision: 1,
                },
            ),
        )]);
        let bytes = encode(
            3,
            2,
            &sm,
            &requests,
            &ownership::State::default(),
            &Floors::default(),
        )
        .unwrap();
        bincode::serde::decode_from_slice(&bytes, bincode::config::standard())
            .unwrap()
            .0
    }

    #[test]
    fn retirement_image_rejects_duplicate_or_invalid_floors_and_visible_retired_requests() {
        fn bound(domain: Domain, client: &str, through: &str) -> Retirement {
            Retirement {
                domain,
                client: client.into(),
                through: through.into(),
            }
        }
        for case in 0..7 {
            let mut image = image();
            image.version = 2;
            let floors = match case {
                0 => vec![],
                1 => vec![
                    bound(Domain::Ownership, "c", "1"),
                    bound(Domain::Directory, "c", "1"),
                ],
                2 => vec![
                    bound(Domain::Directory, "c", "1"),
                    bound(Domain::Directory, "c", "2"),
                ],
                3 => vec![bound(Domain::Ownership, "c", "")],
                4 => vec![bound(Domain::Directory, "client", "request")],
                _ => vec![
                    bound(Domain::Directory, "c", "1"),
                    bound(Domain::Ownership, "c", "1"),
                ],
            };
            let mut data =
                bincode::serde::encode_to_vec((image, floors), bincode::config::standard())
                    .unwrap();
            if case == 5 {
                data.push(0);
            }
            let snapshot = RaftSnapshot {
                index: 3,
                term: 2,
                data,
            };
            let result = decode(&snapshot);
            assert_eq!(result.is_ok(), case == 6, "case {case}");
            if let Ok(restored) = result {
                assert_eq!(
                    encode(
                        3,
                        2,
                        &restored.sm,
                        &restored.requests,
                        &restored.ownership,
                        &restored.floors
                    )
                    .unwrap(),
                    snapshot.data
                );
            }
        }
    }
    #[test]
    fn checkpoint_encoding_is_canonical_and_rejects_inconsistent_application_images() {
        let original = image();
        let bytes = bincode::serde::encode_to_vec(&original, bincode::config::standard()).unwrap();
        let snapshot = RaftSnapshot {
            index: 3,
            term: 2,
            data: bytes.clone(),
        };
        let restored = decode(&snapshot).unwrap();
        assert_eq!(
            encode(
                3,
                2,
                &restored.sm,
                &restored.requests,
                &restored.ownership,
                &restored.floors
            )
            .unwrap(),
            bytes
        );
        for case in 0..14 {
            let mut image = image();
            match case {
                0 => image.version = 2,
                1 => image.index = 4,
                2 => image.term = 3,
                3 => image.revision = 0,
                4 => image.nodes[0].1.version = 0,
                5 => image.nodes[0].1.version = 2,
                6 => image.nodes[0].1.ttl_s = 0,
                7 => image.nodes.push(image.nodes[0].clone()),
                8 => image.borders.push((String::new(), "worker".into())),
                9 => image.keys.push(("key".into(), vec!["worker".into(); 4097])),
                10 => image.requests[0].1 .1 = DirectoryRequestStatus::Unknown,
                11 => {
                    image.requests[0].1 .1 = DirectoryRequestStatus::Applied {
                        index: 4,
                        term: 1,
                        revision: 1,
                    }
                }
                12 => {
                    image.requests[0].1 .1 = DirectoryRequestStatus::Applied {
                        index: 1,
                        term: 3,
                        revision: 1,
                    }
                }
                _ => image.requests.push(image.requests[0].clone()),
            }
            let data = bincode::serde::encode_to_vec(image, bincode::config::standard()).unwrap();
            assert!(
                decode(&RaftSnapshot {
                    index: 3,
                    term: 2,
                    data
                })
                .is_err(),
                "case {case}"
            );
        }
    }
}

#[cfg(test)]
#[path = "checkpoint_encoding_tests.rs"]
mod encoding_tests;
