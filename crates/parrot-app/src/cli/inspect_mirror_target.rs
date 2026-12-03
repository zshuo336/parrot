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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    slot: MirrorSessionId,
    target: MirrorTarget,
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

pub(super) async fn execute(
    mut args: impl Iterator<Item = OsString>,
    dispatch_only: bool,
) -> Result<(), Error> {
    let usage = if dispatch_only {
        "parrot-app inspect-mirror-dispatch --directory <source-directory> --scope <json-file>"
    } else {
        USAGE
    };
    let (mut directory, mut scope, mut source_directory) = (None, None, None);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--directory") if directory.is_none() => {
                directory = Some(next_path(&mut args, "--directory")?)
            }
            Some("--scope") if scope.is_none() => scope = Some(next_path(&mut args, "--scope")?),
            Some("--source-directory") if !dispatch_only && source_directory.is_none() => {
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
        let Scope { slot, target } = serde_json::from_slice(&bytes)?;
        if dispatch_only {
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
