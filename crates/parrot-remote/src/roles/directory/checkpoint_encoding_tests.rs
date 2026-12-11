// SPDX-License-Identifier: AGPL-3.0-only
use super::super::DirectorySm;
use super::*;

#[test]
fn every_directory_collection_retains_its_canonical_v1_and_v2_bytes() {
    let mut sm = DirectorySm::default();
    let mut requests = Requests::new();
    let mut floors = Floors::default();
    let ownership = ownership::State::default();
    let mut original: Image = Image {
        version: 1,
        index: 42,
        term: 7,
        revision: 3,
        nodes: vec![],
        borders: vec![],
        keys: vec![],
        requests: vec![],
        ownership: ownership.capture(),
    };
    sm.version = original.revision;
    for (key, revision) in [("a", 1), ("m", 2), ("z", 3)] {
        let entry = DirEntry {
            endpoints: vec![format!("tcp://{key}:2"), format!("tcp://{key}:1")],
            version: revision,
            ttl_s: 3600,
        };
        original.nodes.push((key.into(), entry));
        original.borders.push((key.into(), key.into()));
        original
            .keys
            .push((key.into(), vec!["z".into(), "a".into()]));
        original.requests.push((
            ("writer".into(), key.into()),
            (
                [revision as u8; 32],
                DirectoryRequestStatus::Applied {
                    index: revision,
                    term: 7,
                    revision,
                },
            ),
        ));
    }
    sm.nodes.extend(original.nodes.iter().rev().cloned());
    sm.borders.extend(original.borders.iter().rev().cloned());
    sm.key_index.extend(original.keys.iter().rev().cloned());
    requests.extend(original.requests.iter().rev().cloned());
    let mut compact = DirectoryState::<CompactNodes> {
        borders: sm.borders.clone(),
        key_index: sm.key_index.clone(),
        version: sm.version,
        ..Default::default()
    };
    for (node, entry) in &sm.nodes {
        super::super::nodes::Nodes::upsert(
            &mut compact.nodes,
            node.clone(),
            entry.endpoints.clone(),
            entry.version,
        );
    }
    let config = bincode::config::standard();
    for version in [1, 2] {
        original.version = version;
        let expected = if version == 1 {
            bincode::serde::encode_to_vec(&original, config).unwrap()
        } else {
            floors
                .advance(Retirement {
                    domain: Domain::Directory,
                    client: "old".into(),
                    through: "9".into(),
                })
                .unwrap();
            bincode::serde::encode_to_vec((&original, floors.capture()), config).unwrap()
        };
        let actual = encode(42, 7, &sm, &requests, &ownership, &floors).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(
            encode(42, 7, &compact, &requests, &ownership, &floors).unwrap(),
            expected
        );
        let restored = decode(&RaftSnapshot {
            index: 42,
            term: 7,
            data: actual,
        })
        .unwrap();
        assert_eq!(restored.sm.nodes.materialize(), sm.nodes);
        assert_eq!(restored.sm.borders, sm.borders);
        assert_eq!(restored.sm.key_index, sm.key_index);
        assert_eq!(restored.sm.version, sm.version);
        assert_eq!(restored.requests, requests);
        let bytes =
            blocks::encode_compressed(42, 7, &compact, &requests, &ownership, &floors).unwrap();
        let recovered = decode(&RaftSnapshot {
            index: 42,
            term: 7,
            data: bytes,
        })
        .unwrap();
        assert_eq!(recovered.sm.nodes.materialize(), sm.nodes);
        assert_eq!(recovered.sm.borders, sm.borders);
        assert_eq!(recovered.sm.key_index, sm.key_index);
        assert_eq!(recovered.requests, requests);
        assert_eq!(
            recovered.floors.retired(Domain::Directory, "old", "9"),
            version == 2
        );
        assert!(!recovered.floors.retired(Domain::Directory, "old", "A"));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn oversized_node_snapshot_rejects_without_duplicating_resident_payloads() {
    // VmHWM is process-wide. Isolate the measurement from parallel tests and
    // from peak allocations made earlier in this test binary.
    const CHILD: &str = "PARROT_CHECKPOINT_MEMORY_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let test = "roles::directory::checkpoint::encoding_tests::oversized_node_snapshot_rejects_without_duplicating_resident_payloads";
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("snapshot_rejection_peak_kib="),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    fn peak_kib() -> usize {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        status
            .lines()
            .find_map(|s| s.strip_prefix("VmHWM:"))
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    }
    let mut sm = DirectorySm::default();
    for i in 0..8192 {
        sm.nodes.insert(
            format!("node-{i}"),
            DirEntry {
                endpoints: vec!["x".repeat(4096)],
                version: 1,
                ttl_s: 3600,
            },
        );
    }
    sm.version = 1;
    let before = peak_kib();
    let result = encode(
        1,
        1,
        &sm,
        &Requests::new(),
        &ownership::State::default(),
        &Floors::default(),
    );
    let extra = peak_kib().saturating_sub(before);
    assert_eq!(result, Err(DirectoryApplyError::Capacity));
    assert_eq!(sm.nodes.len(), 8192);
    println!("snapshot_rejection_peak_kib={extra}");
    assert!(extra < 8 * 1024, "rejecting the image added {extra} KiB");
}

#[test]
fn compressed_blocks_validate_frame_boundaries_counts_and_order() {
    let mut sm = DirectoryState::<CompactNodes>::default();
    sm.version = 1;
    let encode = |sm: &DirectoryState<CompactNodes>| {
        blocks::encode_compressed(
            1,
            1,
            sm,
            &Requests::default(),
            &ownership::State::default(),
            &Floors::default(),
        )
        .unwrap()
    };
    let recover = |data| {
        decode(&RaftSnapshot {
            index: 1,
            term: 1,
            data,
        })
    };
    let empty = encode(&sm);
    assert_eq!(recover(empty.clone()).unwrap().sm.nodes.node_count(), 0);

    for i in 0..120 {
        sm.nodes.upsert(
            format!("节点-{i:03}"),
            vec!["π".repeat(1600), format!("本地-{i}")],
            1,
        );
    }
    let bytes = encode(&sm);
    assert_eq!(
        recover(bytes.clone()).unwrap().sm.nodes.materialize(),
        sm.nodes.materialize()
    );
    let start = empty.len();
    let size = u32::from_le_bytes(bytes[start..start + 4].try_into().unwrap()) as usize;
    let split = start + 4 + size;
    assert!(split < bytes.len());
    let second = &bytes[split..];
    let mut reversed = bytes[..start].to_vec();
    reversed.extend_from_slice(second);
    reversed.extend_from_slice(&bytes[start..split]);
    assert!(recover(reversed).is_err());
    let mut duplicate = bytes.clone();
    duplicate.extend_from_slice(second);
    duplicate[5..9].copy_from_slice(&240u32.to_le_bytes());
    assert!(recover(duplicate).is_err());
    for n in [0, 1, 5, 9, start - 1, split - 1, split, bytes.len() - 1] {
        assert!(recover(bytes[..n].to_vec()).is_err());
    }
    for (offset, len) in [
        (1, u32::MAX),
        (5, u32::MAX),
        (5, 119),
        (5, 121),
        (start, 0),
        (start, u32::MAX),
    ] {
        let mut bad = bytes.clone();
        bad[offset..offset + 4].copy_from_slice(&len.to_le_bytes());
        assert!(recover(bad).is_err());
    }
}

#[test]
fn compressed_blocks_validate_restored_revision_and_ttl() {
    let sm = DirectoryState::<CompactNodes> {
        version: 7,
        ..Default::default()
    };
    let prefix = blocks::encode_compressed(
        7,
        2,
        &sm,
        &Requests::default(),
        &ownership::State::default(),
        &Floors::default(),
    )
    .unwrap();
    for (revision, ttl, valid) in [
        (7u64, 3600u32, true),
        (8, 3600, false),
        (0, 3600, false),
        (7, 3599, false),
    ] {
        let row = bincode::serde::encode_to_vec(
            (
                "节点",
                DirEntry {
                    version: revision,
                    ttl_s: ttl,
                    endpoints: vec!["α".into(), "β".into()],
                },
            ),
            bincode::config::standard(),
        )
        .unwrap();
        let mut raw = (row.len() as u32).to_le_bytes().to_vec();
        raw.extend_from_slice(&row);
        let compressed = zstd::bulk::compress(&raw, 1).unwrap();
        let mut data = prefix.clone();
        data[5..9].copy_from_slice(&1u32.to_le_bytes());
        data.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        data.extend_from_slice(&compressed);
        assert_eq!(
            decode(&RaftSnapshot {
                index: 7,
                term: 2,
                data
            })
            .is_ok(),
            valid
        );
    }
}
