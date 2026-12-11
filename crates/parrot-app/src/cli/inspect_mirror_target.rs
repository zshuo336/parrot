// SPDX-License-Identifier: AGPL-3.0-only
use super::{next_path, Error};
use parrot_remote::mirror_control::{
    target_journal::{inspect_dispatch, inspect_target, DispatchIntent, TargetInspection},
    MirrorSessionId, MirrorTarget,
};
use serde::Deserialize;
use std::{collections::BTreeMap, ffi::OsString, io::Read};

const USAGE: &str =
    "parrot-app inspect-mirror-target --directory <target-directory> --scope <json-file> [--source-directory <source-directory>]";

pub(super) async fn compact(args: impl Iterator<Item = OsString>, mode: Mode) -> Result<(), Error> {
    use parrot_remote::mirror_control::{path_journal, path_target, target_journal};
    let OfflineArgs {
        directory, node, ..
    } = offline_args(args, false)?;
    let report = tokio::task::spawn_blocking(move || match mode {
        Mode::Path => path_journal::compact(&directory, &node),
        Mode::PathTarget => path_target::compact(&directory, &node),
        Mode::Target => target_journal::compact_target(&directory, &node),
        Mode::Dispatch => target_journal::compact_dispatch(&directory, &node),
    })
    .await??;
    println!("{}", serde_json::to_string(&report)?);
    Ok(())
}
struct OfflineArgs {
    directory: std::path::PathBuf,
    node: String,
    proof: Option<(std::path::PathBuf, String)>,
}
fn offline_args(
    mut args: impl Iterator<Item = OsString>,
    require_proof: bool,
) -> Result<OfflineArgs, Error> {
    let usage = if require_proof {
        "archive-mirror-dispatch requires --directory <source-directory> --node <source-node> --target-directory <target-directory> --target-node <target-node>"
    } else {
        "offline receipt maintenance requires --directory <receipt-directory> --node <owner-node>"
    };
    let (mut directory, mut node) = (None, None);
    let (mut target_directory, mut target_node) = (None, None);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--directory") if directory.is_none() => {
                directory = Some(next_path(&mut args, "--directory")?)
            }
            Some("--node") if node.is_none() => {
                node = Some(args.next().ok_or(usage)?.into_string().map_err(|_| usage)?)
            }
            Some("--target-directory") if require_proof && target_directory.is_none() => {
                target_directory = Some(next_path(&mut args, "--target-directory")?)
            }
            Some("--target-node") if require_proof && target_node.is_none() => {
                target_node = Some(args.next().ok_or(usage)?.into_string().map_err(|_| usage)?)
            }
            _ => return Err(usage.into()),
        }
    }
    let directory = directory.ok_or(usage)?;
    let node = node.ok_or(usage)?;
    let proof = if require_proof {
        Some((target_directory.ok_or(usage)?, target_node.ok_or(usage)?))
    } else {
        None
    };
    Ok(OfflineArgs {
        directory,
        node,
        proof,
    })
}
pub(super) async fn archive(args: impl Iterator<Item = OsString>, mode: Mode) -> Result<(), Error> {
    let OfflineArgs {
        directory,
        node,
        proof,
    } = offline_args(args, matches!(mode, Mode::Dispatch))?;
    let report = tokio::task::spawn_blocking(move || -> Result<String, Error> {
        use parrot_remote::mirror_control::{path_journal, path_target, target_journal};
        Ok(match mode {
            Mode::Path => {
                serde_json::to_string(&path_journal::archive_settled(&directory, &node)?)?
            }
            Mode::PathTarget => {
                serde_json::to_string(&path_target::archive_drained(&directory, &node)?)?
            }
            Mode::Target => {
                serde_json::to_string(&target_journal::archive_target(&directory, &node)?)?
            }
            Mode::Dispatch => {
                let (target_dir, target_node) = proof.ok_or("missing target journal")?;
                serde_json::to_string(&target_journal::archive_dispatch(
                    &directory,
                    &node,
                    &target_dir,
                    &target_node,
                )?)?
            }
        })
    })
    .await??;
    println!("{report}");
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Scope {
    pub(super) slot: MirrorSessionId,
    pub(super) target: MirrorTarget,
}

fn reconcile(
    dispatches: &BTreeMap<u64, DispatchIntent>,
    target: &TargetInspection,
) -> BTreeMap<u64, &'static str> {
    let mut result = BTreeMap::new();
    for (&cid, intent) in dispatches {
        let state = match target.deliveries.get(&cid) {
            None => "source_only",
            Some(receipt)
                if intent.type_key != receipt.type_key
                    || intent.payload_sha256 != receipt.payload_sha256 =>
            {
                "conflict"
            }
            Some(receipt) if receipt.admitted => "target_admitted",
            Some(_) => "target_intent",
        };
        result.insert(cid, state);
    }
    for cid in target.deliveries.keys() {
        result.entry(*cid).or_insert("target_only");
    }
    result
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Target,
    Dispatch,
    Path,
    PathTarget,
}

