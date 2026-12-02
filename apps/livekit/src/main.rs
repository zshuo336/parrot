// SPDX-License-Identifier: AGPL-3.0-only
//! Drive one room's actor lifetimes from authoritative RoomService snapshots.
use parrot::{
    actix::{ActixActor, ActixActorSystem, ActixContext},
    thread::{context::ThreadContext, system::ThreadActorSystem},
};
use parrot_api::{
    actor::{ActixEngineExt, Actor, ActorState, EmptyConfig},
    errors::ActorError,
    system::ActorSystem,
    types::{ActorResult, BoxedActorRef, BoxedFuture, BoxedMessage},
};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::{BTreeMap, HashSet},
    error::Error,
    io::{self, Write},
    sync::Arc,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const MAX_SNAPSHOT: u64 = 1024 * 1024;

#[derive(Deserialize)]
struct Snapshot {
    room_sid: Option<String>,
    participants: Vec<Member>,
}

#[derive(Deserialize)]
struct Member {
    sid: String,
    identity: String,
    tracks: Vec<String>,
}

struct Participant {
    identity: String,
    publisher: bool,
}

fn invalid(reason: &str) -> ActorError {
    ActorError::MessageHandlingError(reason.into())
}

impl ActixEngineExt for Participant {}
impl Actor for Participant {
    type Config = EmptyConfig;
    type Context = ActixContext<ActixActor<Self>>;
    fn state(&self) -> ActorState {
        ActorState::Running
    }
    fn use_async_handler(&self) -> bool {
        true
    }
    fn receive_message<'a>(
        &'a mut self,
        msg: BoxedMessage,
        _: &'a mut Self::Context,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            let member = msg
                .downcast::<Member>()
                .map_err(|_| invalid("expected participant snapshot"))?;
            if member.identity != self.identity {
                return Err(invalid("identity changed within participant SID"));
            }
            Ok(Box::new(if self.publisher {
                member.tracks
            } else {
                Vec::new()
            }) as BoxedMessage)
        })
    }
}

struct Room {
    sid: String,
    publisher: String,
    engine: ActixActorSystem,
    members: BTreeMap<String, BoxedActorRef>,
}

impl Room {
    async fn remove(&mut self, sid: &str) -> ActorResult<()> {
        let actor = &self.members[sid];
        actor.stop().await?;
        eprintln!(
            "ROOM_ACTOR {}",
            json!({"event":"left","room":self.sid,"sid":sid,"actor":actor.path()})
        );
        self.members.remove(sid);
        Ok(())
    }

    async fn apply(&mut self, members: Vec<Member>) -> ActorResult<Vec<String>> {
        let incoming: HashSet<_> = members.iter().map(|m| &m.sid).collect();
        if incoming.len() != members.len() {
            return Err(invalid("duplicate participant SID"));
        }
        let removed: Vec<_> = self
            .members
            .keys()
            .filter(|sid| !incoming.contains(sid))
            .cloned()
            .collect();
        for sid in removed {
            self.remove(&sid).await?;
        }
        let mut tracks = Vec::new();
        for member in members {
            let sid = member.sid.clone();
            if !self.members.contains_key(&sid) {
                let actor = self
                    .engine
                    .spawn_root_typed(
                        Participant {
                            publisher: member.identity == self.publisher,
                            identity: member.identity.clone(),
                        },
                        EmptyConfig,
                    )
                    .await
                    .map_err(|e| invalid(&e.to_string()))?;
                eprintln!(
                    "ROOM_ACTOR {}",
                    json!({"event":"joined","room":self.sid,"sid":sid,"actor":actor.path()})
                );
                self.members.insert(sid.clone(), actor);
            }
            let reply = self.members[&sid].send(Box::new(member)).await?;
            tracks.extend(
                *reply
                    .downcast::<Vec<String>>()
                    .map_err(|_| invalid("invalid participant reply"))?,
            );
        }
        Ok(tracks)
    }
}

