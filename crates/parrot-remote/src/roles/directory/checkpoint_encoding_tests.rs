// SPDX-License-Identifier: AGPL-3.0-only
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
        assert_eq!(restored.sm, sm);
        assert_eq!(restored.requests, requests);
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
