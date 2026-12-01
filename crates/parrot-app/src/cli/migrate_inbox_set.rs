// SPDX-License-Identifier: AGPL-3.0-only
use super::{
    migrate_inbox::{receive_schema, receiver_node},
    next_path, AppManifest, Error,
};
use crate::durable::inbox::{InboxConfig, InboxHandler, FACTORY};
use crate::manifest::ArtifactRef;
use crate::orchestrator::file_state::{regular, Access};
use parrot_remote::durable::{inbox_transfer, InboxLimits, InboxStateMigration};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::{self, File},
    io::Read,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};

const USAGE: &str = "usage: migrate-inbox-set --manifest <target> --directory <private-root> (--prepare | --receive <transfers.json>)";
const LOCK: &str = "group.lock";
const STAGED: &str = "members";
const LIVE: &str = "live";
const RECORD: &str = "group.json";
const LIMIT: u64 = 8 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Group {
    plan: [u8; 32],
    tickets: BTreeMap<String, String>,
    received: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Transfer {
    snapshot: PathBuf,
    receipt: String,
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, Error> {
    let mut bytes = Vec::new();
    regular(path, Access::Read)?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err("inbox set document too large".into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

fn save(root: &Path, record: &Group) -> Result<(), Error> {
    let mut tmp = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer(&mut tmp, record)?;
    if tmp.as_file().metadata()?.len() > LIMIT {
        return Err("inbox set document too large".into());
    }
    tmp.as_file().sync_all()?;
    tmp.persist(root.join(RECORD))?;
    File::open(root)?.sync_all()?;
    Ok(())
}

fn directory(path: &Path) -> Result<(), Error> {
    match fs::create_dir(path) {
        Ok(()) => (),
        Err(e)
            if e.kind() == std::io::ErrorKind::AlreadyExists
                && fs::symlink_metadata(path)?.is_dir() =>
        {
            ()
        }
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

fn run(manifest: AppManifest, root: PathBuf, input: Option<PathBuf>) -> Result<(), Error> {
    let root = root.canonicalize()?;
    let node = receiver_node(&manifest)?;
    let mut members = BTreeMap::<String, (String, InboxStateMigration)>::new();
    for spec in &manifest.components {
        if !matches!(&spec.artifact, ArtifactRef::Props{factory} if factory==FACTORY) {
            continue;
        }
        let config = InboxConfig::from_table(spec.config.as_ref())?;
        if config.directory != root.join(LIVE).join(&spec.name)
            || Path::new(&spec.name).file_name() != Some(spec.name.as_ref())
        {
            return Err(format!(
                "{} requires directory <canonical-root>/live/<component>",
                spec.name
            )
            .into());
        }
        let paths = spec.instance_paths()?;
        let [path] = paths.as_slice() else {
            return Err("inbox set expects singleton members".into());
        };
        let schema = receive_schema(InboxHandler::named(&config.handler)?)?;
        members.insert(spec.name.clone(), (path.clone(), schema));
    }
    if members.is_empty() {
        return Err("no file-backed inboxes in manifest".into());
    }
    let plan = Sha256::digest(serde_json::to_vec(&(
        "parrot-inbox-set-v1",
        &node,
        manifest.to_toml()?,
    ))?)
    .into();
    let lock = regular(&root.join(LOCK), Access::Lock)?;
    lock.try_lock()
        .map_err(|e| format!("inbox set owner lock: {e}"))?;
    let mut group: Group = match fs::symlink_metadata(root.join(RECORD)) {
        Ok(_) => read_json(&root.join(RECORD))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && input.is_none() => {
            for entry in fs::read_dir(&root)? {
                if entry?.file_name() != LOCK {
                    return Err("new inbox set requires an empty private directory".into());
                }
            }
            let group = Group {
                plan,
                tickets: BTreeMap::new(),
                received: None,
            };
            save(&root, &group)?;
            group
        }
        Err(e) => return Err(e.into()),
    };
    if group.plan != plan {
        return Err("inbox set belongs to another manifest or receiver".into());
    }
    let live = root.join(LIVE);
    let link = match fs::read_link(&live) {
        Ok(path)
            if path == Path::new(LOCK)
                || (path == Path::new(STAGED) && group.received.is_some()) =>
        {
            path
        }
        Ok(_) => return Err("unexpected inbox set publication link".into()),
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && input.is_none()
                && group.tickets.is_empty() =>
        {
            // Descending through this regular file fails, including for older runners
            // that would otherwise initialize an empty inbox at a missing path.
            symlink(LOCK, &live)?;
            File::open(&root)?.sync_all()?;
            PathBuf::from(LOCK)
        }
        Err(e) => return Err(e.into()),
    };
    let staged = root.join(STAGED);
    if group.tickets.is_empty() {
        if input.is_some() {
            return Err("finish preparing the inbox set first".into());
        }
        directory(&staged)?;
        for name in members.keys() {
            let dir = staged.join(name);
            directory(&dir)?;
            group
                .tickets
                .insert(name.clone(), inbox_transfer::prepare(&dir)?.to_string());
        }
        save(&root, &group)?;
    }
    if group.tickets.keys().ne(members.keys()) {
        return Err("inbox set member list changed".into());
    }
    let Some(input) = input else {
        if link == Path::new(STAGED) {
            return Err("inbox set already published".into());
        }
        File::open(&root)?.sync_all()?;
        File::open(
            root.parent()
                .ok_or("inbox set requires a parent directory")?,
        )?
        .sync_all()?;
        println!("tickets {}", serde_json::to_string(&group.tickets)?);
        return Ok(());
    };
    let transfers: BTreeMap<String, Transfer> = read_json(&input)?;
    if transfers.keys().ne(members.keys()) {
        return Err("transfers must cover exactly the manifest inbox set".into());
    }
    let mut receipts = BTreeMap::new();
    for (name, transfer) in &transfers {
        if !transfer
            .receipt
            .starts_with(&format!("{}:", group.tickets[name]))
        {
            return Err(format!("{name}: wrong inbox set ticket").into());
        }
        receipts.insert(name.clone(), transfer.receipt.clone());
    }
    if group
        .received
        .as_ref()
        .is_some_and(|saved| saved != &receipts)
    {
        return Err("inbox set already received different snapshots".into());
    }
    let mut revisions = BTreeMap::new();
    for (name, (path, schema)) in members {
        let transfer = &transfers[&name];
        let revision = inbox_transfer::receive(
            &staged.join(&name),
            &transfer.snapshot,
            &transfer.receipt,
            &node,
            &path,
            schema,
            InboxLimits::default(),
        )
        .map_err(|e| format!("{name}: {e}"))?;
        revisions.insert(name, revision);
    }
    if link == Path::new(LOCK) {
        group.received = Some(receipts);
        save(&root, &group)?;
        // The temporary link and live are on the same filesystem. All inbox state
        // and the exact receipt set are durable before any public path can open.
        let tmp = tempfile::tempdir_in(&root)?;
        let ready = tmp.path().join("publish");
        symlink(STAGED, &ready)?;
        fs::rename(ready, &live)?;
    }
    File::open(&root)?.sync_all()?;
    println!("revisions {}", serde_json::to_string(&revisions)?);
    Ok(())
}

pub(super) async fn execute(mut args: impl Iterator<Item = OsString>) -> Result<(), Error> {
    let (mut manifest, mut root, mut input) = (None, None, None);
    let mut prepare = false;
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--manifest") if manifest.is_none() => {
                manifest = Some(next_path(&mut args, "--manifest")?)
            }
            Some("--directory") if root.is_none() => {
                root = Some(next_path(&mut args, "--directory")?)
            }
            Some("--receive") if !prepare && input.is_none() => {
                input = Some(next_path(&mut args, "--receive")?)
            }
            Some("--prepare") if !prepare && input.is_none() => prepare = true,
            _ => return Err(USAGE.into()),
        }
    }
    if !prepare && input.is_none() {
        return Err(USAGE.into());
    }
    let manifest = AppManifest::from_file(&manifest.ok_or(USAGE)?)?;
    let root = root.ok_or(USAGE)?;
    tokio::task::spawn_blocking(move || run(manifest, root, input)).await?
}
