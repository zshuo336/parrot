// SPDX-License-Identifier: AGPL-3.0-only
//! Rust side of the 1,000-request protobuf benchmark in interop/python/tests.
use futures::future::join_all;
use parrot::thread::{ThreadActorSystem, ThreadActorSystemConfig};
use parrot_api::{
    Message, ParrotTypedActor,
    address::ActorRef,
    errors::ActorError,
    typed::TypedReceive,
    types::{ActorResult, BoxedFuture},
};
use parrot_remote::{LocalLookup, NodeAddr, RemoteActorRef, RemoteActorSystem, RemoteConfig};
use std::{sync::Arc, time::Instant};

#[derive(Clone, PartialEq, prost::Message, parrot_api_derive::RemoteMessage)]
#[remote(key = "pb:google.protobuf.UInt64Value")]
struct Value {
    #[prost(uint64, tag = "1")]
    value: u64,
}
impl Message for Value {
    type Result = Self;
}

struct Local;
#[async_trait::async_trait]
impl LocalLookup for Local {
    async fn lookup(&self, _: &str) -> Option<Box<dyn ActorRef>> {
        None
    }
}

pub struct Batch {
    first: u64,
    count: u64,
}
impl Message for Batch {
    type Result = usize;
}

#[derive(ParrotTypedActor)]
#[ParrotTypedActor(msgs(Batch))]
struct Coordinator(RemoteActorRef);
impl TypedReceive<Batch> for Coordinator {
    fn receive_typed<'a>(&'a mut self, batch: Batch) -> BoxedFuture<'a, ActorResult<usize>> {
        Box::pin(async move {
            let remote = &self.0;
            let replies = join_all((0..batch.count).map(|index| async move {
                let value = batch.first + index;
                let result = remote.send(Box::new(Value { value })).await?;
                let reply = result.downcast::<Value>().map_err(|_| {
                    ActorError::MessageHandlingError("expected protobuf UInt64Value".into())
                })?;
                if reply.value != value * 2 {
                    return Err(ActorError::MessageHandlingError(format!(
                        "request {value} returned {}",
                        reply.value
                    )));
                }
                Ok(())
            }))
            .await;
            let passed = replies.iter().filter(|reply| reply.is_ok()).count();
            if let Some(error) = replies.into_iter().find_map(Result::err) {
                return Err(ActorError::MessageHandlingError(format!(
                    "{passed}/{} correct replies, first error: {error}",
                    batch.count
                )));
            }
            Ok(passed)
        })
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let mut args = std::env::args().skip(1);
    let port: u16 = args
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing port"))?
        .parse()?;
    let first: u64 = args
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing batch start"))?
        .parse()?;
    anyhow::ensure!(
        args.next().is_none() && first <= u64::MAX / 2 - 1000,
        "invalid batch arguments"
    );
    let client = RemoteActorSystem::new(RemoteConfig::tcp("proto-driver", None), Arc::new(Local))?;
    let system = ThreadActorSystem::shared(ThreadActorSystemConfig {
        shared_pool_size: 2,
        shared_burst_workers_max: 0,
        ..Default::default()
    });
    let business: anyhow::Result<()> = async {
        client.start().await?;
        client
            .connect(&NodeAddr::tcp("ray-gw-1", ([127, 0, 0, 1], port).into()))
            .await?;
        let remote = client.remote_ref("parrot://ray-gw-1/user/protobuf")?;
        let actor = system.spawn_typed(Coordinator(remote), "/batch").await?;
        let measurement: anyhow::Result<()> = async {
            actor.ask(Batch { first, count: 32 }).await?;
            let start = Instant::now();
            let replies = actor.ask(Batch { first, count: 1000 }).await?;
            println!(
                "{}",
                serde_json::json!({"replies": replies, "elapsed_ns": start.elapsed().as_nanos()})
            );
            Ok(())
        }
        .await;
        actor.stop().await?;
        measurement
    }
    .await;
    let transport = client.shutdown().await;
    let runtime = system.shutdown_internal().await;
    transport?;
    runtime?;
    business
}
