// SPDX-License-Identifier: AGPL-3.0-only
//! Lease-owned runtime actors and a stable single-hop business route.
mod journal;
use crate::sharding::owned::{call, resolve, Owned};
pub use journal::SingletonCommandState;
use parrot::thread::system::ThreadActorSystem;
use parrot_api::{
    actor::{Actor, ActorState},
    address::{stop_for_owned_cleanup, ActorRef},
    context::ActorContext,
    engine::{AsyncEngineRuntime, RuntimeActor, SpawnOptions},
    errors::ActorError,
    trace,
    types::{ActorResult, BoxedActorRef, BoxedFuture, BoxedMessage},
};
use parrot_remote::{
    roles::directory::ownership::{
        OwnershipClusterClient, OwnershipCommand, OwnershipOutcome, OwnershipStatus, OwnershipValue,
    },
    singleton::{SingletonElection, SingletonGrant, SingletonLeaseView},
    NodeAddr, RemoteActorSystem,
};
use std::{
    any::Any,
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::{oneshot, watch, Mutex, OwnedSemaphorePermit, Semaphore};

fn error(text: impl Into<String>) -> ActorError {
    ActorError::MessageHandlingError(text.into())
}

pub struct SingletonConfig {
    pub name: String,
    pub directory_group: String,
    pub directory_routes: Vec<NodeAddr>,
    /// Explicit routes for the eligible business hosts, including this node.
    pub members: Vec<NodeAddr>,
    pub max_inflight: usize,
    pub authority_timeout: Duration,
}
impl SingletonConfig {
    pub fn new(
        name: impl Into<String>,
        members: Vec<NodeAddr>,
        group: impl Into<String>,
        routes: Vec<NodeAddr>,
    ) -> Self {
        Self {
            name: name.into(),
            members,
            directory_group: group.into(),
            directory_routes: routes,
            max_inflight: 256,
            authority_timeout: Duration::from_secs(2),
        }
    }
}
pub type SingletonFactory = Arc<dyn Fn(SingletonEntity) -> ActorResult<RuntimeActor> + Send + Sync>;

struct Authority {
    lease: SingletonLeaseView,
    directory: OwnershipClusterClient,
    path: String,
    closed: AtomicBool,
}
impl Authority {
    fn current(&self) -> Option<SingletonGrant> {
        if self.closed.load(Ordering::Acquire) {
            None
        } else {
            self.lease.current()
        }
    }
}
/// Application activation. State is loaded from a fresh committed view before construction.
#[derive(Clone)]
pub struct SingletonEntity {
    epoch: u64,
    pub value: Option<OwnershipValue>,
    authority: Arc<Authority>,
}
impl SingletonEntity {
    /// The immutable Directory acquisition that created this actor.
    ///
    /// ```compile_fail,E0616
    /// use parrot_node::singleton::SingletonEntity;
    /// fn change_activation(mut entity: SingletonEntity, newer: u64) {
    ///     entity.epoch = newer;
    /// }
    /// ```
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Capture the Directory generation to bind a business operation to this activation.
    pub fn revision(&self) -> ActorResult<u64> {
        self.authority
            .current()
            .filter(|g| g.epoch == self.epoch)
            .map(|g| g.revision)
            .ok_or_else(|| error("singleton lease lost"))
    }
    /// Atomically validate holder, grant revision and prior state revision at the
    /// receiver. Preserve all arguments for a retry of an uncertain invocation.
    pub async fn write_in_window(
        &self,
        window: u64,
        id: &str,
        revision: u64,
        expected_value_revision: Option<u64>,
        value: Vec<u8>,
        timeout: Duration,
    ) -> ActorResult<OwnershipStatus> {
        if revision < self.epoch || revision > self.revision()? {
            return Err(error("invalid singleton grant revision"));
        }
        self.authority
            .directory
            .write_in_window(
                window,
                id,
                &OwnershipCommand::WriteValue {
                    resource: self.authority.path.clone(),
                    generation: revision,
                    expected_revision: expected_value_revision,
                    value,
                },
                timeout,
            )
            .await
            .map_err(|e| error(e.to_string()))
    }
    pub async fn retire_write_windows(
        &self,
        through: u64,
        timeout: Duration,
    ) -> ActorResult<OwnershipStatus> {
        self.revision()?;
        self.authority
            .directory
            .retire_write_windows(&self.authority.path, through, timeout)
            .await
            .map_err(|e| error(e.to_string()))
    }
}

struct Shared {
    authority: Arc<Authority>,
    parent: Owned<BoxedActorRef>,
    remote: Arc<RemoteActorSystem>,
    members: HashMap<String, NodeAddr>,
    name: String,
    direct: String,
    timeout: Duration,
    permits: Arc<Semaphore>,
    stop: watch::Sender<()>,
    retired: Mutex<bool>,
}
#[derive(Clone)]
pub struct SingletonRouter(Arc<Shared>);
impl SingletonRouter {
    pub fn path(&self) -> &str {
        &self.0.authority.path
    }
    pub(crate) fn name(&self) -> &str {
        &self.0.name
    }
    pub(crate) fn reject(&self) {
        self.0.authority.closed.store(true, Ordering::Release);
        self.0.stop.send_replace(());
    }
    pub async fn close(&self) -> ActorResult<()> {
        self.reject();
        let mut retired = self.0.retired.lock().await;
        if !*retired {
            stop_for_owned_cleanup(self.0.parent.get().as_ref()).await?;
            *retired = true;
        }
        Ok(())
    }
    pub(crate) async fn start(
        thread: &Arc<ThreadActorSystem>,
        remote: Arc<RemoteActorSystem>,
        config: SingletonConfig,
        factory: Owned<SingletonFactory>,
    ) -> ActorResult<Self> {
        if !(1..=4096).contains(&config.max_inflight)
            || config.members.len() > 64
            || config.authority_timeout.is_zero()
            || config.authority_timeout > Duration::from_secs(60)
        {
            return Err(error("invalid singleton configuration"));
        }
        let mut members = HashMap::new();
        for m in config.members {
            if !m.identity_is_explicit
                || m.scheme != remote.config.scheme
                || parrot_config::endpoint::validate_node_id(&m.node_id).is_err()
                || members.insert(m.node_id.clone(), m).is_some()
            {
                return Err(error("invalid or duplicate singleton member"));
            }
        }
        if !members.contains_key(&remote.config.node_id) {
            return Err(error("singleton candidate missing from members"));
        }
        let directory = OwnershipClusterClient::new(
            remote.clone(),
            config.directory_group.clone(),
            config.directory_routes.clone(),
        )
        .map_err(|e| error(e.to_string()))?;
        let mut election = SingletonElection::start(
            remote.clone(),
            config.directory_group,
            config.directory_routes,
            &config.name,
        )
        .map_err(|e| error(e.to_string()))?;
        let authority = Arc::new(Authority {
            lease: election.view(),
            directory,
            path: format!("/singletons/{}", config.name),
            closed: AtomicBool::new(false),
        });
        let parent = thread
            .spawn(
                Box::new(Host {
                    factory,
                    authority: authority.clone(),
                    node: remote.config.node_id.clone(),
                    timeout: config.authority_timeout,
                    active: None,
                }),
                Box::new(()),
                SpawnOptions::at(format!("/_singleton_hosts/{}", config.name)),
            )
            .await
            .map_err(|e| error(e.to_string()))?;
        let (stop, mut stopped) = watch::channel(());
        let shared = Arc::new(Shared {
            authority,
            parent: Owned::new(parent),
            remote,
            members,
            direct: format!("/_singletons/{}/", config.name),
            name: config.name,
            timeout: config.authority_timeout,
            permits: Arc::new(Semaphore::new(config.max_inflight)),
            stop,
            retired: Mutex::new(false),
        });
        let target = shared.parent.get().clone_boxed();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _=stopped.changed()=>{}
                _=async {
                    loop {
                        let result=target.send(Box::new(Refresh)).await;
                        if let Err(e)=result {tracing::warn!(%e,"singleton refresh failed");}
                        if election.changed().await.is_err(){break;}
                    }
                }=>{}
            }
        });
        Ok(Self(shared))
    }
    pub(crate) fn resolve_local(&self, path: &str) -> Option<BoxedActorRef> {
        let revision = if path == self.path() {
            None
        } else {
            let component = path.strip_prefix(&self.0.direct)?;
            let r = component.parse::<u64>().ok()?;
            if r == 0 || r.to_string() != component {
                return None;
            }
            Some(r)
        };
        Some(Box::new(Routed {
            host: self.0.clone(),
            path: path.into(),
            revision,
        }))
    }
}
#[derive(Clone)]
struct Routed {
    host: Arc<Shared>,
    path: String,
    revision: Option<u64>,
}
impl std::fmt::Debug for Routed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SingletonRef").field(&self.path).finish()
    }
}
impl Routed {
    fn exchange(&self, msg: BoxedMessage, ask: bool) -> BoxedFuture<'_, ActorResult<BoxedMessage>> {
        let mut message = Owned::new(msg);
        Box::pin(trace::capture(async move {
            let result = async {
                let h = &self.host;
                if h.authority.closed.load(Ordering::Acquire) {
                    return Err(ActorError::Stopped);
                }
                let permit = h
                    .permits
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| error("singleton admission capacity exhausted"))?;
                let (target, revision) = if let Some(revision) = self.revision {
                    (None, revision)
                } else if let Some(g) = h.authority.current() {
                    (None, g.revision)
                } else {
                    let status = h
                        .authority
                        .directory
                        .observe(&h.authority.path, h.timeout)
                        .await
                        .map_err(|e| error(e.to_string()))?;
                    let OwnershipStatus::Applied {
                        outcome: OwnershipOutcome::Observed(Some(record)),
                        ..
                    } = status
                    else {
                        return Err(error("singleton owner unavailable"));
                    };
                    let target = record
                        .holder
                        .as_ref()
                        .and_then(|n| h.members.get(n))
                        .ok_or_else(|| error("singleton owner has no configured route"))?;
                    (
                        (target.node_id != h.remote.config.node_id).then_some(target),
                        record.generation,
                    )
                };
                if let Some(target) = target {
                    if !h
                        .remote
                        .missing_direct_connections(&[&target.node_id])
                        .is_empty()
                    {
                        tokio::time::timeout(h.timeout, h.remote.connect(target))
                            .await
                            .map_err(|_| ActorError::Timeout)?
                            .map_err(|e| error(e.to_string()))?;
                    }
                    let actor = h
                        .remote
                        .remote_ref(&format!(
                            "parrot://{}{}{revision}",
                            target.node_id, h.direct
                        ))
                        .map_err(|e| error(e.to_string()))?;
                    if ask {
                        return resolve(call(|| actor.send(message.take()))?).await;
                    }
                    resolve(call(|| actor.deliver(message.take()))?).await?;
                    return Ok(Box::new(()) as BoxedMessage);
                }
                if !h
                    .authority
                    .current()
                    .is_some_and(|g| (g.epoch..=g.revision).contains(&revision))
                {
                    return Err(error("stale singleton destination"));
                }
                let (tx, rx) = oneshot::channel();
                let work = Work {
                    revision,
                    message: Owned::new(message.take()),
                    reply: ask.then_some(tx),
                    _permit: permit,
                };
                resolve(call(|| h.parent.get().deliver(Box::new(work)))?).await?;
                if ask {
                    rx.await.map_err(|_| ActorError::Stopped)?.take()
                } else {
                    Ok(Box::new(()) as BoxedMessage)
                }
            }
            .await;
            message.finish(result)
        }))
    }
}
#[async_trait::async_trait]
impl ActorRef for Routed {
    fn send<'a>(&'a self, msg: BoxedMessage) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        self.exchange(msg, true)
    }
    fn send_with_timeout<'a>(
        &'a self,
        msg: BoxedMessage,
        timeout: Option<Duration>,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        let f = self.send(msg);
        Box::pin(async move {
            match timeout {
                Some(d) => tokio::time::timeout(d, f)
                    .await
                    .map_err(|_| ActorError::Timeout)?,
                None => f.await,
            }
        })
    }
    fn deliver<'a>(&'a self, msg: BoxedMessage) -> BoxedFuture<'a, ActorResult<()>> {
        let f = self.exchange(msg, false);
        Box::pin(async move { Owned::new(f.await?).finish(Ok(())) })
    }
    fn stop(&self) -> BoxedFuture<'_, ActorResult<()>> {
        Box::pin(async { Err(error("use SingletonRouter::close")) })
    }
    fn path(&self) -> String {
        self.path.clone()
    }
    fn is_alive(&self) -> BoxedFuture<'_, bool> {
        Box::pin(async move { !self.host.authority.closed.load(Ordering::Acquire) })
    }
    fn clone_boxed(&self) -> BoxedActorRef {
        Box::new(self.clone())
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}
struct Refresh;
struct Work {
    revision: u64,
    message: Owned<BoxedMessage>,
    reply: Option<oneshot::Sender<Owned<ActorResult<BoxedMessage>>>>,
    _permit: OwnedSemaphorePermit,
}
struct Host {
    authority: Arc<Authority>,
    node: String,
    factory: Owned<SingletonFactory>,
    timeout: Duration,
    active: Option<(u64, Owned<BoxedActorRef>)>,
}
impl Host {
    async fn reconcile(&mut self, ctx: &dyn ActorContext) -> ActorResult<()> {
        let grant = self.authority.current();
        if let Some((epoch, actor)) = &self.active {
            if grant.is_some_and(|g| g.epoch == *epoch) && actor.get().is_alive().await {
                return Ok(());
            }
            stop_for_owned_cleanup(actor.get().as_ref()).await?;
            self.active = None;
        }
        let Some(g) = self.authority.current() else {
            return Ok(());
        };
        let status = self
            .authority
            .directory
            .read_value(&self.authority.path, self.timeout)
            .await
            .map_err(|e| error(e.to_string()))?;
        let OwnershipStatus::Applied {
            outcome:
                OwnershipOutcome::ValueObserved {
                    ownership: Some(record),
                    value,
                },
            ..
        } = status
        else {
            return Err(error("missing singleton authority"));
        };
        if record.resource != self.authority.path
            || record.holder.as_ref() != Some(&self.node)
            || !self.authority.current().is_some_and(|now| {
                now.epoch == g.epoch && (g.epoch..=now.revision).contains(&record.generation)
            })
        {
            return Err(error("singleton activation superseded"));
        }
        let entity = SingletonEntity {
            epoch: g.epoch,
            value,
            authority: self.authority.clone(),
        };
        let mut actor = Owned::new(call(|| (self.factory.get())(entity))??);
        let spawner = ctx
            .async_spawner()
            .ok_or_else(|| error("singleton child spawner unavailable"))?;
        let child = resolve(call(|| spawner.spawn(actor.take(), Box::new(()), None))?).await?;
        self.active = Some((g.epoch, Owned::new(child)));
        Ok(())
    }
    async fn execute(
        &mut self,
        work: &mut Work,
        ctx: &dyn ActorContext,
    ) -> ActorResult<BoxedMessage> {
        self.reconcile(ctx).await?;
        let (epoch, child) = self
            .active
            .as_ref()
            .ok_or_else(|| error("singleton has no local activation"))?;
        if !self
            .authority
            .current()
            .is_some_and(|g| g.epoch == *epoch && (g.epoch..=g.revision).contains(&work.revision))
        {
            return Err(error("stale singleton destination"));
        }
        let mut reply = Owned::new(resolve(call(|| child.get().send(work.message.take()))?).await?);
        // An admitted handler can outlive both its lease and a successor's first write.
        if !self.authority.current().is_some_and(|g| g.epoch == *epoch) {
            return reply.finish(Err(error("singleton lease lost")));
        }
        Ok(reply.take())
    }
}
impl Actor for Host {
    type Config = Box<dyn Any + Send>;
    type Context = dyn ActorContext;
    fn state(&self) -> ActorState {
        ActorState::Running
    }
    fn receive_message<'a>(
        &'a mut self,
        msg: BoxedMessage,
        ctx: &'a mut Self::Context,
    ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
        Box::pin(async move {
            if msg.is::<Refresh>() {
                self.reconcile(ctx).await?;
            } else {
                let mut work = msg.downcast::<Work>().map_err(|m| {
                    drop(Owned::new(m));
                    error("invalid singleton host command")
                })?;
                let result = self.execute(&mut work, ctx).await;
                let result = work.message.finish(result);
                if let Some(reply) = work.reply {
                    drop(Owned::new(reply.send(Owned::new(result))));
                } else {
                    if let Err(e) = &result {
                        tracing::warn!(%e,"singleton TELL failed");
                    }
                    drop(Owned::new(result));
                }
            }
            Ok(Box::new(()) as BoxedMessage)
        })
    }
    fn before_stop<'a>(&'a mut self, _: &'a mut Self::Context) -> BoxedFuture<'a, ActorResult<()>> {
        Box::pin(async move {
            if let Some((_, actor)) = &self.active {
                stop_for_owned_cleanup(actor.get().as_ref()).await?;
                self.active = None;
            }
            self.factory.retire()
        })
    }
}
