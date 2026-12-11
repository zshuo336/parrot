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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    view_id: Option<uuid::Uuid>,
}

pub(super) struct Server {
    listener: UnixListener,
    _socket: SocketPath,
    sources: BTreeMap<
        String,
        (
            WireMirrorHandle,
            Option<parrot_api::published_state::StateView>,
        ),
    >,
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
        let sources = sources
            .into_iter()
            .map(|(path, handle)| {
                let view = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    handle.shadow_state_view()
                }))
                .map_err(|panic| {
                    crate::disposal::drop_catching(panic);
                    "shadow state capability lookup panicked"
                })?;
                Ok::<_, Error>((path, (handle, view)))
            })
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        for (handle, _) in sources.values() {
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
        let (handle, view) = self
            .sources
            .get(&request.source)
            .ok_or("unknown mirror source path")?;
        if let Some(expected) = request.view_id {
            if !matches!(request.command, Command::Inspect) {
                return Err("view ID requires inspect");
            }
            if view.as_ref().map(|v| v.id()) != Some(expected) {
                return Err("shadow state view no longer matches");
            }
        }
        let playback = handle.playback(request.command)?;
        let stats = handle.stats();
        let mut response = json!({"source":request.source, "playback":playback, "enqueued":stats.enqueued,
            "delivered":stats.delivered, "full":stats.full, "failed":stats.failed,
            "timed_out":stats.timed_out, "cancelled":stats.cancelled,
            "oversized":stats.oversized, "copy_failed":stats.copy_failed,
            "panicked_attempts":stats.panicked_attempts});
        if matches!(request.command, Command::Inspect) {
            response["business_state"] = match view {
                Some(view) => {
                    let value = view.read().ok_or("shadow state publisher retired")?;
                    json!({"view_id":view.id().to_string(), "value":value.as_ref()})
                }
                None => Value::Null,
            };
        }
        Ok(response)
    }
}

const USAGE: &str = "mirror-debug --socket <path> <source-path> inspect [view-id]|pause|step|resume|slow <milliseconds>; or --config <controller.toml> --scope <target.json> inspect [view-id]; or --config <controller.toml> --source-scope <source.json> inspect|pause|step <released>|resume|slow <milliseconds>";

fn command(args: &mut impl Iterator<Item = OsString>) -> Result<Command, Error> {
    Ok(
        match args.next().and_then(|a| a.into_string().ok()).as_deref() {
            Some("inspect") => Command::Inspect,
            Some("pause") => Command::Pause,
            Some("step") => Command::Step,
            Some("resume") => Command::Resume,
            Some("slow") => Command::Slow(
                args.next()
                    .and_then(|a| a.into_string().ok())
                    .ok_or(USAGE)?
                    .parse()?,
            ),
            _ => return Err(USAGE.into()),
        },
    )
}

pub(super) async fn execute(mut args: impl Iterator<Item = OsString>) -> Result<(), Error> {
    let usage = USAGE;
    match args.next().as_deref().and_then(|a| a.to_str()) {
        Some("--config") => return inspect_remote(args).await,
        Some("--socket") => {}
        _ => return Err(usage.into()),
    }
    let path = PathBuf::from(args.next().ok_or(usage)?);
    let source = args
        .next()
        .and_then(|a| a.into_string().ok())
        .ok_or(usage)?;
    let command = command(&mut args)?;
    let view_id = if matches!(command, Command::Inspect) {
        args.next()
            .map(|arg| {
                arg.into_string()
                    .map_err(|_| usage)?
                    .parse::<uuid::Uuid>()
                    .map_err(|_| usage)
            })
            .transpose()?
    } else {
        None
    };
    if args.next().is_some() {
        return Err(usage.into());
    }
    let request = serde_json::to_vec(&Request {
        version: 1,
        source,
        command,
        view_id,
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

async fn inspect_remote(mut args: impl Iterator<Item = OsString>) -> Result<(), Error> {
    use parrot_remote::{
        mirror_control::{MirrorControl, MirrorControlReply, MirrorPlaybackScope},
        RemoteActorSystem, RemoteConfig,
    };
    use std::{io::Read, sync::Arc};
    let config = super::next_path(&mut args, "--config")?;
    let selector = args
        .next()
        .and_then(|a| a.into_string().ok())
        .ok_or(USAGE)?;
    if !matches!(selector.as_str(), "--scope" | "--source-scope") {
        return Err(USAGE.into());
    }
    let scope = PathBuf::from(args.next().ok_or(USAGE)?);
    let action = command(&mut args)?;
    let mut bytes = Vec::new();
    std::fs::File::open(scope)?
        .take(65537)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 65536 {
        return Err("mirror scope exceeds 64 KiB".into());
    }
    let (node, request) = if selector == "--source-scope" {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Source {
            node: String,
            scope: MirrorPlaybackScope,
        }
        let Source { node, scope } = serde_json::from_slice(&bytes)?;
        let expected_released = if action == Command::Step {
            Some(
                args.next()
                    .and_then(|a| a.into_string().ok())
                    .ok_or(USAGE)?
                    .parse()?,
            )
        } else {
            None
        };
        (
            node,
            MirrorControl::SourcePlayback {
                scope,
                command: action,
                expected_released,
            },
        )
    } else {
        if action != Command::Inspect {
            return Err(USAGE.into());
        }
        let super::inspect_mirror_target::Scope { slot, target } = serde_json::from_slice(&bytes)?;
        let view_id = args
            .next()
            .map(|a| {
                a.into_string()
                    .map_err(|_| USAGE)?
                    .parse()
                    .map_err(|_| USAGE)
            })
            .transpose()?;
        (
            target.address.node.clone(),
            MirrorControl::ReadTargetState {
                session: slot,
                target,
                view_id,
            },
        )
    };
    if args.next().is_some() {
        return Err(USAGE.into());
    }
    request.validate()?;
    let settings = parrot_config::ParrotConfig::builder()
        .load_file(config)?
        .build()?;
    let config = RemoteConfig::from_resolved_async(&settings, TIMEOUT).await?;
    let addr = config
        .seeds
        .iter()
        .find(|a| a.node_id == node)
        .ok_or("mirror node must be a direct configured seed")?
        .clone();
    let remote = RemoteActorSystem::new(
        config.with_seeds(vec![]),
        Arc::new(super::remote_deploy::Controller),
    )?;
    remote.start().await?;
    let result = tokio::time::timeout(TIMEOUT, async {
        remote.connect(&addr).await?;
        remote.control_mirror(&node, request).await
    })
    .await;
    let shutdown = remote.shutdown().await;
    let response = match result?? {
        MirrorControlReply::TargetState {
            session,
            target,
            business_state,
        } => json!({"slot":session,"target":target,"business_state":business_state}),
        MirrorControlReply::Playback { scope, playback } => {
            json!({"scope":scope,"playback":playback})
        }
        _ => return Err("unexpected mirror debug response".into()),
    };
    shutdown?;
    println!("{response}");
    Ok(())
}
