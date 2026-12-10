//! 宿主层（feature `host`——09 §2.2 分层：宿主 Runner 依赖引擎）。
//!
//! A4 交付：
//! - [`ThreadPropsSpawner`]：显式引擎与组件配置传入 [`ThreadPropsFactory`]；
//! - [`cloud_proxy::CloudProxy`]：内置持久发送组件，manifest 工厂为 `parrot.cloud-proxy`；
//! - [`ProcessGatewayFactory`]：akka/ray/erlang 组件 → 真实子进程网关
//!   （本机 spawn + registry 模式注册 + 回环 TCP——Wire 序列化路径与生产一致）。

use futures::FutureExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;

use parrot::thread::system::ThreadActorSystem;
use parrot_api::types::BoxedActorRef;
use parrot_remote::system::RemoteActorSystem;
use parrot_remote::LocalLookup;

use crate::assemble::{ApplicationAdmission, DeployError, GatewayFactory, ParrotSpawner};
use crate::limits::ApplicationLimits;
use crate::manifest::{ArtifactRef, ComponentSpec, EngineKind};

mod cleanup;
pub(crate) mod operator_policy;
mod references;
pub(crate) mod routed_components;
use references::OwnedReferences;
mod gateway_admission;
mod gateway_artifacts;
mod gateway_process;
#[cfg(unix)]
#[cfg(test)]
mod group_liveness;
pub use gateway_admission::GatewayProcessBudget;
use gateway_artifacts::PrivateArtifacts;
use gateway_process::OwnedGateway;
pub mod cloud_proxy;
#[cfg(feature = "dylib")]
pub mod dylib;
#[cfg(all(test, unix))]
mod gateway_process_tests;
mod inbox;
#[cfg(feature = "wasm")]
pub mod wasm;

// ============================================================================
// parrot 组件 spawn 面（ThreadActorSystem + PropsFactory）
// ============================================================================

/// A local Props factory receives its owning engine and component configuration.
/// It must return an actor registered at `path`, or clean up its own failed spawn.
/// Once invoked, its future remains owned until completion even if the public
/// spawn waiter is cancelled. A permanently pending factory retains that work.
pub type ThreadPropsSpawn =
    fn(
        Arc<ThreadActorSystem>,
        String,
        Option<toml::Table>,
    )
        -> parrot_api::types::BoxedFuture<'static, parrot_api::types::ActorResult<BoxedActorRef>>;
pub struct ThreadPropsFactory {
    pub name: &'static str,
    pub spawn: ThreadPropsSpawn,
}
parrot_api::message::inventory::collect!(ThreadPropsFactory);

/// Cancellation-safe ownership for local Props/Wasm/trusted-native components and partial pools.
///
/// Cancelling a polled spawn does not drop a running factory. Once it returns,
/// the host stops its unclaimed instances in reverse order without starting
/// further pool members. A result is transferred only when the caller receives
/// it. Cleanup uses the original actor identities and survives cancellation of
/// its waiter. Work runs on the engine's configured runtime, independently of
/// the caller's executor. Keep that runtime alive until cleanup can finish;
/// this does not provide an asynchronous drain of a destroyed runtime.
#[derive(Clone)]
pub struct ThreadPropsSpawner {
    engine: Arc<ThreadActorSystem>,
    remote: Option<Arc<RemoteActorSystem>>,
    application_routes: Option<Arc<GatewayRoutes>>,
    application_admission: Option<ApplicationAdmission>,
    cleanup: Arc<cleanup::Registry>,
    limits: ApplicationLimits,
    #[cfg(feature = "wasm")]
    wasm: Arc<wasm::WasmHost>,
    #[cfg(feature = "dylib")]
    dylib: Arc<dylib::DylibHost>,
}

struct HostRemoteGateway {
    remote: std::sync::Weak<RemoteActorSystem>,
    engine: std::sync::Weak<ThreadActorSystem>,
}

impl parrot::system::RemoteGateway for HostRemoteGateway {
    fn lookup(&self, path: &str) -> Option<BoxedActorRef> {
        let remote = self.remote.upgrade()?;
        if let Some(local) = remote.local_actor_path(path) {
            return self.engine.upgrade()?.resolve_actor(local);
        }
        remote.gateway().lookup(path)
    }
}

