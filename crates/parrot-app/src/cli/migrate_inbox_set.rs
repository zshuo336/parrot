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
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::{self, File},
    io::Read,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};

const USAGE: &str = "usage: migrate-inbox-set --manifest <manifest> --directory <private-root> (--prepare | --tickets | --receive <transfers.json> | --fence-for <tickets.json|-> | --seal-for <tickets.json|-> | --sealed-transfers | --remember-transfers | --stage <transfers.json> | --stage-sealed <transfers.json> | --stage-proof | --publish <proof> | --claim-target | --claim-source) [--cohort <id>] [--epoch <term>]";
const LOCK: &str = "group.lock";
const STAGED: &str = "members";
const LIVE: &str = "live";
const RECORD: &str = "group.json";
const SEALED_TRANSFERS: &str = "sealed-transfers.json";
const LIMIT: u64 = 8 * 1024 * 1024;

enum Action {
    ClaimTarget,
    ClaimSource,
    Prepare,
    Tickets,
    StageProof,
    SealedTransfers,
    RememberTransfers,
    Receive(PathBuf),
    Fence(PathBuf),
    Seal(PathBuf),
    Stage(PathBuf),
    StageSealed(PathBuf),
    Publish(String),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Group {
    plan: [u8; 32],
    tickets: BTreeMap<String, String>,
    received: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    outgoing: Option<BTreeMap<String, uuid::Uuid>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cohort: Option<uuid::Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_control: Option<Control>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_control: Option<Control>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Control {
    cohort: uuid::Uuid,
    epoch: u64,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Transfer {
    snapshot: PathBuf,
    receipt: String,
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, Error> {
    decode_json(regular(path, Access::Read)?)
}

fn decode_json<T: DeserializeOwned>(reader: impl Read) -> Result<T, Error> {
    let mut bytes = Vec::new();
    reader.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err("inbox set document too large".into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

fn save(root: &Path, record: &Group) -> Result<(), Error> {
    save_document(root, RECORD, record)
}

fn save_document(root: &Path, name: &str, document: &impl Serialize) -> Result<(), Error> {
    let mut tmp = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer(&mut tmp, document)?;
    if tmp.as_file().metadata()?.len() > LIMIT {
        return Err("inbox set document too large".into());
    }
    tmp.as_file().sync_all()?;
    tmp.persist(root.join(name))?;
    File::open(root)?.sync_all()?;
    Ok(())
}

fn directory(path: &Path) -> Result<(), Error> {
    match fs::create_dir(path) {
        Ok(()) => (),
        Err(e)
            if e.kind() == std::io::ErrorKind::AlreadyExists
                && fs::symlink_metadata(path)?.is_dir() => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

fn switch_live(root: &Path, target: &str) -> Result<(), Error> {
    let tmp = tempfile::tempdir_in(root)?;
    let link = tmp.path().join("link");
    symlink(target, &link)?;
    fs::rename(link, root.join(LIVE))?;
    File::open(root)?.sync_all()?;
    Ok(())
}

fn seal_group(
    root: &Path,
    group: &mut Group,
    link: &Path,
    node: &str,
    members: &BTreeMap<String, (String, InboxStateMigration)>,
    input: &Path,
    fence_only: bool,
) -> Result<(), Error> {
    if group.received.is_none() || link == Path::new(LOCK) {
        return Err("only a published inbox set can be sealed".into());
    }
    let tickets: BTreeMap<String, uuid::Uuid> = if input == Path::new("-") {
        decode_json(std::io::stdin().lock())?
    } else {
        read_json(input)?
    };
    let distinct: BTreeSet<_> = tickets.values().collect();
    if tickets.keys().ne(members.keys()) || distinct.len() != members.len() {
        return Err("expected one distinct destination ticket per inbox".into());
    }
    if group
        .tickets
        .values()
        .any(|t| t.parse().is_ok_and(|id: uuid::Uuid| distinct.contains(&id)))
    {
        return Err("use tickets from a newly prepared destination".into());
    }
    if group
        .outgoing
        .as_ref()
        .is_some_and(|saved| saved != &tickets)
    {
        return Err("inbox set already reserved for different destination tickets".into());
    }
    let mut guards = Vec::with_capacity(members.len());
    for (name, (path, _)) in members {
        let guard = inbox_transfer::lock_for_seal(
            &root.join(STAGED).join(name),
            tickets[name],
            node,
            path,
            InboxLimits::default(),
        )
        .map_err(|e| format!("{name}: {e}"))?;
        guards.push((name, guard));
    }
    if group.outgoing.is_none() {
        group.outgoing = Some(tickets);
        save(root, group)?;
    }
    // RECORD is a regular file. Old runners cannot initialize live/<name>
    // after this single rename, including after the controller is killed.
    if link == Path::new(STAGED) {
        switch_live(root, RECORD)?;
    } else {
        File::open(root)?.sync_all()?;
    }
    if fence_only {
        println!("fenced {}", serde_json::to_string(&group.outgoing)?);
        return Ok(());
    }
    let mut transfers = BTreeMap::new();
    for (name, guard) in guards {
        let (snapshot, receipt) = guard.finish().map_err(|e| format!("{name}: {e}"))?;
        transfers.insert(name, Transfer { snapshot, receipt });
        eprintln!("sealed {name}");
    }
    println!("transfers {}", serde_json::to_string(&transfers)?);
    Ok(())
}

impl Group {
    fn stage_proof(&self) -> Result<String, Error> {
        let receipts = self.received.as_ref().ok_or("inbox set is not staged")?;
        let bytes =
            serde_json::to_vec(&("parrot-inbox-stage-v1", self.cohort, self.plan, receipts))?;
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }
}

fn run(
    manifest: AppManifest,
    root: PathBuf,
    action: Action,
    cohort: Option<uuid::Uuid>,
    epoch: Option<u64>,
) -> Result<(), Error> {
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
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && matches!(action, Action::Prepare | Action::ClaimTarget) =>
        {
            for entry in fs::read_dir(&root)? {
                if entry?.file_name() != LOCK {
                    return Err("new inbox set requires an empty private directory".into());
                }
            }
            let group = Group {
                plan,
                tickets: BTreeMap::new(),
                received: None,
                outgoing: None,
                cohort,
                target_control: None,
                source_control: None,
            };
            save(&root, &group)?;
            group
        }
        Err(e) => return Err(e.into()),
    };
    if group.plan != plan {
        return Err("inbox set belongs to another manifest or receiver".into());
    }
    let source = matches!(
        action,
        Action::ClaimSource
            | Action::Fence(_)
            | Action::Seal(_)
            | Action::SealedTransfers
            | Action::RememberTransfers
    );
    if !source && group.cohort != cohort {
        return Err("inbox set belongs to a different migration cohort".into());
    }
    let requested = epoch
        .zip(cohort)
        .map(|(epoch, cohort)| Control { epoch, cohort });
    let claim = matches!(action, Action::ClaimSource | Action::ClaimTarget);
    if matches!(action, Action::ClaimSource) {
        let link = fs::read_link(root.join(LIVE))?;
        let published = link == Path::new(STAGED) && group.received.is_some();
        let outgoing = link == Path::new(RECORD) && group.outgoing.is_some();
        if !published && !outgoing {
            return Err("only a published source can enroll a controller".into());
        }
    }
    if source && requested.is_none() && group.target_control.is_some() {
        return Err("elected inbox source requires a controller".into());
    }
    let control = if source {
        &mut group.source_control
    } else {
        &mut group.target_control
    };
    if claim {
        let next = requested.ok_or("missing controller term")?;
        if control
            .as_ref()
            .is_some_and(|old| old.cohort != next.cohort || old.epoch > next.epoch)
        {
            return Err("stale or unrelated inbox controller".into());
        }
        *control = Some(next);
        save(&root, &group)?;
    } else if control != &requested {
        return Err("stale or missing inbox controller".into());
    }
    if matches!(action, Action::ClaimSource) {
        println!("claimed {}", epoch.unwrap());
        return Ok(());
    }
    let live = root.join(LIVE);
    let link = match fs::read_link(&live) {
        Ok(path)
            if path == Path::new(LOCK)
                || (path == Path::new(STAGED) && group.received.is_some())
                || (path == Path::new(RECORD) && group.outgoing.is_some()) =>
        {
            path
        }
        Ok(_) => return Err("unexpected inbox set publication link".into()),
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && matches!(action, Action::Prepare | Action::ClaimTarget)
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
    if matches!(action, Action::ClaimTarget) {
        File::open(&root)?.sync_all()?;
        println!("claimed {}", epoch.unwrap());
        return Ok(());
    }
    let staged = root.join(STAGED);
    if group.tickets.is_empty() {
        if !matches!(action, Action::Prepare) {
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
    match action {
        Action::Tickets => {
            println!("tickets {}", serde_json::to_string(&group.tickets)?);
            return Ok(());
        }
        Action::StageProof => {
            println!("staged {}", group.stage_proof()?);
            return Ok(());
        }
        Action::SealedTransfers => {
            if group.outgoing.is_none() || link != Path::new(RECORD) {
                return Err("source has no sealed transfer receipts".into());
            }
            let transfers: BTreeMap<String, Transfer> = read_json(&root.join(SEALED_TRANSFERS))?;
            println!("transfers {}", serde_json::to_string(&transfers)?);
            return Ok(());
        }
        Action::RememberTransfers => {
            // An inline Raft journal from an earlier runner may already have
            // the only remaining copy of these receipts after snapshot upload.
            let tickets = group
                .outgoing
                .as_ref()
                .ok_or("source has no outgoing tickets")?;
            let transfers: BTreeMap<String, Transfer> = decode_json(std::io::stdin().lock())?;
            if link != Path::new(RECORD) || transfers.keys().ne(tickets.keys()) {
                return Err("source exports do not cover this sealed group".into());
            }
            for (name, transfer) in &transfers {
                let ticket = tickets[name];
                let digest = transfer
                    .receipt
                    .strip_prefix(&format!("{ticket}:"))
                    .unwrap_or("");
                if digest.len() != 64
                    || !digest
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                    || transfer.snapshot
                        != root
                            .join(STAGED)
                            .join(name)
                            .join(format!("inbox.sealed-{ticket}"))
                {
                    return Err("source export does not match the sealed member".into());
                }
            }
            match fs::symlink_metadata(root.join(SEALED_TRANSFERS)) {
                Ok(_)
                    if read_json::<BTreeMap<String, Transfer>>(&root.join(SEALED_TRANSFERS))?
                        != transfers =>
                {
                    return Err("source already has different sealed receipts".into())
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    save_document(&root, SEALED_TRANSFERS, &transfers)?
                }
                Err(e) => return Err(e.into()),
            }
            println!("remembered {}", serde_json::to_string(&transfers)?);
            return Ok(());
        }
        _ => {}
    }
    if let Action::Fence(input) | Action::Seal(input) = &action {
        return seal_group(
            &root,
            &mut group,
            &link,
            &node,
            &members,
            input,
            matches!(action, Action::Fence(_)),
        );
    }
    if group.outgoing.is_some() {
        return Err("source inbox set is reserved for outgoing transfer".into());
    }
    if let Action::Publish(proof) = &action {
        if group.stage_proof()? != *proof {
            return Err("wrong inbox set stage proof".into());
        }
        if link == Path::new(LOCK) {
            switch_live(&root, STAGED)?;
        }
        File::open(&root)?.sync_all()?;
        println!("published {proof}");
        return Ok(());
    }
    if matches!(action, Action::Prepare) {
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
    }
    let input = match &action {
        Action::Stage(input) | Action::StageSealed(input) if link == Path::new(STAGED) => {
            return Err(format!("inbox set already published for {}", input.display()).into())
        }
        Action::Stage(input) | Action::StageSealed(input) | Action::Receive(input) => input,
        _ => unreachable!(),
    };
    let transfers: BTreeMap<String, Transfer> = read_json(input)?;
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
    if matches!(action, Action::StageSealed(_)) {
        let expected: BTreeMap<String, String> = decode_json(std::io::stdin().lock())?;
        if expected != receipts {
            return Err("target transfers do not match committed source receipts".into());
        }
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
        if matches!(action, Action::Stage(_) | Action::StageSealed(_)) {
            println!("staged {}", group.stage_proof()?);
            return Ok(());
        }
        // The temporary link and live are on the same filesystem. All inbox state
        // and the exact receipt set are durable before any public path can open.
        switch_live(&root, STAGED)?;
    }
    File::open(&root)?.sync_all()?;
    println!("revisions {}", serde_json::to_string(&revisions)?);
    Ok(())
}

pub(super) async fn execute(mut args: impl Iterator<Item = OsString>) -> Result<(), Error> {
    let (mut manifest, mut root, mut action, mut cohort) = (None, None, None, None);
    let mut epoch = None;
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--manifest") if manifest.is_none() => {
                manifest = Some(next_path(&mut args, "--manifest")?)
            }
            Some("--directory") if root.is_none() => {
                root = Some(next_path(&mut args, "--directory")?)
            }
            Some("--receive") if action.is_none() => {
                action = Some(Action::Receive(next_path(&mut args, "--receive")?))
            }
            Some("--seal-for") if action.is_none() => {
                action = Some(Action::Seal(next_path(&mut args, "--seal-for")?))
            }
            Some("--fence-for") if action.is_none() => {
                action = Some(Action::Fence(next_path(&mut args, "--fence-for")?))
            }
            Some("--prepare") if action.is_none() => action = Some(Action::Prepare),
            Some("--tickets") if action.is_none() => action = Some(Action::Tickets),
            Some("--stage-proof") if action.is_none() => action = Some(Action::StageProof),
            Some("--sealed-transfers") if action.is_none() => {
                action = Some(Action::SealedTransfers)
            }
            Some("--remember-transfers") if action.is_none() => {
                action = Some(Action::RememberTransfers)
            }
            Some("--claim-target") if action.is_none() => action = Some(Action::ClaimTarget),
            Some("--claim-source") if action.is_none() => action = Some(Action::ClaimSource),
            Some("--epoch") if epoch.is_none() => {
                epoch = Some(
                    args.next()
                        .ok_or(USAGE)?
                        .to_str()
                        .ok_or(USAGE)?
                        .parse::<std::num::NonZeroU64>()?
                        .get(),
                );
            }
            Some("--cohort") if cohort.is_none() => {
                cohort = Some(args.next().ok_or(USAGE)?.to_str().ok_or(USAGE)?.parse()?);
            }
            Some("--stage") if action.is_none() => {
                action = Some(Action::Stage(next_path(&mut args, "--stage")?))
            }
            Some("--stage-sealed") if action.is_none() => {
                action = Some(Action::StageSealed(next_path(&mut args, "--stage-sealed")?))
            }
            Some("--publish") if action.is_none() => {
                action = Some(Action::Publish(
                    args.next().ok_or(USAGE)?.into_string().map_err(|_| USAGE)?,
                ));
            }
            _ => return Err(USAGE.into()),
        }
    }
    let action = action.ok_or(USAGE)?;
    match (&action, cohort.is_some()) {
        (
            Action::Stage(_)
            | Action::StageSealed(_)
            | Action::Publish(_)
            | Action::Tickets
            | Action::StageProof,
            false,
        )
        | (Action::Receive(_), true) => return Err(USAGE.into()),
        _ => {}
    }
    let manifest = AppManifest::from_file(&manifest.ok_or(USAGE)?)?;
    let root = root.ok_or(USAGE)?;
    if epoch.is_some() && cohort.is_none()
        || epoch.is_none()
            && (matches!(
                action,
                Action::ClaimSource
                    | Action::ClaimTarget
                    | Action::SealedTransfers
                    | Action::RememberTransfers
            ) || cohort.is_some() && matches!(action, Action::Fence(_) | Action::Seal(_)))
    {
        return Err(USAGE.into());
    }
    tokio::task::spawn_blocking(move || run(manifest, root, action, cohort, epoch)).await?
}