impl Actor for Room {
    type Config = EmptyConfig;
    type Context = ThreadContext<Self>;
    fn state(&self) -> ActorState {
        ActorState::Running
    }
    fn receive_message<'a>(
        &'a mut self,
        msg: BoxedMessage,
        _: &'a mut Self::Context,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            let members = msg
                .downcast::<Vec<Member>>()
                .map_err(|_| invalid("expected room snapshot"))?;
            Ok(Box::new(self.apply(*members).await?) as BoxedMessage)
        })
    }
    fn before_stop<'a>(&'a mut self, _: &'a mut Self::Context) -> BoxedFuture<'a, ActorResult<()>> {
        Box::pin(async move {
            for sid in self.members.keys().cloned().collect::<Vec<_>>() {
                self.remove(&sid).await?;
            }
            Ok(())
        })
    }
}

struct Host {
    rooms: Arc<ThreadActorSystem>,
    participants: ActixActorSystem,
    current: Option<(String, BoxedActorRef)>,
    publisher: String,
}

impl Host {
    async fn retire(&mut self) -> Result<()> {
        if let Some((sid, actor)) = &self.current {
            actor.stop().await?;
            let rooms = self.rooms.status().active_actors;
            let members = self.participants.status().active_actors;
            if rooms != 0 || members != 0 {
                return Err("room retirement left active actors".into());
            }
            eprintln!(
                "ROOM_ACTOR {}",
                json!({"event":"closed","room":sid,"rooms":rooms,"participants":members})
            );
            self.current = None;
        }
        Ok(())
    }

    async fn apply(&mut self, snapshot: Snapshot) -> Result<Vec<String>> {
        if self.current.as_ref().map(|(sid, _)| sid) != snapshot.room_sid.as_ref() {
            self.retire().await?;
        }
        let Some(sid) = snapshot.room_sid else {
            if !snapshot.participants.is_empty() {
                return Err("participants without a room".into());
            }
            return Ok(vec![]);
        };
        if self.current.is_none() {
            let room = Room {
                sid: sid.clone(),
                publisher: self.publisher.clone(),
                engine: self.participants.clone(),
                members: BTreeMap::new(),
            };
            let actor: BoxedActorRef = Box::new(
                self.rooms
                    .spawn_root_typed_thread(room, EmptyConfig)
                    .await?,
            );
            eprintln!(
                "ROOM_ACTOR {}",
                json!({"event":"opened","room":sid,"actor":actor.path()})
            );
            self.current = Some((sid, actor));
        }
        let actor = &self.current.as_ref().unwrap().1;
        let reply = actor.send(Box::new(snapshot.participants)).await?;
        Ok(*reply
            .downcast::<Vec<String>>()
            .map_err(|_| "invalid room reply")?)
    }

    async fn serve(&mut self) -> Result<()> {
        let mut input = BufReader::new(tokio::io::stdin());
        let mut line = Vec::new();
        {
            let mut output = io::stdout().lock();
            writeln!(output, "{{\"ready\":true}}")?;
            output.flush()?;
        }
        loop {
            line.clear();
            let n = (&mut input)
                .take(MAX_SNAPSHOT + 1)
                .read_until(b'\n', &mut line)
                .await?;
            if n == 0 {
                return Ok(());
            }
            if n as u64 > MAX_SNAPSHOT {
                return Err("room snapshot exceeds 1 MiB".into());
            }
            let tracks = self.apply(serde_json::from_slice(&line)?).await?;
            let mut output = io::stdout().lock();
            serde_json::to_writer(&mut output, &tracks)?;
            writeln!(output)?;
            output.flush()?;
        }
    }
}

#[actix::main]
async fn main() -> Result<()> {
    let publisher = std::env::args()
        .nth(1)
        .ok_or("expected publisher identity")?;
    let mut host = Host {
        rooms: ThreadActorSystem::try_shared(Default::default())?,
        participants: ActixActorSystem::with_arbiter_count(1).await?,
        current: None,
        publisher,
    };
    let result = host.serve().await;
    let retired = host.retire().await;
    let thread = host.rooms.shutdown_internal().await;
    host.participants.shutdown().await?;
    thread?;
    retired?;
    result
}