impl ThreadPropsSpawner {
    /// Set input budgets for subsequent spawn requests, before copying inputs,
    /// reserving cleanup ownership or running factories. Existing clones retain
    /// their limits; cleanup capacity remains shared. Use the same policy as the
    /// assembler when customizing application budgets. This is a per-request
    /// admission policy, not an RSS or aggregate concurrent deployment limit.
    pub fn with_application_limits(mut self, limits: ApplicationLimits) -> Self {
        self.limits = limits;
        self
    }
    /// Authorize native artifacts with this exact digest for this spawner.
    /// Feature enablement alone never authorizes native execution. Clones made
    /// before this call retain their original policy; all share worker capacity.
    ///
    /// # Safety
    /// The caller guarantees the code, dependencies, metadata and hooks obey
    /// `parrot_abi::DylibLoader::load`'s full trust contract for every permitted
    /// load. A digest is an integrity identifier, not proof of those guarantees.
    /// Instances must tolerate independent drain/destruction while sibling
    /// instances or library handles remain live; shared globals are not isolated.
    ///
    /// ```compile_fail
    /// use parrot_app::host::ThreadPropsSpawner;
    /// fn authorize(spawner: ThreadPropsSpawner, digest: &str) {
    ///     let _ = spawner.with_trusted_dylib(digest);
    /// }
    /// ```
    #[cfg(feature = "dylib")]
    pub unsafe fn with_trusted_dylib(mut self, digest: &str) -> Result<Self, DeployError> {
        self.dylib = Arc::new(self.dylib.authorize(digest)?);
        Ok(self)
    }
    /// Replace native guest message grants for subsequent deployments. Native
    /// trust authorization is still separately required. Existing clones and
    /// deployed actors retain their policy; business config cannot grant access.
    #[cfg(feature = "dylib")]
    pub fn with_dylib_messaging(
        mut self,
        grants: Vec<dylib::NativeMessageGrant>,
    ) -> Result<Self, DeployError> {
        self.dylib = Arc::new(self.dylib.with_messaging(grants)?);
        Ok(self)
    }
    /// Replace discovery grants for future native deployments. Execution trust
    /// and messaging authority are independent; existing clones retain grants.
    #[cfg(feature = "dylib")]
    pub fn with_dylib_services(
        mut self,
        grants: Vec<dylib::NativeServiceGrant>,
    ) -> Result<Self, DeployError> {
        self.dylib = Arc::new(self.dylib.with_services(grants)?);
        Ok(self)
    }
    /// Failed original identities retained by this spawner and all its clones.
    pub fn pending_cleanup(&self) -> Vec<crate::cleanup::RetainedActor> {
        self.cleanup.pending()
    }
    /// Retry retained cleanup. Started retries remain on the engine runtime if
    /// this waiter is cancelled; unattempted entries remain in the journal.
    pub async fn retry_pending_cleanup(&self) -> Result<(), DeployError> {
        self.cleanup.retry().await
    }
    /// Set sandbox and artifact/cache budgets for subsequent Wasm spawns.
    /// Runtime construction is lazy and occurs on a blocking worker. A fresh
    /// preparation/cache owner is created; existing clones retain their limits.
    #[cfg(feature = "wasm")]
    pub fn with_wasm_limits(
        mut self,
        config: parrot_wasm::WasmConfig,
        limits: parrot_wasm::runtime::CompilationLimits,
    ) -> Self {
        self.wasm = Arc::new(self.wasm.with_limits(config, limits));
        self
    }
    /// Charge subsequent Wasm deployments to this shared linear-memory budget.
    #[cfg(feature = "wasm")]
    pub fn with_wasm_memory_budget(
        mut self,
        budget: parrot_wasm::runtime::LinearMemoryBudget,
    ) -> Self {
        self.wasm = Arc::new(self.wasm.with_memory_budget(budget));
        self
    }
    /// Replace optional guest messaging authority for subsequent deployments.
    /// Grants bind exact actor path, verified artifact, destination and codec.
    /// Existing clones keep their policy. CLI/Node hosts require an explicit
    /// operator policy file to grant messaging; their defaults deny all calls.
    #[cfg(feature = "wasm")]
    pub fn with_wasm_messaging(
        mut self,
        grants: Vec<wasm::WasmMessageGrant>,
    ) -> Result<Self, DeployError> {
        self.wasm = Arc::new(self.wasm.with_messaging(grants)?);
        Ok(self)
    }
    /// Replace optional discovery authority for subsequent Wasm deployments.
    /// Registration is bound to the actual actor generation and its own path.
    /// Existing clones retain their authority; limits and messaging changes
    /// preserve it. No business configuration can grant service access.
    #[cfg(feature = "wasm")]
    pub fn with_wasm_services(
        mut self,
        grants: Vec<wasm::WasmServiceGrant>,
    ) -> Result<Self, DeployError> {
        self.wasm = Arc::new(self.wasm.with_services(grants)?);
        Ok(self)
    }
    pub fn new(engine: Arc<ThreadActorSystem>) -> Self {
        Self {
            cleanup: cleanup::Registry::new(engine.runtime_handle().clone()),
            limits: ApplicationLimits::default(),
            engine,
            remote: None,
            application_routes: None,
            application_admission: None,
            #[cfg(feature = "wasm")]
            wasm: Arc::new(wasm::WasmHost::default()),
            #[cfg(feature = "dylib")]
            dylib: Arc::new(dylib::DylibHost::default()),
        }
    }
    /// Enable host factories which own network-backed application components.
    /// Component contexts use this remote system's service registry, ACL and
    /// message routes. Both injected gateways weakly reference their remote owner.
    pub fn with_remote(engine: Arc<ThreadActorSystem>, remote: Arc<RemoteActorSystem>) -> Self {
        engine.set_receptionist_gateway(Arc::new(remote.receptionist_gateway()));
        engine.set_remote_gateway(Arc::new(HostRemoteGateway {
            remote: Arc::downgrade(&remote),
            engine: Arc::downgrade(&engine),
        }));
        Self {
            cleanup: cleanup::Registry::new(engine.runtime_handle().clone()),
            limits: ApplicationLimits::default(),
            engine,
            remote: Some(remote),
            application_routes: None,
            application_admission: None,
            #[cfg(feature = "wasm")]
            wasm: Arc::new(wasm::WasmHost::default()),
            #[cfg(feature = "dylib")]
            dylib: Arc::new(dylib::DylibHost::default()),
        }
    }

