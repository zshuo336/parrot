// SPDX-License-Identifier: AGPL-3.0-only
use super::{
    trace_query::{bind_private, read_frame, write_frame, SocketPath},
    Error,
};
use parrot_remote::mirror::{MirrorPlaybackCommand as Command, WireMirrorHandle};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::net::{UnixListener, UnixStream};

const LIMIT: usize = 16 * 1024;
const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    source: String,
    command: Command,
}

pub(super) struct Server {
    listener: UnixListener,
    _socket: SocketPath,
    sources: BTreeMap<String, WireMirrorHandle>,
}

impl Server {
    pub(super) fn bind(
        path: &Path,
        sources: BTreeMap<String, WireMirrorHandle>,
    ) -> Result<Self, Error> {
        if sources.is_empty() {
            return Err("mirror debug requires at least one manifest mirror".into());
        }
        let (listener, socket) = bind_private(path)?;
        for handle in sources.values() {
            handle.enable_playback();
        }
        Ok(Self {
            listener,
            _socket: socket,
            sources,
        })
    }

    pub(super) async fn run(self) -> Result<(), Error> {
        loop {
            let (mut stream, _) = self.listener.accept().await?;
            // One bounded request per connection. A client failure is local to that client.
            let _ = tokio::time::timeout(TIMEOUT, async {
                let bytes = read_frame(&mut stream, LIMIT).await?;
                let request: Request = serde_json::from_slice(&bytes)?;
                let response = match self.inspect(request) {
                    Ok(value) => value,
                    Err(reason) => json!({"error":reason}),
                };
                write_frame(&mut stream, &serde_json::to_vec(&response)?).await
            })
            .await;
        }
    }

    fn inspect(&self, request: Request) -> Result<Value, &'static str> {
        if request.version != 1 {
            return Err("unsupported mirror debug version");
        }
        let handle = self
            .sources
            .get(&request.source)
            .ok_or("unknown mirror source path")?;
        let playback = handle.playback(request.command)?;
        let stats = handle.stats();
        Ok(
            json!({"source":request.source, "playback":playback, "enqueued":stats.enqueued,
            "delivered":stats.delivered, "full":stats.full, "failed":stats.failed,
            "timed_out":stats.timed_out, "cancelled":stats.cancelled,
            "oversized":stats.oversized, "copy_failed":stats.copy_failed,
            "panicked_attempts":stats.panicked_attempts}),
        )
    }
}

pub(super) async fn execute(mut args: impl Iterator<Item = OsString>) -> Result<(), Error> {
    let usage = "usage: mirror-debug --socket <path> <source-path> inspect|pause|step|resume|slow <milliseconds>";
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--socket")) {
        return Err(usage.into());
    }
    let path = PathBuf::from(args.next().ok_or(usage)?);
    let source = args
        .next()
        .and_then(|a| a.into_string().ok())
        .ok_or(usage)?;
    let command = match args.next().and_then(|a| a.into_string().ok()).as_deref() {
        Some("inspect") => Command::Inspect,
        Some("pause") => Command::Pause,
        Some("step") => Command::Step,
        Some("resume") => Command::Resume,
        Some("slow") => Command::Slow(
            args.next()
                .and_then(|a| a.into_string().ok())
                .ok_or(usage)?
                .parse()?,
        ),
        _ => return Err(usage.into()),
    };
    if args.next().is_some() {
        return Err(usage.into());
    }
    let request = serde_json::to_vec(&Request {
        version: 1,
        source,
        command,
    })?;
    if request.len() > LIMIT {
        return Err("mirror debug request too large".into());
    }
    let bytes = tokio::time::timeout(TIMEOUT, async {
        let mut stream = UnixStream::connect(path).await?;
        write_frame(&mut stream, &request).await?;
        read_frame(&mut stream, LIMIT).await
    })
    .await??;
    let result: Value = serde_json::from_slice(&bytes)?;
    if let Some(error) = result["error"].as_str() {
        return Err(error.to_owned().into());
    }
    println!("{result}");
    Ok(())
}