pub(super) async fn execute(
    mut args: impl Iterator<Item = OsString>,
    mode: Mode,
) -> Result<(), Error> {
    let usage = match mode {
        Mode::Target => USAGE,
        Mode::Dispatch => {
            "parrot-app inspect-mirror-dispatch --directory <source-directory> --scope <json-file>"
        }
        Mode::Path => {
            "parrot-app inspect-mirror-path --directory <source-directory> --scope <json-file>"
        }
        Mode::PathTarget => "parrot-app inspect-mirror-path-target --directory <target-directory> --scope <json-file> [--source-directory <source-directory>]",
    };
    let (mut directory, mut scope, mut source_directory) = (None, None, None);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--directory") if directory.is_none() => {
                directory = Some(next_path(&mut args, "--directory")?)
            }
            Some("--scope") if scope.is_none() => scope = Some(next_path(&mut args, "--scope")?),
            Some("--source-directory")
                if matches!(mode, Mode::Target | Mode::PathTarget)
                    && source_directory.is_none() =>
            {
                source_directory = Some(next_path(&mut args, "--source-directory")?)
            }
            _ => return Err(usage.into()),
        }
    }
    let directory = directory.ok_or(usage)?;
    let scope = scope.ok_or(usage)?;
    let result = tokio::task::spawn_blocking(move || -> Result<_, Error> {
        let mut bytes = Vec::new();
        std::fs::File::open(scope)?
            .take(65537)
            .read_to_end(&mut bytes)?;
        if bytes.len() > 65536 {
            return Err("mirror scope exceeds 64 KiB".into());
        }
        if mode == Mode::PathTarget {
            use parrot_remote::mirror_control::{path_journal,path_target};
            let scope = serde_json::from_slice(&bytes)?;
            let target = path_target::inspect(&directory,&scope)?;
            if let Some(directory) = source_directory {
                let source=path_journal::inspect_path(&directory,&scope)?;
                let mut reconciliation=BTreeMap::new();
                for (group, history) in &source {
                    let states=reconciliation.entry(*group).or_insert_with(BTreeMap::new);
                    for (cid, intent) in &history.deliveries {
                        let state=match target.get(group).and_then(|rows| rows.get(cid)) {
                            None=>"source_only",
                            Some(row) if row.type_key!=intent.type_key ||row.payload_sha256!=intent.payload_sha256 || matches!((row.mailbox,intent.mailbox),(Some(a),Some(b)) if a!=b) => "conflict",
                            Some(row) if row.drained=>"target_drained",
                            Some(row) if row.admitted=>"target_admitted",
                            Some(_)=>"target_intent",
                        };
                        states.insert(*cid,state);
                    }
                }
                for (group,rows) in &target {
                    let states=reconciliation.entry(*group).or_insert_with(BTreeMap::new);
                    for cid in rows.keys() {states.entry(*cid).or_insert("target_only");}
                }
                return Ok(serde_json::json!({"scope":scope,"target":target,"source":source,"reconciliation":reconciliation}));
            }
            return Ok(serde_json::json!({"scope":scope,"target":target}));
        }
        if mode == Mode::Path {
            let scope = serde_json::from_slice(&bytes)?;
            let groups = parrot_remote::mirror_control::path_journal::inspect_path(&directory, &scope)?;
            return Ok(serde_json::json!({"scope":scope, "groups":groups}));
        }
        let Scope { slot, target } = serde_json::from_slice(&bytes)?;
        if mode == Mode::Dispatch {
            let dispatches = inspect_dispatch(&directory, slot, target.clone())?;
            return Ok(serde_json::json!({"slot":slot, "target":target, "dispatches":dispatches}));
        }
        let inspection = inspect_target(&directory, &target.address.node, slot, target.clone())?;
        if let Some(directory) = source_directory {
            let dispatches = inspect_dispatch(&directory, slot, target.clone())?;
            let reconciliation = reconcile(&dispatches, &inspection);
            return Ok(serde_json::json!({"slot":slot, "target":target, "inspection":inspection, "dispatches":dispatches, "reconciliation":reconciliation}));
        }
        Ok(serde_json::json!({"slot":slot, "target":target, "inspection":inspection}))
    })
    .await??;
    println!("{result}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use parrot_remote::mirror_control::target_journal::TargetDelivery;

    #[test]
    fn joint_inspection_requires_both_identities_type_and_payload_for_admission() {
        let mut source = BTreeMap::new();
        let mut target = TargetInspection::default();
        for cid in 1..=6 {
            if cid != 6 {
                source.insert(
                    cid,
                    DispatchIntent {
                        correlation: cid,
                        type_key: "increment".into(),
                        payload_sha256: "a".into(),
                    },
                );
            }
            if cid != 5 {
                target.deliveries.insert(
                    cid,
                    TargetDelivery {
                        correlation: cid,
                        type_key: if cid == 3 { "get" } else { "increment" }.into(),
                        payload_sha256: if cid == 4 { "b" } else { "a" }.into(),
                        admitted: cid != 2,
                    },
                );
            }
        }
        assert_eq!(
            reconcile(&source, &target),
            BTreeMap::from([
                (1, "target_admitted"),
                (2, "target_intent"),
                (3, "conflict"),
                (4, "conflict"),
                (5, "source_only"),
                (6, "target_only"),
            ])
        );
    }
}