    /// Use the same path registry as the remote system's ApplicationLookup.
    pub fn with_application_routes(mut self, routes: Arc<GatewayRoutes>) -> Self {
        self.application_routes = Some(routes);
        self
    }
}
#[async_trait::async_trait]
impl ParrotSpawner for ThreadPropsSpawner {
    fn spawn_application_artifact<'a>(
        &'a self,
        artifact: &'a ArtifactRef,
        paths: &'a [String],
        config: Option<&'a toml::Table>,
        admission: ApplicationAdmission,
    ) -> parrot_api::types::BoxedFuture<'a, Result<Vec<BoxedActorRef>, DeployError>> {
        let mut scoped = self.clone();
        scoped.application_admission = Some(admission);
        Box::pin(async move { scoped.spawn_artifact(artifact, paths, config).await })
    }
    fn mirror_mailbox_receipt(
        &self,
        path: &str,
        owner: &Arc<dyn parrot_api::address::ActorRef>,
    ) -> Option<parrot_api::types::BoxedFuture<'static, Result<(), DeployError>>> {
        let watch = owner.death_watch()?.id();
        let mut mailbox = self.engine.generation_mailbox(path, watch)?;
        let engine = self.engine.clone();
        let owner = owner.clone();
        let path = path.to_owned();
        Some(Box::pin(async move {
            loop {
                let result = mailbox.wait_for_prior_messages().await;
                if let Some(current) = engine.generation_mailbox(&path, watch) {
                    if !Arc::ptr_eq(&mailbox, &current) {
                        mailbox = current;
                        continue;
                    }
                    if result.is_ok() {
                        return Ok(());
                    }
                    // A concurrent DropOldest producer can evict the marker.
                    // Only a worker reply fences earlier mailbox processing.
                    if !mailbox.is_closed().await {
                        tokio::task::yield_now().await;
                        continue;
                    }
                }
                // The original worker disappeared or closed concurrently.
                // Join its owned retirement, never stop a new owner of the path.
                return parrot_api::address::stop_for_owned_cleanup(&*owner)
                    .await
                    .map_err(|error| {
                        DeployError::Engine(format!(
                            "mirror mailbox {path} retirement: {}",
                            crate::disposal::actor_error_detail(error)
                        ))
                    });
            }
        }))
    }
    async fn hook_target(&self, path: &str) -> Result<BoxedActorRef, DeployError> {
        self.engine
            .get_actor_ref(path)
            .map(|actor| Box::new(ArcActorRef(actor)) as BoxedActorRef)
            .ok_or_else(|| DeployError::Engine(format!("hook actor not found: {path}")))
    }
    fn configure(&self, resolved: &parrot_config::Resolved) -> Result<(), DeployError> {
        let actual = self.engine.config();
        let expected = parrot::thread::config::ThreadActorSystemConfig::from_resolved(resolved);
        macro_rules! check { ($($field:ident),+ $(,)?) => {$(
            if actual.$field != expected.$field {
                return Err(DeployError::Config(format!("thread.{} differs from the running engine; construct the engine from effective_config before assembly", stringify!($field))));
            }
        )+}; }
        if resolved.remote.node.node_id.is_some() && actual.name != expected.name {
            return Err(DeployError::Config(
                "thread system identity differs from effective config".into(),
            ));
        }
        check!(
            shared_pool_size,
            shared_burst_workers_max,
            shared_burst_backlog_threshold_ms,
            shared_burst_idle_timeout_ms,
            shared_queue_capacity,
            max_dedicated_threads,
            default_mailbox_capacity,
            max_context_tasks,
            default_ask_timeout,
            shutdown_timeout
        );
        Ok(())
    }
    async fn spawn_props(
        &self,
        factory: &str,
        paths: &[String],
        config: Option<&toml::Table>,
    ) -> Result<Vec<BoxedActorRef>, DeployError> {
        self.limits
            .check_host_props(factory, paths, config)
            .map_err(|error| DeployError::Config(error.to_string()))?;
        self.spawn_artifact(
            &ArtifactRef::Props {
                factory: factory.into(),
            },
            paths,
            config,
        )
        .await
    }
    fn validate_artifact(&self, artifact: &ArtifactRef) -> Result<(), DeployError> {
        match artifact {
            ArtifactRef::Props { .. } => Ok(()),
            #[cfg(feature = "wasm")]
            ArtifactRef::Wasm { digest, uri } => wasm::validate_artifact(digest, uri).map(|_| ()),
            #[cfg(feature = "dylib")]
            ArtifactRef::Dylib { digest, uri, abi } => {
                self.dylib.validate(digest, uri, *abi).map(|_| ())
            }
            other => Err(DeployError::Artifact(format!(
                "{} artifact runtime is not enabled by this spawner",
                other.kind()
            ))),
        }
    }
    async fn spawn_artifact(
        &self,
        artifact: &ArtifactRef,
        paths: &[String],
        config: Option<&toml::Table>,
    ) -> Result<Vec<BoxedActorRef>, DeployError> {
        self.limits
            .check_host_request(artifact, paths, config)
            .map_err(|error| DeployError::Config(error.to_string()))?;
        self.validate_artifact(artifact)?;
        let mut cleanup = self.cleanup.reserve(paths)?;
        if let Some(admission) = &self.application_admission {
            cleanup.ingress = Some(
                self.engine
                    .reserve_inbound_roots(paths, admission.flag().clone())
                    .map_err(|reason| DeployError::Engine(reason.into()))?,
            );
        }
        let runtime = self.engine.runtime_handle().clone();
        let owner = self.clone();
        let artifact = artifact.clone();
        let config = config.cloned();
        let (reply, result) = tokio::sync::oneshot::channel();
        let (claimed, claim) = tokio::sync::oneshot::channel();
        let creation_context = parrot_api::trace::TraceContext::current();
        // Keep the running factory and partial pool owned if the caller goes away.
        // The extra acknowledgement also covers cancellation after send succeeds
        // but before the result is polled: a buffered result is not a transfer.
        runtime.spawn(parrot_api::trace::scope(creation_context, async move {
            match owner.spawn_owned_artifact(&reply, &artifact, &cleanup, config.as_ref()).await {
                Ok(owned) => {
                    // Factory references are application code too. Preserve the
                    // originals if preparing the caller's views panics, so the
                    // owner can still retire every successfully created actor.
                    let references = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let mut references = OwnedReferences::with_capacity(owned.len());
                        for actor in owned.iter() { references.push(actor.clone_boxed()); }
                        references
                    }));
                    let references = match references {
                        Ok(references) => references,
                        Err(payload) => {
                            crate::disposal::drop_catching(payload);
                            let error = cleanup.rollback(owned, DeployError::Engine("artifact reference clone panicked".into())).await;
                            if let Err(error) = reply.send(Err(error)) {
                                tracing::warn!(?error, "cancelled artifact handoff failed");
                            }
                            return;
                        }
                    };
                    if reply.send(Ok(references)).is_ok() && claim.await.is_ok() {
                        return;
                    }
                    let error = cleanup.rollback(owned, DeployError::Engine("artifact result was not claimed".into())).await;
                    if !error.retained_actors().is_empty() {
                        tracing::error!(%error, "cancelled artifact spawn cleanup retained for retry");
                    }
                }
                Err(error) => {
                    if let Err(error) = reply.send(Err(error)) {
                        tracing::warn!(?error, "cancelled artifact spawn completed with an error");
                    }
                }
            }
        }));
        let references = result.await.map_err(|_| {
            DeployError::Engine("artifact owner exited before delivering its result".into())
        })??;
        // No suspension between receiving the references and claiming ownership.
        let _ = claimed.send(());
        Ok(references.into_inner())
    }
    async fn stop_paths(&self, paths: &[String]) -> Result<(), DeployError> {
        let mut errors = Vec::new();
        for path in paths {
            if let Some(actor) = self.engine.get_actor_ref(path) {
                if let Err(error) = actor.stop().await {
                    errors.push(format!("stop {path}: {error}"));
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(DeployError::Engine(errors.join("; ")))
        }
    }
}

impl ThreadPropsSpawner {
    async fn spawn_owned_artifact(
        &self,
        reply: &tokio::sync::oneshot::Sender<Result<OwnedReferences, DeployError>>,
        artifact: &ArtifactRef,
        cleanup: &cleanup::Scope,
        config: Option<&toml::Table>,
    ) -> Result<OwnedReferences, DeployError> {
        match artifact {
            ArtifactRef::Props { factory } => {
                self.spawn_owned_props(reply, factory, cleanup, config)
                    .await
            }
            #[cfg(feature = "wasm")]
            ArtifactRef::Wasm { digest, uri } => {
                self.wasm
                    .spawn(&self.engine, reply, digest, uri, config, cleanup)
                    .await
            }
            #[cfg(feature = "dylib")]
            ArtifactRef::Dylib { digest, uri, abi } => {
                self.dylib
                    .spawn(&self.engine, reply, (digest, uri, *abi), config, cleanup)
                    .await
            }
            other => Err(DeployError::Artifact(format!(
                "unsupported {} artifact",
                other.kind()
            ))),
        }
    }
    async fn spawn_owned_props(
        &self,
        reply: &tokio::sync::oneshot::Sender<Result<OwnedReferences, DeployError>>,
        factory: &str,
        cleanup: &cleanup::Scope,
        config: Option<&toml::Table>,
    ) -> Result<OwnedReferences, DeployError> {
        let paths = &cleanup.paths;
        if reply.is_closed() {
            return Err(DeployError::Engine("props caller cancelled".into()));
        }
        if let Some(config) = crate::durable::inbox::BackendConfig::parse(factory, config) {
            let [path] = paths.as_slice() else {
                return Err(DeployError::Config(
                    "one transactional inbox requires one instance".into(),
                ));
            };
            let (Some(remote), Some(routes)) = (&self.remote, &self.application_routes) else {
                return Err(DeployError::Config(
                    "transactional inbox requires application host routes".into(),
                ));
            };
            let config = config.map_err(DeployError::Config)?;
            let actor = inbox::spawn(
                &self.engine,
                &remote.config.node_id,
                routes,
                path,
                config,
                self.application_admission.clone(),
            )
            .await?;
            let mut owned = OwnedReferences::with_capacity(1);
            cleanup.record(&mut owned, actor).await?;
            return Ok(owned);
        }
        if factory == crate::durable::CLOUD_PROXY_FACTORY {
            if paths.len() != 1 {
                return Err(DeployError::Config("one cloud proxy owns exactly one durable stream; use separate components for separate streams".into()));
            }
            let remote = self.remote.as_ref().ok_or_else(|| {
                DeployError::Config("cloud proxy requires ThreadPropsSpawner::with_remote".into())
            })?;
            let config = crate::durable::CloudProxyConfig::from_table(config)
                .map_err(DeployError::Config)?;
            let actor =
                cloud_proxy::CloudProxy::spawn(&self.engine, remote, &paths[0], config).await?;
            let mut owned = OwnedReferences::with_capacity(1);
            cleanup.record(&mut owned, actor).await?;
            return Ok(owned);
        }
        let factory = parrot_api::message::inventory::iter::<ThreadPropsFactory>()
            .find(|f| f.name == factory)
            .ok_or_else(|| {
                DeployError::Artifact(format!(
                    "contextual thread props factory '{factory}' not registered"
                ))
            })?;
        let mut owned = OwnedReferences::with_capacity(paths.len());
        for path in paths {
            if reply.is_closed() {
                return Err(cleanup
                    .rollback(owned, DeployError::Engine("props caller cancelled".into()))
                    .await);
            }
            let result = std::panic::AssertUnwindSafe(async {
                (factory.spawn)(self.engine.clone(), path.clone(), config.cloned()).await
            })
            .catch_unwind()
            .await
            .unwrap_or_else(|payload| {
                crate::disposal::drop_catching(payload);
                Err(parrot_api::errors::ActorError::Panic(format!(
                    "props factory {} panicked at {path}",
                    factory.name
                )))
            });
            match result {
                Ok(actor) => cleanup.record(&mut owned, actor).await?,
                Err(error) => {
                    let detail = crate::disposal::actor_error_detail(error);
                    return Err(cleanup
                        .rollback(
                            owned,
                            DeployError::Engine(format!("spawn {path}: {detail}")),
                        )
                        .await);
                }
            }
        }
        Ok(owned)
    }
}

// ============================================================================
// 网关组件：真实子进程 + registry 模式注册
// ============================================================================

/// LocalLookup 适配：宿主 thread 引擎本地查找。
pub struct HostLookup {
    pub ts: Arc<ThreadActorSystem>,
}

fn mirror_descendant(
    engine: &ThreadActorSystem,
    root: &str,
    root_id: uuid::Uuid,
    path: &str,
    recipient: uuid::Uuid,
) -> bool {
    engine
        .owned_descendant(root, root_id, path)
        .and_then(|(_, child)| child.death_watch())
        .is_some_and(|watch| watch.id() == recipient)
}

#[async_trait::async_trait]
impl LocalLookup for HostLookup {
    fn owns_mirror_descendant(
        &self,
        root: &str,
        root_id: uuid::Uuid,
        path: &str,
        recipient: uuid::Uuid,
    ) -> bool {
        mirror_descendant(&self.ts, root, root_id, path, recipient)
    }
    async fn lookup(&self, path: &str) -> Option<Box<dyn parrot_api::address::ActorRef>> {
        // registry 直查（thread 引擎本地段）
        self.ts
            .get_actor_ref(path)
            .map(|r| Box::new(ArcActorRef(r)) as Box<dyn parrot_api::address::ActorRef>)
    }
}

/// Exact application paths published by successfully deployed gateways.
#[derive(Default)]
pub struct GatewayRoutes {
    pub(crate) routed: routed_components::RoutedComponents,
    // A standalone CLI owns its entire listener. Embedded hosts can share
    // routes across independent assemblies and gate each gateway separately.
    host_admission: Option<ApplicationAdmission>,
    forwarding: std::sync::RwLock<std::collections::HashMap<String, GatewayRoute>>,
    inboxes: inbox::Routes,
}
impl GatewayRoutes {
    pub(crate) fn for_run(admission: ApplicationAdmission) -> Self {
        Self {
            host_admission: Some(admission),
            ..Self::default()
        }
    }
    fn host_open(&self) -> bool {
        self.host_admission
            .as_ref()
            .is_none_or(ApplicationAdmission::is_open)
    }
}
struct GatewayRoute {
    target: String,
    admission: ApplicationAdmission,
}

/// Host-local actors and opaque gateway routes share the application's address.
pub struct ApplicationLookup {
    pub ts: Arc<ThreadActorSystem>,
    pub routes: Arc<GatewayRoutes>,
}
#[async_trait::async_trait]
impl LocalLookup for ApplicationLookup {
    fn owns_mirror_descendant(
        &self,
        root: &str,
        root_id: uuid::Uuid,
        path: &str,
        recipient: uuid::Uuid,
    ) -> bool {
        mirror_descendant(&self.ts, root, root_id, path, recipient)
    }
    async fn lookup(&self, path: &str) -> Option<BoxedActorRef> {
        if !self.routes.host_open() {
            return None;
        }
        if self.routes.routed.owns(path) {
            return self.routes.routed.lookup(path);
        }
        let (actor, tree) = self.ts.inbound_actor(path)?;
        tree.is_open().then(|| {
            Box::new(crate::wiring::WiredRef::inbound(
                actor,
                self.routes.host_admission.clone(),
                tree,
            )) as BoxedActorRef
        })
    }
    fn forwarding_target(&self, path: &str) -> Option<String> {
        if !self.routes.host_open() || self.routes.routed.owns(path) {
            return None;
        }
        self.routes
            .forwarding
            .read()
            .unwrap()
            .get(path)
            .filter(|route| route.admission.is_open())
            .map(|route| route.target.clone())
    }
    fn durable_receiver(
        &self,
        path: &str,
    ) -> Option<Arc<dyn parrot_remote::durable::DurableReceiver>> {
        if self.routes.host_open() && !self.routes.routed.owns(path) {
            self.routes.inboxes.get(path)
        } else {
            None
        }
    }
}

/// Arc<dyn ActorRef> → Box<dyn ActorRef> 适配（clone_boxed 保共享）。
#[derive(Debug)]
struct ArcActorRef(Arc<dyn parrot_api::address::ActorRef>);

/// Box an already-owned actor identity without invoking its clone callback.
pub fn shared_actor_ref(actor: Arc<dyn parrot_api::address::ActorRef>) -> BoxedActorRef {
    Box::new(ArcActorRef(actor))
}

#[async_trait::async_trait]
impl parrot_api::address::ActorRef for ArcActorRef {
    fn published_state(&self) -> Option<parrot_api::published_state::StateView> {
        self.0.published_state()
    }
    fn business_drain(&self) -> Option<parrot_api::address::BusinessDrain> {
        self.0.business_drain()
    }
    fn retirement_status(&self) -> parrot_api::address::RetirementStatus {
        self.0.retirement_status()
    }
    fn send<'a>(
        &'a self,
        msg: parrot_api::types::BoxedMessage,
    ) -> parrot_api::types::BoxedFuture<
        'a,
        parrot_api::types::ActorResult<parrot_api::types::BoxedMessage>,
    > {
        self.0.send(msg)
    }
    fn send_with_timeout<'a>(
        &'a self,
        msg: parrot_api::types::BoxedMessage,
        t: Option<std::time::Duration>,
    ) -> parrot_api::types::BoxedFuture<
        'a,
        parrot_api::types::ActorResult<parrot_api::types::BoxedMessage>,
    > {
        self.0.send_with_timeout(msg, t)
    }
    fn deliver<'a>(
        &'a self,
        msg: parrot_api::types::BoxedMessage,
    ) -> parrot_api::types::BoxedFuture<'a, parrot_api::types::ActorResult<()>> {
        self.0.deliver(msg)
    }
    fn send_with_options<'a>(
        &'a self,
        msg: parrot_api::types::BoxedMessage,
        options: parrot_api::message::MessageOptions,
    ) -> parrot_api::types::BoxedFuture<
        'a,
        parrot_api::types::ActorResult<parrot_api::types::BoxedMessage>,
    > {
        self.0.send_with_options(msg, options)
    }
    fn deliver_with_options<'a>(
        &'a self,
        msg: parrot_api::types::BoxedMessage,
        options: parrot_api::message::MessageOptions,
    ) -> parrot_api::types::BoxedFuture<'a, parrot_api::types::ActorResult<()>> {
        self.0.deliver_with_options(msg, options)
    }
    fn stop<'a>(
        &'a self,
    ) -> parrot_api::types::BoxedFuture<'a, parrot_api::types::ActorResult<()>> {
        self.0.stop()
    }
    fn path(&self) -> String {
        self.0.path()
    }
    fn is_alive<'a>(&'a self) -> parrot_api::types::BoxedFuture<'a, bool> {
        self.0.is_alive()
    }
    fn clone_boxed(&self) -> BoxedActorRef {
        Box::new(Self(self.0.clone()))
    }
    fn mailbox_id(&self) -> Option<parrot_api::address::MailboxId> {
        self.0.mailbox_id()
    }
    fn death_watch(&self) -> Option<parrot_api::death_watch::DeathWatch> {
        self.0.death_watch()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Guardians own gateway groups from spawn through actual retirement.
/// Cleanup continues independently when a caller or its Tokio runtime is dropped.
#[derive(Default)]
pub struct GatewayProcesses {
    budget: Arc<GatewayProcessBudget>,
    procs: std::sync::Mutex<std::collections::HashMap<String, GatewayDeployment>>,
    retirements: std::sync::Mutex<Vec<(String, gateway_process::Completion)>>,
    operation: tokio::sync::Mutex<()>,
    closed: tokio::sync::watch::Sender<bool>,
    routes: Arc<GatewayRoutes>,
}
struct GatewayDeployment {
    node: String,
    process: OwnedGateway,
    pending_instances: usize,
}
impl GatewayProcesses {
    pub fn budget(&self) -> Arc<GatewayProcessBudget> {
        self.budget.clone()
    }
    pub async fn kill_all(&self) -> Result<(), DeployError> {
        {
            // Seal routing and cancel active startup before waiting for its lock.
            let mut routes = self.routes.forwarding.write().unwrap();
            self.closed.send_replace(true);
            let procs = self.procs.lock().unwrap();
            let nodes: std::collections::HashSet<_> =
                procs.values().map(|owned| owned.node.as_str()).collect();
            routes.retain(|_, target| {
                let owner = target
                    .target
                    .strip_prefix("parrot://")
                    .and_then(|target| target.split_once('/'));
                owner.is_none_or(|(node, _)| !nodes.contains(node))
            });
        }
        let _operation = self.operation.lock().await;
        let children = std::mem::take(&mut *self.procs.lock().unwrap());
        // Drop all senders before awaiting any completion. Cancellation cannot
        // strand peers, and a later kill_all also waits for earlier retirements.
        drop(children);
        let completions = self.retirements.lock().unwrap().clone();
        let mut errors = Vec::new();
        for (name, mut completion) in completions {
            if let Err(error) = gateway_process::wait_for_retirement(&mut completion).await {
                errors.push(format!("{name}: {error}"));
            }
        }
        // A later shutdown or component stop must still see an unproven reap.
        self.retirements
            .lock()
            .unwrap()
            .retain(|(_, receipt)| !matches!(&*receipt.borrow(), Some(Ok(()))));
        if errors.is_empty() {
            Ok(())
        } else {
            Err(DeployError::Engine(errors.join("; ")))
        }
    }
    fn take_component(&self, name: &str) -> Option<GatewayDeployment> {
        let mut routes = self.routes.forwarding.write().unwrap();
        let child = self.procs.lock().unwrap().remove(name);
        if let Some(owned) = &child {
            let prefix = format!("parrot://{}/", owned.node);
            routes.retain(|_, route| !route.target.starts_with(&prefix));
        }
        child
    }
    async fn while_open<T>(
        &self,
        operation: impl std::future::Future<Output = Result<T, DeployError>>,
    ) -> Result<T, DeployError> {
        let mut shutdown = self.closed.subscribe();
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|closed| *closed) => Err(DeployError::Engine("gateway factory is shut down".into())),
            result = operation => result,
        }
    }
    async fn wait_component(&self, name: &str) -> Result<(), DeployError> {
        let completions: Vec<_> = self
            .retirements
            .lock()
            .unwrap()
            .iter()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .collect();
        let mut errors = Vec::new();
        for mut completion in completions {
            if let Err(error) = gateway_process::wait_for_retirement(&mut completion).await {
                errors.push(error.to_string());
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(DeployError::Engine(errors.join("; ")))
        }
    }
    /// Published component handles, not a count of live OS processes.
    /// Await `kill_all` to drain pending, cancelled and published ownership.
    pub fn child_count(&self) -> usize {
        self.procs.lock().unwrap().len()
    }
}
async fn reap(child: &mut OwnedGateway) -> Result<(), DeployError> {
    child.retire().await
}

