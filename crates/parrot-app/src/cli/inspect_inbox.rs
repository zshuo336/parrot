// SPDX-License-Identifier: AGPL-3.0-only
use super::{next_path, Error};
use parrot_remote::durable::{InboxLimits, TransactionalInbox};
use std::ffi::OsString;

pub(super) const USAGE: &str = "parrot-app inspect-inbox --directory <dir> --receiver <node> --path <path> --source <node> --session <id> --sequence <n>";

pub(super) async fn execute(mut args: impl Iterator<Item = OsString>) -> Result<(), Error> {
    let (mut directory, mut receiver, mut path) = (None, None, None);
    let (mut source, mut session, mut sequence) = (None, None, None);
    while let Some(flag) = args.next() {
        let field = match flag.to_str() {
            Some("--directory") if directory.is_none() => {
                directory = Some(next_path(&mut args, "--directory")?);
                continue;
            }
            Some("--receiver") => &mut receiver,
            Some("--path") => &mut path,
            Some("--source") => &mut source,
            Some("--session") => &mut session,
            Some("--sequence") => &mut sequence,
            _ => return Err(USAGE.into()),
        };
        if field.is_some() {
            return Err(USAGE.into());
        }
        *field = Some(args.next().ok_or(USAGE)?.into_string().map_err(|_| USAGE)?);
    }
    let directory = directory.ok_or(USAGE)?;
    let receiver = receiver.ok_or(USAGE)?;
    let path = path.ok_or(USAGE)?;
    let source = source.ok_or(USAGE)?;
    let session = session.ok_or(USAGE)?;
    let sequence: u64 = sequence.ok_or(USAGE)?.parse()?;
    let result = tokio::task::spawn_blocking(move || {
        let inspection = TransactionalInbox::inspect_delivery(
            &directory,
            &receiver,
            &path,
            &source,
            &session,
            sequence,
            InboxLimits::default(),
        )?;
        Ok::<_, Error>(serde_json::json!({
            "receiver": receiver, "path": path, "source": source, "session": session,
            "sequence": sequence, "inspection": inspection,
        }))
    })
    .await??;
    println!("{result}");
    Ok(())
}
