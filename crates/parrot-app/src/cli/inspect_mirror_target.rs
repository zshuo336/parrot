// SPDX-License-Identifier: AGPL-3.0-only
use super::{next_path, Error};
use parrot_remote::mirror_control::{
    target_journal::inspect_target, MirrorSessionId, MirrorTarget,
};
use serde::Deserialize;
use std::{ffi::OsString, io::Read};

const USAGE: &str =
    "parrot-app inspect-mirror-target --directory <node-receipt-directory> --scope <json-file>";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    slot: MirrorSessionId,
    target: MirrorTarget,
}

pub(super) async fn execute(mut args: impl Iterator<Item = OsString>) -> Result<(), Error> {
    let (mut directory, mut scope) = (None, None);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--directory") if directory.is_none() => {
                directory = Some(next_path(&mut args, "--directory")?)
            }
            Some("--scope") if scope.is_none() => scope = Some(next_path(&mut args, "--scope")?),
            _ => return Err(USAGE.into()),
        }
    }
    let directory = directory.ok_or(USAGE)?;
    let scope = scope.ok_or(USAGE)?;
    let result = tokio::task::spawn_blocking(move || -> Result<_, Error> {
        let mut bytes = Vec::new();
        std::fs::File::open(scope)?
            .take(65537)
            .read_to_end(&mut bytes)?;
        if bytes.len() > 65536 {
            return Err("mirror scope exceeds 64 KiB".into());
        }
        let Scope { slot, target } = serde_json::from_slice(&bytes)?;
        let inspection = inspect_target(&directory, &target.address.node, slot, target.clone())?;
        Ok(serde_json::json!({"slot":slot, "target":target, "inspection":inspection}))
    })
    .await??;
    println!("{result}");
    Ok(())
}