/// One owned process per component; stopping one component preserves its peers.
#[derive(Clone)]
pub struct ProcessGatewayFactory {
    pub repo_root: PathBuf,
    pub remote: Arc<RemoteActorSystem>,
    pub procs: Arc<GatewayProcesses>,
    startup_timeout: std::time::Duration,
    jvm_classpath: Option<std::ffi::OsString>,
    jvm_environment: Vec<(String, String)>,
    node_ids: std::collections::HashMap<String, String>,
    beam_sources: std::collections::HashMap<String, PathBuf>,
    application_limits: ApplicationLimits,
}
impl ProcessGatewayFactory {
    pub fn new(repo_root: PathBuf, remote: Arc<RemoteActorSystem>) -> Self {
        Self::new_with_routes(repo_root, remote, Arc::default())
    }
    /// Use the same table supplied to `ApplicationLookup` to publish gateway paths.
    pub fn new_with_routes(
        repo_root: PathBuf,
        remote: Arc<RemoteActorSystem>,
        routes: Arc<GatewayRoutes>,
    ) -> Self {
        Self::new_with_routes_and_budget(repo_root, remote, routes, Arc::default())
    }
    /// Share one admission domain across all factories owned by this host.
    /// Every compiler and gateway group consumes a slot until actual retirement.
    pub fn new_with_routes_and_budget(
        repo_root: PathBuf,
        remote: Arc<RemoteActorSystem>,
        routes: Arc<GatewayRoutes>,
        budget: Arc<GatewayProcessBudget>,
    ) -> Self {
        Self {
            repo_root,
            remote,
            procs: Arc::new(GatewayProcesses {
                routes,
                budget,
                ..Default::default()
            }),
            startup_timeout: std::time::Duration::from_secs(90),
            jvm_classpath: std::env::var_os("PARROT_JVM_CLASSPATH"),
            jvm_environment: Vec::new(),
            node_ids: Default::default(),
            beam_sources: Default::default(),
            application_limits: ApplicationLimits::default(),
        }
    }
    pub fn with_startup_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.startup_timeout = timeout;
        self
    }
    /// Per-request input policy, copied when the factory is cloned. Process
    /// ownership slots remain shared through GatewayProcesses.
    pub fn with_application_limits(mut self, limits: ApplicationLimits) -> Self {
        self.application_limits = limits;
        self
    }
    pub fn with_jvm_classpath(mut self, classpath: impl Into<std::ffi::OsString>) -> Self {
        self.jvm_classpath = Some(classpath.into());
        self
    }
    /// Environment entries for a spawned JVM gateway. Later calls override
    /// earlier values for the same key.
    pub fn with_jvm_environment(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        let key = key.into();
        self.jvm_environment.retain(|(existing, _)| existing != &key);
        self.jvm_environment.push((key, value.into()));
        self
    }
    /// Stable node identity for one component. A certificate-backed gateway
    /// requires its certificate CN to equal this node ID.
    pub fn with_node_id(mut self, component: impl Into<String>, node: impl Into<String>) -> Self {
        self.node_ids.insert(component.into(), node.into());
        self
    }
    /// Compile an explicitly selected component source with the target OTP.
    /// Outputs remain private and owned until actual process retirement.
    pub fn with_beam_sources(
        mut self,
        sources: std::collections::HashMap<String, PathBuf>,
    ) -> Self {
        self.beam_sources = sources;
        self
    }
    pub fn procs(&self) -> Arc<GatewayProcesses> {
        self.procs.clone()
    }
    pub fn component_node(&self, name: &str) -> Option<String> {
        self.procs
            .procs
            .lock()
            .unwrap()
            .get(name)
            .map(|owned| owned.node.clone())
    }

    fn spawn_owned(
        &self,
        name: &str,
        command: &tokio::process::Command,
        inline: bool,
        artifacts: Option<Arc<PrivateArtifacts>>,
    ) -> Result<OwnedGateway, DeployError> {
        let reservation = self.procs.budget.reserve()?;
        let child = OwnedGateway::spawn_admitted(
            command,
            &self.repo_root,
            inline,
            artifacts,
            Some(reservation),
        )?;
        let mut retirements = self.procs.retirements.lock().unwrap();
        retirements.retain(|(_, receipt)| !matches!(&*receipt.borrow(), Some(Ok(()))));
        retirements.push((name.into(), child.completion()));
        Ok(child)
    }

    async fn spawn_gateway_process(
        &self,
        comp: &ComponentSpec,
        node_id: &str,
    ) -> Result<(OwnedGateway, Option<String>), DeployError> {
        if self.remote.config.scheme != "tcp" {
            return Err(DeployError::Config(
                "local JVM/Ray/Erlang gateways currently require a TCP host".into(),
            ));
        }
        let mut address = self
            .remote
            .local_addr()
            .ok_or_else(|| DeployError::Engine("app not listening".into()))?;
        if address.ip().is_unspecified() {
            address.set_ip(if address.is_ipv6() {
                std::net::Ipv6Addr::LOCALHOST.into()
            } else {
                std::net::Ipv4Addr::LOCALHOST.into()
            });
        }
        let registration = format!("parrot={address}");
        let deadline = tokio::time::Instant::now()
            .checked_add(self.startup_timeout)
            .filter(|_| !self.startup_timeout.is_zero())
            .ok_or_else(|| {
                DeployError::Config(
                    "gateway startup deadline must be positive and representable".into(),
                )
            })?;
        let mut compilation = None;
        let mut compiled_component_uri = None;
        let mut command = match comp.engine {
            EngineKind::Akka => {
                let classpath = match &self.jvm_classpath {
                    Some(path) => path.clone(),
                    None => {
                        let target = self.repo_root.join("interop/jvm/target");
                        let dependencies =
                            std::fs::read_to_string(target.join("cp.txt")).map_err(|e| {
                                DeployError::Artifact(format!(
                                    "JVM classpath: {e}; build the gateway first"
                                ))
                            })?;
                        let paths = std::iter::once(target.join("parrot-protocol-jvm-0.1.0.jar"))
                            .chain(std::env::split_paths(dependencies.trim()));
                        std::env::join_paths(paths)
                            .map_err(|e| DeployError::Artifact(e.to_string()))?
                    }
                };
                let mut cmd = tokio::process::Command::new("java");
                cmd.arg("-cp")
                    .arg(classpath)
                    .arg("parrot.protocol.jvm.ParrotGatewayMain")
                    .arg("0")
                    .arg(&registration)
                    .arg(format!("node={node_id}"))
                    .arg("7200");
                for (key, value) in &self.jvm_environment {
                    cmd.env(key, value);
                }
                cmd
            }
            EngineKind::Ray => {
                let mut cmd = tokio::process::Command::new("python3");
                cmd.current_dir(self.repo_root.join("interop/python"))
                    .env("PYTHONPATH", self.repo_root.join("interop/python"))
                    .env("RAY_ADDRESS", "local")
                    .env("RAY_USAGE_STATS_ENABLED", "0")
                    .arg(self.repo_root.join("tools/parrot-obs/ray_gateway.py"))
                    .args(["0", &registration]);
                cmd
            }
            EngineKind::Erlang => {
                let directory = self.repo_root.join("interop/erlang");
                let output = Arc::new(PrivateArtifacts::new(
                    tempfile::Builder::new()
                        .prefix("parrot-host-beam-")
                        .tempdir()
                        .map_err(|e| {
                            DeployError::Artifact(format!("Erlang output directory: {e}"))
                        })?,
                ));
                let mut compiler = tokio::process::Command::new("erlc");
                compiler
                    .current_dir(&directory)
                    .arg("-o")
                    .arg(output.path())
                    .args([
                        "parrot_gw.erl",
                        "parrot_trace.erl",
                        "parrot_component_runtime.erl",
                        "parrot_tls_crl.erl",
                        "parrot_tls_runtime.erl",
                        "parrot_beam_snapshot.erl",
                        "parrot_beam_guest.erl",
                        "parrot_beam_host.erl",
                    ])
                    .kill_on_drop(true);
                let mut compiler =
                    self.spawn_owned(&comp.name, &compiler, false, Some(output.clone()))?;
                let compiled = tokio::time::timeout_at(deadline, compiler.wait_command()).await;
                let cleanup = compiler.retire().await;
                cleanup?;
                compiled.map_err(|_| DeployError::Engine("Erlang compile deadline".into()))??;
                if let Some(source) = self.beam_sources.get(&comp.name) {
                    let component_output = output.path().join("component");
                    std::fs::create_dir(&component_output).map_err(|e| {
                        DeployError::Artifact(format!("Erlang component output: {e}"))
                    })?;
                    let mut command = tokio::process::Command::new("erlc");
                    command
                        .current_dir(source.parent().ok_or_else(|| {
                            DeployError::Artifact("Erlang source has no directory".into())
                        })?)
                        .arg("-o")
                        .arg(&component_output)
                        .arg(source)
                        .kill_on_drop(true);
                    let mut compiler =
                        self.spawn_owned(&comp.name, &command, false, Some(output.clone()))?;
                    let compiled = tokio::time::timeout_at(deadline, compiler.wait_command()).await;
                    compiler.retire().await?;
                    compiled.map_err(|_| {
                        DeployError::Engine("Erlang component compile deadline".into())
                    })??;
                    compiled_component_uri = Some(
                        url::Url::from_directory_path(&component_output)
                            .map_err(|_| {
                                DeployError::Artifact("invalid Erlang output path".into())
                            })?
                            .to_string(),
                    );
                }
                let mut cmd = tokio::process::Command::new("erl");
                cmd.args(["-noshell", "-pa"])
                    .arg(output.path())
                    .arg("-eval")
                    .arg(format!("parrot_gw:main([0, \"{registration}\"] )"));
                compilation = Some(output);
                cmd
            }
            engine => {
                return Err(DeployError::Engine(format!(
                    "engine {engine:?} has no local gateway process form"
                )))
            }
        };
        command
            .env("PARROT_NODE_ID", node_id)
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        let mut child = self.spawn_owned(
            &comp.name,
            &command,
            comp.engine == EngineKind::Ray,
            compilation,
        )?;
        let started = async {
            loop {
                child.check_running()?;
                if self
                    .remote
                    .links_snapshot()
                    .await
                    .iter()
                    .any(|(id, _, status)| {
                        id == node_id && status.get() == parrot_remote::node::NodeState::Connected
                    })
                {
                    return Ok(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        let result = tokio::time::timeout_at(deadline, started)
            .await
            .unwrap_or_else(|_| {
                Err(DeployError::Engine(format!(
                    "gateway {node_id} registration deadline"
                )))
            });
        if let Err(error) = result {
            let cleanup = reap(&mut child).await;
            return Err(match cleanup {
                Ok(()) => error,
                Err(e) => DeployError::Engine(format!("{error}; cleanup: {e}")),
            });
        }
        Ok((child, compiled_component_uri))
    }
}
#[async_trait::async_trait]
impl GatewayFactory for ProcessGatewayFactory {
    async fn hook_target(
        &self,
        comp: &ComponentSpec,
        path: &str,
    ) -> Result<BoxedActorRef, DeployError> {
        let node = self.component_node(&comp.name).ok_or_else(|| {
            DeployError::Engine(format!("component {} has no owned gateway", comp.name))
        })?;
        self.remote
            .remote_ref(&format!("parrot://{node}{path}"))
            .map(|actor| Box::new(actor) as BoxedActorRef)
            .map_err(|error| DeployError::Engine(error.to_string()))
    }
    async fn configure(&self, resolved: &parrot_config::Resolved) -> Result<(), DeployError> {
        let expected = parrot_remote::RemoteConfig::from_resolved_async(
            resolved,
            std::time::Duration::from_secs(5),
        )
        .await
        .map_err(|e| DeployError::Config(e.to_string()))?;
        let actual = &self.remote.config;
        let node = &resolved.remote.node;
        let seeds_match = actual
            .seeds
            .iter()
            .collect::<std::collections::HashSet<_>>()
            == expected
                .seeds
                .iter()
                .collect::<std::collections::HashSet<_>>();
        if (node.node_id.is_some() && actual.node_id != expected.node_id)
            || (node.bind.is_some() && actual.bind != expected.bind)
            || actual.scheme != expected.scheme
            || actual.topology_role != expected.topology_role
            || actual.direct_addr != expected.direct_addr
            || actual.extra_caps != expected.extra_caps
            || actual.knobs.unwrap_or_default() != expected.knobs.unwrap_or_default()
            || actual.receptionist_acl.default_deny != expected.receptionist_acl.default_deny
            || actual.receptionist_acl.roles != expected.receptionist_acl.roles
            || actual.receptionist_relay_acl.default_deny
                != expected.receptionist_relay_acl.default_deny
            || actual.receptionist_relay_acl.roles != expected.receptionist_relay_acl.roles
            || actual.receptionist_subscriptions != expected.receptionist_subscriptions
            || actual.receptionist_registrations != expected.receptionist_registrations
            || !seeds_match
        {
            return Err(DeployError::Config("remote host differs from effective_config; construct the host before assembly using that configuration".into()));
        }
        Ok(())
    }

    async fn start_gateway(
        &self,
        comp: &ComponentSpec,
        paths: &[String],
        version: &str,
    ) -> Result<Vec<BoxedActorRef>, DeployError> {
        self.start_application_gateway(comp, paths, version, ApplicationAdmission::open())
            .await
    }
    fn start_application_gateway<'a>(
        &'a self,
        comp: &'a ComponentSpec,
        paths: &'a [String],
        version: &'a str,
        admission: ApplicationAdmission,
    ) -> parrot_api::types::BoxedFuture<'a, Result<Vec<BoxedActorRef>, DeployError>> {
        Box::pin(
            self.procs
                .while_open(self.start_component(comp, paths, version, admission)),
        )
    }
    async fn stop_gateway(&self, comp: &ComponentSpec) -> Result<(), DeployError> {
        let _operation = self.procs.operation.lock().await;
        // Take ownership before the first RPC await: cancellation drops this
        // handle and requests retirement even if the remote stop never replies.
        let Some(mut child) = self.procs.take_component(&comp.name) else {
            return self.procs.wait_component(&comp.name).await;
        };
        let stopped = self
            .procs
            .while_open(async {
                self.remote
                    .stop_component(&child.node, &format!("/user/{}", comp.name))
                    .await
                    .map(|_| ())
                    .map_err(|e| DeployError::Engine(e.to_string()))
            })
            .await;
        let reaped = reap(&mut child.process).await;
        match (stopped, reaped) {
            (Err(stop), Err(reap)) => Err(DeployError::Engine(format!("{stop}; cleanup: {reap}"))),
            (Err(error), _) | (_, Err(error)) => Err(error),
            _ => Ok(()),
        }
    }

    fn shutdown_gateway<'a>(
        &'a self,
        comp: &'a ComponentSpec,
        timeout: std::time::Duration,
    ) -> parrot_api::types::BoxedFuture<'a, Result<(), DeployError>> {
        Box::pin(self.drain_gateway(comp, timeout))
    }
}

impl ProcessGatewayFactory {
    async fn drain_gateway(
        &self,
        comp: &ComponentSpec,
        timeout: std::time::Duration,
    ) -> Result<(), DeployError> {
        let _operation = self.procs.operation.lock().await;
        let deployment = {
            let mut routes = self.procs.routes.forwarding.write().unwrap();
            let processes = self.procs.procs.lock().unwrap();
            processes.get(&comp.name).map(|owned| {
                let prefix = format!("parrot://{}/", owned.node);
                routes.retain(|_, route| !route.target.starts_with(&prefix));
                (owned.node.clone(), owned.pending_instances)
            })
        };
        let Some((node, pending)) = deployment else {
            return self.procs.wait_component(&comp.name).await;
        };
        let (drained, aborted) = self
            .procs
            .while_open(async {
                self.remote
                    .drain_component(
                        &node,
                        &format!("/user/{}", comp.name),
                        timeout.min(std::time::Duration::from_secs(60)),
                    )
                    .await
                    .map_err(|e| DeployError::Engine(e.to_string()))
            })
            .await?;
        if drained.checked_add(aborted) != Some(pending) {
            return Err(DeployError::Engine(format!("drain {}: expected {pending} instances, received {drained} drained and {aborted} aborted", comp.name)));
        }
        if aborted != 0 {
            // The peer already retired the successful subset. Keep ownership
            // and require a receipt for the remaining instances on retry.
            self.procs
                .procs
                .lock()
                .unwrap()
                .get_mut(&comp.name)
                .expect("serialized deployment")
                .pending_instances = aborted;
            return Err(DeployError::Engine(format!(
                "drain {}: {aborted} instance(s) without confirmed business completion",
                comp.name
            )));
        }
        let mut child = self
            .procs
            .take_component(&comp.name)
            .expect("serialized deployment");
        reap(&mut child.process).await
    }
    async fn start_component(
        &self,
        comp: &ComponentSpec,
        paths: &[String],
        version: &str,
        admission: ApplicationAdmission,
    ) -> Result<Vec<BoxedActorRef>, DeployError> {
        self.application_limits
            .check_host_request(&comp.artifact, paths, comp.config.as_ref())
            .map_err(|error| DeployError::Config(error.to_string()))?;
        let mut payload = comp
            .deployment_with_limits(version, &self.application_limits)
            .map_err(DeployError::Config)?;
        if paths.len() != comp.instances.instance_count()
            || paths.iter().enumerate().any(|(index, path)| {
                let expected = match comp.instances {
                    crate::InstancePolicy::Singleton | crate::InstancePolicy::Ephemeral => {
                        format!("/user/{}", comp.name)
                    }
                    _ => format!("/user/{}-{index}", comp.name),
                };
                *path != expected
            })
        {
            return Err(DeployError::Config(
                "gateway instance paths differ from component declaration".into(),
            ));
        }
        let _operation = self.procs.operation.lock().await;
        if self.procs.procs.lock().unwrap().contains_key(&comp.name) {
            return Err(DeployError::Engine(format!(
                "component {} is already deployed",
                comp.name
            )));
        }
        self.procs.wait_component(&comp.name).await?;
        if paths.iter().any(|path| {
            self.procs
                .routes
                .forwarding
                .read()
                .unwrap()
                .contains_key(path)
        }) {
            return Err(DeployError::Config(
                "gateway application path already deployed".into(),
            ));
        }
        static NEXT_NODE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let node_id = self.node_ids.get(&comp.name).cloned().unwrap_or_else(|| {
            format!(
                "{}-{}-{}",
                comp.engine.as_str(),
                std::process::id(),
                NEXT_NODE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            )
        });
        let (mut child, compiled_uri) = self.spawn_gateway_process(comp, &node_id).await?;
        if let Some(selected) = compiled_uri {
            if let parrot_remote::admin_v2::AdminArtifactRef::Beam { uri, .. } =
                &mut payload.artifact
            {
                *uri = Some(selected);
            }
        }
        let result = async {
            // Compilation can replace the Beam URI after input admission.
            // Keep this check in the retirement scope of the owned gateway.
            self.application_limits
                .check_metadata(&payload)
                .map_err(|error| DeployError::Config(error.to_string()))?;
            let deployed = self
                .remote
                .deploy_component(&node_id, payload)
                .await
                .map_err(|e| DeployError::Engine(format!("deploy {}: {e}", comp.name)))?;
            if deployed != paths {
                return Err(DeployError::Engine(format!(
                    "deployed paths {deployed:?} differ from planned {paths:?}"
                )));
            }
            child.check_running()?;
            paths
                .iter()
                .map(|path| {
                    self.remote
                        .remote_ref(&format!("parrot://{node_id}{path}"))
                        .map(|actor| Box::new(actor) as BoxedActorRef)
                        .map_err(|e| DeployError::Engine(e.to_string()))
                })
                .collect()
        }
        .await;
        let error = match result {
            Ok(refs) => {
                let mut routes = self.procs.routes.forwarding.write().unwrap();
                if *self.procs.closed.borrow() {
                    DeployError::Engine("gateway factory is shut down".into())
                } else if paths.iter().any(|path| routes.contains_key(path)) {
                    DeployError::Config("gateway application path already deployed".into())
                } else {
                    for path in paths {
                        routes.insert(
                            path.clone(),
                            GatewayRoute {
                                target: format!("parrot://{node_id}{path}"),
                                admission: admission.clone(),
                            },
                        );
                    }
                    self.procs.procs.lock().unwrap().insert(
                        comp.name.clone(),
                        GatewayDeployment {
                            node: node_id,
                            process: child,
                            pending_instances: paths.len(),
                        },
                    );
                    return Ok(refs);
                }
            }
            Err(error) => error,
        };
        Err(match reap(&mut child).await {
            Ok(()) => error,
            Err(e) => DeployError::Engine(format!("{error}; cleanup: {e}")),
        })
    }
}
