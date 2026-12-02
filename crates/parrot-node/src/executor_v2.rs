//! Node-owned Admin V2 deployments. Accepted mutations remain owned on the
//! engine runtime when an RPC waiter disappears. Status/Stop address recorded
//! component identities, never neighboring or replacement actors by prefix.
use futures::FutureExt;
use parrot::thread::system::ThreadActorSystem;
#[cfg(test)]
use parrot_api::address::ActorRef;
#[cfg(test)]
use parrot_api::errors::ActorError;
use parrot_app::{assemble::ParrotSpawner, host::ThreadPropsSpawner};
use parrot_remote::admin_v2::{
    failed_v2, v2_err, AdminArtifactRef, AdminCommandV2, AdminInstancePolicy, AdminReplyV2 as R,
    ComponentDeploy, ComponentExecutor, ComponentStateReport, MetricsSnapshot,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Duration,
};

mod artifact;
mod callback;
mod operation;
mod reference;
mod wiring;
pub use artifact::ArtifactChannel;
use reference::{call_catching, drop_catching, ReferenceOwner};

/// Admission bounds apply before path expansion or configuration parsing.
pub const MAX_COMPONENT_INSTANCES: usize = 1024;
pub const MAX_OWNED_INSTANCES: usize = 4096;
pub const MAX_COMPONENTS: usize = 1024;
pub const MAX_CONFIG_BYTES: usize = 1024 * 1024;
pub const MAX_PENDING_OPERATIONS: usize = 64;
type Failure = (u16, String);
static NODE_OWNER: OnceLock<Arc<Owner>> = OnceLock::new();

/// Expand validated component names/policies. Callers handling untrusted
/// requests must validate count before calling this allocation helper.
pub fn instance_paths(name: &str, policy: AdminInstancePolicy) -> Vec<String> {
    match policy {
        AdminInstancePolicy::Singleton => vec![format!("/user/{name}")],
        AdminInstancePolicy::Pool { count } | AdminInstancePolicy::Sharded { count } => (0..count)
            .map(|index| format!("/user/{name}-{index}"))
            .collect(),
    }
}

#[derive(Clone)]
struct Instance {
    path: String,
    actor: Arc<ReferenceOwner>,
    cleanup_error: Option<String>,
}
impl Instance {
    fn admits_business(&self) -> bool {
        self.cleanup_error.is_none() && !self.actor.forwarding.is_closed()
    }
    fn release(self) -> Result<(), String> {
        if ReferenceOwner::release(self.actor) {
            Ok(())
        } else {
            Err(format!("release {} reference panicked", self.path))
        }
    }
}
struct Deployment {
    attempt: Option<[u8; 16]>,
    wires: BTreeMap<String, wiring::Binding>,
    wiring_barrier: wiring::WiringBarrier,
    command: ComponentDeploy,
    // One reservation through commit/failed cleanup; a redeploy gets a new token.
    generation: uuid::Uuid,
    committed: bool,
    instances: Vec<Instance>,
}
#[derive(Clone, Copy, PartialEq)]
enum DeployMode {
    Deploy,
    Stage,
    Attempt { id: [u8; 16], inspect_only: bool },
}
impl DeployMode {
    fn attempt(self) -> Option<[u8; 16]> {
        match self {
            Self::Attempt { id, .. } => Some(id),
            _ => None,
        }
    }
}
impl Deployment {
    fn root_for(&self, path: &str) -> Option<&Instance> {
        self.instances.iter().find(|i| {
            i.cleanup_error.is_none()
                && !i.actor.targets_closed()
                && (i.path == path
                    || path
                        .strip_prefix(&i.path)
                        .is_some_and(|tail| tail.starts_with('/')))
        })
    }

    fn target(
        &self,
        engine: &ThreadActorSystem,
        path: &str,
    ) -> Option<(uuid::Uuid, parrot_api::types::BoxedActorRef)> {
        if !self.committed {
            return None;
        }
        let root = self.root_for(path)?;
        if root.path == path {
            return Some((self.generation, root.actor.shared()));
        }
        let (id, child) = engine.owned_descendant(&root.path, root.actor.root_watch?, path)?;
        Some((id, parrot_app::host::shared_actor_ref(child)))
    }
}
type Selection = BTreeMap<String, uuid::Uuid>;
struct Owner {
    records: Mutex<BTreeMap<String, Deployment>>,
    wiring_permits:
        Mutex<BTreeMap<[u8; 16], (parrot_remote::admin_v2::WiringFence, std::time::Instant)>>,
    mutations: Mutex<BTreeMap<String, Weak<tokio::sync::Mutex<()>>>>,
    admission: Arc<tokio::sync::Semaphore>,
    spawner: ThreadPropsSpawner,
    policy: HostPolicy,
}
#[derive(Clone, PartialEq, Eq)]
struct HostPolicy {
    epoch_ticks: u32,
    options: crate::HostOptions,
}
impl Default for HostPolicy {
    fn default() -> Self {
        Self {
            epoch_ticks: 1,
            options: Default::default(),
        }
    }
}
impl Owner {
    fn new(engine: Arc<ThreadActorSystem>) -> Self {
        Self::with_spawner(ThreadPropsSpawner::new(engine), HostPolicy::default())
    }
    fn with_spawner(spawner: ThreadPropsSpawner, policy: HostPolicy) -> Self {
        Self {
            records: Mutex::default(),
            wiring_permits: Mutex::default(),
            mutations: Mutex::default(),
            admission: Arc::new(tokio::sync::Semaphore::new(MAX_PENDING_OPERATIONS)),
            spawner,
            policy,
        }
    }
}

/// One management owner per host. All constructors targeting the process NODE
/// share its registry, including convenience functions. Independent engines
/// should retain and clone one executor. Legacy Props factories require NODE;
/// contextual app factories, Wasm and explicitly trusted native artifacts use
/// the supplied engine. Retain/clone one executor to share ownership and quotas.
#[derive(Clone)]
pub struct NodeComponentExecutor {
    ts: Arc<ThreadActorSystem>,
    owner: Arc<Owner>,
    pub(crate) remote: Weak<parrot_remote::RemoteActorSystem>,
}
impl NodeComponentExecutor {
    pub(crate) fn mirror_mailbox_receipt(
        address: &parrot_remote::component_instance::ComponentAddress,
    ) -> Option<parrot_api::types::BoxedFuture<'static, Result<(), String>>> {
        let actor = Arc::from(Self::node_instance(
            &address.component,
            address.generation,
            &address.path,
        )?);
        Self::path_mailbox_receipt(&address.path, &actor)
    }
    pub(crate) fn path_mailbox_receipt(
        path: &str,
        actor: &Arc<dyn parrot_api::address::ActorRef>,
    ) -> Option<parrot_api::types::BoxedFuture<'static, Result<(), String>>> {
        use parrot_app::assemble::ParrotSpawner;
        let receipt = NODE_OWNER
            .get()?
            .spawner
            .mirror_mailbox_receipt(path, actor)?;
        Some(Box::pin(
            async move { receipt.await.map_err(|e| e.to_string()) },
        ))
    }
    pub(crate) fn node_instance(
        component: &str,
        generation: [u8; 16],
        path: &str,
    ) -> Option<parrot_api::types::BoxedActorRef> {
        let records = NODE_OWNER.get()?.records.lock().unwrap();
        let entry = records.get(component)?;
        let (id, reference) = entry.target(&crate::NODE.get()?.ts, path)?;
        (id.as_bytes() == &generation).then_some(reference)
    }
    pub fn new(ts: Arc<ThreadActorSystem>) -> Self {
        let owner = if is_node_engine(&ts) {
            NODE_OWNER
                .get_or_init(|| Arc::new(Owner::new(ts.clone())))
                .clone()
        } else {
            Arc::new(Owner::new(ts.clone()))
        };
        Self {
            ts,
            owner,
            remote: Weak::new(),
        }
    }

    /// Install explicit process limits before any deployment owner is used.
    /// An existing owner must never be silently replaced or reconfigured.
    pub(crate) fn for_running_node(
        ts: Arc<ThreadActorSystem>,
        epoch_ticks: Option<u32>,
        options: &crate::HostOptions,
    ) -> Result<Self, String> {
        if !is_node_engine(&ts) {
            return Err("invalid Node component engine".into());
        }
        Self::with_host_options(ts, epoch_ticks, options)
    }

    /// Configure an independent executor using previously granted native trust.
    /// NODE constructors share its existing owner only if policy matches; an
    /// initialized owner can never be silently reconfigured or lose its records.
    /// This constructor requests the default Wasm budget (one epoch tick).
    /// To reuse a running NODE with a custom budget, use `new` instead.
    #[cfg(feature = "dylib")]
    pub fn with_native_trust(
        ts: Arc<ThreadActorSystem>,
        native: &crate::NativeTrust,
    ) -> Result<Self, String> {
        Self::with_host_options(
            ts,
            None,
            &crate::HostOptions {
                native: native.clone(),
                native_messaging: Default::default(),
                native_services: Default::default(),
                #[cfg(feature = "wasm")]
                wasm_messaging: Default::default(),
                #[cfg(feature = "wasm")]
                wasm_services: Default::default(),
            },
        )
    }

    /// Bind immutable operator authority and a finite Wasm epoch budget.
    /// Existing NODE owners must have the same normalized authority and budget.
    pub fn with_host_options(
        ts: Arc<ThreadActorSystem>,
        epoch_ticks: Option<u32>,
        options: &crate::HostOptions,
    ) -> Result<Self, String> {
        if epoch_ticks == Some(0) {
            return Err("invalid Node Wasm budget".into());
        }
        #[cfg(not(feature = "wasm"))]
        if epoch_ticks.is_some() {
            return Err("Node Wasm budget requires the wasm feature".into());
        }
        let policy = HostPolicy {
            epoch_ticks: epoch_ticks.unwrap_or(1),
            options: options.clone(),
        };
        let spawner = ThreadPropsSpawner::new(ts.clone());
        #[cfg(feature = "wasm")]
        let spawner = if let Some(epoch_ticks) = epoch_ticks {
            spawner.with_wasm_limits(
                parrot_wasm::WasmConfig {
                    epoch_deadline: epoch_ticks.into(),
                    ..Default::default()
                },
                Default::default(),
            )
        } else {
            spawner
        };
        #[cfg(feature = "wasm")]
        let spawner = spawner
            .with_wasm_messaging(options.wasm_messaging.grants().to_vec())
            .and_then(|spawner| spawner.with_wasm_services(options.wasm_services.grants().to_vec()))
            .map_err(|error| error.to_string())?;
        #[cfg(feature = "dylib")]
        let spawner = options.native.configure(spawner)?;
        #[cfg(feature = "dylib")]
        let spawner = spawner
            .with_dylib_messaging(options.native_messaging.grants().to_vec())
            .and_then(|spawner| {
                spawner.with_dylib_services(options.native_services.grants().to_vec())
            })
            .map_err(|error| error.to_string())?;
        let candidate = Arc::new(Owner::with_spawner(spawner, policy.clone()));
        let owner = if is_node_engine(&ts) {
            NODE_OWNER.get_or_init(|| candidate).clone()
        } else {
            candidate
        };
        if owner.policy != policy {
            return Err(
                "Node component owner was already initialized with a different host policy".into(),
            );
        }
        Ok(Self {
            ts,
            owner,
            remote: Weak::new(),
        })
    }

    async fn owned(
        &self,
        req_id: u64,
        target: &'static str,
        work: impl std::future::Future<Output = R> + Send + 'static,
    ) -> R {
        let mut operation = operation::Operation::new(work, target);
        let permit = match self.owner.admission.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                return operation.finish_reply(failed_v2(
                    req_id,
                    v2_err::SPAWN_FAILED,
                    "node management operation limit reached",
                ));
            }
        };
        operation.permit = Some(permit);
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let context = operation.context.clone();
        self.ts
            .runtime_handle()
            .spawn(parrot_api::trace::scope(context, async move {
                let reply = operation.run(req_id).await;
                let _ = sender.send(reply);
            }));
        receiver.await.unwrap_or_else(|_| {
            failed_v2(
                req_id,
                v2_err::SPAWN_FAILED,
                "node management owner runtime stopped",
            )
        })
    }

    async fn query<F: std::future::Future<Output = R>>(
        &self,
        req_id: u64,
        target: &'static str,
        work: impl FnOnce(Arc<callback::Cleanup>) -> F,
    ) -> R {
        let cleanup = Arc::new(callback::Cleanup::default());
        let mut operation = operation::Operation::query(work(cleanup.clone()), target, cleanup);
        parrot_api::trace::scope(operation.context.clone(), async move {
            operation.run(req_id).await
        })
        .await
    }

    fn operation_locks(&self, mut names: Vec<String>) -> Vec<Arc<tokio::sync::Mutex<()>>> {
        names.sort();
        names.dedup();
        let mut locks = self.owner.mutations.lock().unwrap();
        locks.retain(|_, lock| lock.strong_count() != 0);
        names
            .into_iter()
            .map(|name| {
                if let Some(lock) = locks.get(&name).and_then(Weak::upgrade) {
                    return lock;
                }
                let lock = Arc::new(tokio::sync::Mutex::new(()));
                locks.insert(name, Arc::downgrade(&lock));
                lock
            })
            .collect()
    }
    async fn lock_selection(
        &self,
        prefix: &str,
    ) -> (Vec<tokio::sync::OwnedMutexGuard<()>>, Selection) {
        let selection: Selection = {
            let records = self.owner.records.lock().unwrap();
            let all = matches!(prefix, "/" | "/user" | "/user/");
            let exact = prefix
                .strip_prefix("/user/")
                .filter(|name| records.contains_key(*name));
            records
                .iter()
                .filter(|(name, entry)| {
                    all || exact.map_or_else(
                        || {
                            entry.instances.iter().any(|i| i.path == prefix)
                                || (!entry.committed
                                    && instance_paths(name, entry.command.instances)
                                        .iter()
                                        .any(|path| path == prefix))
                        },
                        |selected| selected == name.as_str(),
                    )
                })
                .map(|(name, entry)| (name.clone(), entry.generation))
                .collect()
        };
        let locks = self.operation_locks(selection.keys().cloned().collect());
        let mut guards = Vec::new();
        for lock in locks {
            guards.push(lock.lock_owned().await);
        }
        (guards, selection)
    }

    fn selected(&self, prefix: &str, selection: &Selection) -> Vec<(String, Instance)> {
        let records = self.owner.records.lock().unwrap();
        let all = matches!(prefix, "/" | "/user" | "/user/");
        let exact_component = prefix
            .strip_prefix("/user/")
            .filter(|name| records.contains_key(*name));
        records
            .iter()
            .filter(|(name, entry)| {
                selection
                    .get(*name)
                    .is_some_and(|generation| generation == &entry.generation)
            })
            .flat_map(|(name, entry)| {
                entry
                    .instances
                    .iter()
                    .filter(move |instance| {
                        all || exact_component
                            .map_or(instance.path == prefix, |selected| selected == name)
                    })
                    .map(move |instance| (name.clone(), instance.clone()))
            })
            .collect()
    }

    fn retire_record(&self, component: &str, instance: &Instance, error: Option<String>) {
        let mut records = self.owner.records.lock().unwrap();
        if let Some(entry) = records.get_mut(component) {
            if let Some(error) = error {
                if let Some(owned) = entry
                    .instances
                    .iter_mut()
                    .find(|i| Arc::ptr_eq(&i.actor, &instance.actor))
                {
                    owned.cleanup_error = Some(error);
                }
            } else {
                entry
                    .instances
                    .retain(|i| !Arc::ptr_eq(&i.actor, &instance.actor));
            }
            if entry.instances.is_empty() {
                records.remove(component);
            }
        }
    }

    async fn start_deployment(
        &self,
        req_id: u64,
        command: &ComponentDeploy,
        mode: DeployMode,
    ) -> R {
        if let Err((code, detail)) = validate(command) {
            return failed_v2(req_id, code, detail);
        }
        let owner = self.clone();
        let command = command.clone();
        let target = if mode == DeployMode::Deploy {
            "node/deploy"
        } else {
            "node/stage"
        };
        self.owned(req_id, target, async move {
            owner.deploy_owned(req_id, command, mode).await
        })
        .await
    }

    async fn deploy_owned(&self, req_id: u64, command: ComponentDeploy, mode: DeployMode) -> R {
        let _mutation = self
            .operation_locks(vec![command.name.clone()])
            .remove(0)
            .lock_owned()
            .await;
        let bytes = command.config.clone();
        let config = match self
            .ts
            .runtime_handle()
            .spawn_blocking(move || parse_config(bytes.as_deref()))
            .await
        {
            Ok(Ok(config)) => config,
            Ok(Err((code, detail))) => return failed_v2(req_id, code, detail),
            Err(error) => {
                return failed_v2(
                    req_id,
                    v2_err::SPAWN_FAILED,
                    format!("config worker: {error}"),
                )
            }
        };
        let existing = {
            let records = self.owner.records.lock().unwrap();
            records.get(&command.name).map(|entry| {
                (
                    entry.committed && entry.command == command,
                    entry.instances.clone(),
                    entry.attempt,
                    entry.generation,
                )
            })
        };
        if let Some((same, instances, attempt, generation)) = existing {
            if mode == DeployMode::Stage || (mode.attempt().is_some() && mode.attempt() != attempt)
            {
                return failed_v2(
                    req_id,
                    v2_err::SPAWN_FAILED,
                    "candidate component already owned",
                );
            }
            let mut live = same && instances.len() == command.instances.instance_count();
            for instance in &instances {
                live &= instance.admits_business() && instance_alive(instance, None).await;
            }
            return if live {
                if mode.attempt().is_some() {
                    return R::ComponentGeneration {
                        req_id,
                        generation: *generation.as_bytes(),
                        remaining: instances.len() as u32,
                    };
                }
                R::Deployed {
                    req_id,
                    instances: instances.into_iter().map(|i| i.path).collect(),
                }
            } else {
                failed_v2(req_id, v2_err::SPAWN_FAILED, "component already owned with a different specification or unavailable instances; stop it before redeploying")
            };
        }
        if matches!(
            mode,
            DeployMode::Attempt {
                inspect_only: true,
                ..
            }
        ) {
            return not_found(req_id, &command.name);
        }
        let paths = instance_paths(&command.name, command.instances);
        let generation = uuid::Uuid::new_v4();
        {
            let mut records = self.owner.records.lock().unwrap();
            let root = format!("/user/{}", command.name);
            let reserved: BTreeSet<_> = paths.iter().chain(std::iter::once(&root)).collect();
            if records.iter().any(|(name, entry)| {
                let other_root = format!("/user/{name}");
                let other_paths = instance_paths(name, entry.command.instances);
                other_paths
                    .iter()
                    .chain(std::iter::once(&other_root))
                    .any(|path| reserved.contains(path))
            }) {
                return failed_v2(
                    req_id,
                    v2_err::SPAWN_FAILED,
                    "component root or instance path conflicts with an owned deployment",
                );
            }
            if records.len() >= MAX_COMPONENTS
                || records
                    .values()
                    .map(|entry| entry.command.instances.instance_count())
                    .sum::<usize>()
                    + command.instances.instance_count()
                    > MAX_OWNED_INSTANCES
            {
                return failed_v2(
                    req_id,
                    v2_err::SPAWN_FAILED,
                    "node component/instance ownership limit reached",
                );
            }
            records.insert(
                command.name.clone(),
                Deployment {
                    attempt: mode.attempt(),
                    wires: BTreeMap::new(),
                    wiring_barrier: Default::default(),
                    command: command.clone(),
                    generation,
                    committed: false,
                    instances: vec![],
                },
            );
        }
        if paths
            .iter()
            .any(|path| self.ts.get_actor_ref(path).is_some())
        {
            self.owner.records.lock().unwrap().remove(&command.name);
            return failed_v2(
                req_id,
                v2_err::SPAWN_FAILED,
                "component path already belongs to another actor",
            );
        }
        match self.spawn(&command, &paths, config.as_ref()).await {
            Ok(instances) => {
                self.owner.records.lock().unwrap().insert(
                    command.name.clone(),
                    Deployment {
                        attempt: mode.attempt(),
                        wires: BTreeMap::new(),
                        wiring_barrier: Default::default(),
                        command,
                        generation,
                        committed: true,
                        instances,
                    },
                );
                if mode != DeployMode::Deploy {
                    return R::ComponentGeneration {
                        req_id,
                        generation: *generation.as_bytes(),
                        remaining: paths.len() as u32,
                    };
                }
                R::Deployed {
                    req_id,
                    instances: paths,
                }
            }
            Err((failure, retained)) => {
                let mut records = self.owner.records.lock().unwrap();
                records.remove(&command.name);
                if !retained.is_empty() {
                    records.insert(
                        command.name.clone(),
                        Deployment {
                            attempt: mode.attempt(),
                            wires: BTreeMap::new(),
                            wiring_barrier: Default::default(),
                            command,
                            generation,
                            committed: false,
                            instances: retained,
                        },
                    );
                }
                failed_v2(req_id, failure.0, failure.1)
            }
        }
    }

    async fn spawn(
        &self,
        command: &ComponentDeploy,
        paths: &[String],
        config: Option<&toml::Table>,
    ) -> Result<Vec<Instance>, (Failure, Vec<Instance>)> {
        let contextual = match &command.artifact {
            AdminArtifactRef::Props { factory } => {
                parrot_api::message::inventory::iter::<parrot_app::host::ThreadPropsFactory>()
                    .any(|entry| entry.name == factory)
            }
            _ => true,
        };
        if contextual {
            let artifact = match &command.artifact {
                AdminArtifactRef::Props { factory } => parrot_app::manifest::ArtifactRef::Props {
                    factory: factory.clone(),
                },
                #[cfg(feature = "wasm")]
                AdminArtifactRef::Wasm { digest, uri } => parrot_app::manifest::ArtifactRef::Wasm {
                    digest: digest.clone(),
                    uri: uri.clone(),
                },
                #[cfg(feature = "dylib")]
                AdminArtifactRef::Dylib { digest, uri, abi } => {
                    parrot_app::manifest::ArtifactRef::Dylib {
                        digest: digest.clone(),
                        uri: uri.clone(),
                        abi: *abi,
                    }
                }
                _ => {
                    return Err((
                        (
                            v2_err::DIALECT_MISMATCH,
                            "artifact runtime not enabled on this node".into(),
                        ),
                        vec![],
                    ))
                }
            };
            return self
                .owner
                .spawner
                .spawn_artifact(&artifact, paths, config)
                .await
                .map(|actors| {
                    paths
                        .iter()
                        .cloned()
                        .zip(actors)
                        .map(|(path, actor)| Instance {
                            path: path.clone(),
                            actor: ReferenceOwner::new(path, Arc::from(actor)),
                            cleanup_error: None,
                        })
                        .collect()
                })
                .map_err(|error| {
                    let retained = error
                        .retained_actors()
                        .iter()
                        .map(|actor| Instance {
                            path: actor.path.clone(),
                            actor: ReferenceOwner::new(actor.path.clone(), actor.actor.clone()),
                            cleanup_error: Some(actor.error.clone()),
                        })
                        .collect();
                    (map_app_error(error), retained)
                });
        }
        let AdminArtifactRef::Props { factory } = &command.artifact else {
            unreachable!()
        };
        if !is_node_engine(&self.ts) {
            return Err((
                (
                    v2_err::SPAWN_FAILED,
                    "engine mismatch: legacy PropsFactory spawns on NODE singleton".into(),
                ),
                vec![],
            ));
        }
        if config.is_some_and(|table| !table.is_empty()) {
            return Err(((v2_err::SPAWN_FAILED, "legacy PropsFactory cannot consume component config; register a ThreadPropsFactory".into()), vec![]));
        }
        let Some(factory) = parrot_remote::admin::find_factory(factory) else {
            return Err((
                (
                    v2_err::FACTORY_NOT_FOUND,
                    format!("PropsFactory '{factory}' not registered"),
                ),
                vec![],
            ));
        };
        let mut instances = Vec::new();
        for path in paths {
            let boundary = callback::Cleanup::default();
            let result = callback::run(&boundary, || (factory.spawn)(path)).await;
            let failure = match result {
                Ok(Ok(actor)) => {
                    // The factory may have completed an actor before its future's
                    // destructor failed. Keep that actor in the rollback cohort.
                    instances.push(Instance {
                        path: path.clone(),
                        actor: ReferenceOwner::new(path.clone(), Arc::from(actor)),
                        cleanup_error: None,
                    });
                    None
                }
                Ok(Err(error)) => {
                    let mut error = boundary.owned(error);
                    let detail = boundary.call(|| error.value().to_string()).ok();
                    error.retire();
                    detail
                }
                Err(()) => None,
            };
            let failure = if boundary.failed() {
                let panic = format!("Props factory {} panicked", factory.name);
                Some(match failure {
                    Some(detail) if !detail.is_empty() => format!("{detail}; {panic}"),
                    _ => panic,
                })
            } else {
                failure
            };
            if let Some(failure) = failure {
                let (retained, cleanup) = rollback(instances).await;
                return Err((
                    (
                        v2_err::SPAWN_FAILED,
                        format!("spawn {path}: {failure}{cleanup}"),
                    ),
                    retained,
                ));
            }
        }
        Ok(instances)
    }

    async fn stop_owned(&self, req_id: u64, prefix: String) -> R {
        let (_mutation, selection) = self.lock_selection(&prefix).await;
        let selected = self.selected(&prefix, &selection);
        if selected.is_empty() {
            return not_found(req_id, &prefix);
        }
        let mut errors = Vec::new();
        for (_, instance) in &selected {
            instance.actor.close_admission();
        }
        for (component, instance) in selected.into_iter().rev() {
            let error = stop_instance(&instance).await.err();
            self.retire_record(&component, &instance, error.clone());
            if let Some(error) = error {
                errors.push(format!("{}: {error}", instance.path));
            }
            if let Err(error) = instance.release() {
                errors.push(error);
            }
        }
        if errors.is_empty() {
            R::Stopped { req_id }
        } else {
            failed_v2(req_id, v2_err::SPAWN_FAILED, errors.join("; "))
        }
    }

    async fn drain_owned(&self, req_id: u64, prefix: String, deadline: tokio::time::Instant) -> R {
        let Ok((_mutation, selection)) =
            tokio::time::timeout_at(deadline, self.lock_selection(&prefix)).await
        else {
            return failed_v2(
                req_id,
                v2_err::DRAIN_TIMEOUT,
                "drain deadline expired while another management operation was running",
            );
        };
        let selected = self.selected(&prefix, &selection);
        if selected.is_empty() {
            return not_found(req_id, &prefix);
        }
        for (_, instance) in &selected {
            instance.actor.close_admission();
        }
        self.drain_instances(req_id, selected, deadline, DrainMode::Node)
            .await
    }

    async fn drain_instances(
        &self,
        req_id: u64,
        selected: Vec<(String, Instance)>,
        deadline: tokio::time::Instant,
        mode: DrainMode,
    ) -> R {
        let (mut drained, mut aborted) = (0, 0);
        let mut disposal_errors = Vec::new();
        for (component, instance) in selected.into_iter().rev() {
            // A real actor control message acknowledges preceding queued work
            // AND its currently executing handler. Queue length cannot do this.
            let outcome = if tokio::time::Instant::now() >= deadline {
                None
            } else {
                match std::panic::AssertUnwindSafe(async {
                    let operation = async {
                        if !instance.actor.forwarding.wait().await {
                            return Err("target completion of a forwarded call is unknown".into());
                        }
                        if !instance.actor.retired_after_barrier() {
                            wait_for_business(&self.ts, &instance, mode).await?;
                            instance.actor.record_drain_barrier();
                        }
                        stop_instance(&instance).await
                    };
                    tokio::time::timeout_at(deadline, operation).await.ok()
                })
                .catch_unwind()
                .await
                {
                    Ok(outcome) => outcome,
                    Err(payload) => {
                        drop_catching(payload);
                        Some(Err("actor drain callback panicked".into()))
                    }
                }
            };
            match outcome {
                Some(Ok(())) => {
                    drained += 1;
                    self.retire_record(&component, &instance, None);
                }
                Some(Err(error)) => {
                    aborted += 1;
                    self.retire_record(&component, &instance, Some(error));
                }
                None => {
                    aborted += 1;
                }
            }
            if let Err(error) = instance.release() {
                disposal_errors.push(error);
            }
        }
        if !disposal_errors.is_empty() {
            return failed_v2(
                req_id,
                v2_err::SPAWN_FAILED,
                format!(
                    "drained={drained} aborted={aborted}; {}",
                    disposal_errors.join("; ")
                ),
            );
        }
        R::Drained {
            req_id,
            drained,
            aborted,
        }
    }

    async fn states(&self, prefix: &str, cleanup: &callback::Cleanup) -> Vec<ComponentStateReport> {
        // Snapshot identity and version under one lock; a later redeploy must
        // not label an old instance with the replacement's version.
        let rows = {
            let records = self.owner.records.lock().unwrap();
            let all = matches!(prefix, "/" | "/user" | "/user/");
            let exact = prefix
                .strip_prefix("/user/")
                .filter(|name| records.contains_key(*name));
            let mut rows = Vec::new();
            for (name, entry) in records.iter() {
                let selected =
                    |path: &str| all || exact.map_or(path == prefix, |component| component == name);
                if !entry.committed && entry.instances.is_empty() {
                    for path in instance_paths(name, entry.command.instances) {
                        if selected(&path) {
                            rows.push((path, entry.command.version.clone(), None));
                        }
                    }
                } else {
                    for instance in &entry.instances {
                        if selected(&instance.path) {
                            // Capture the management decision with the identity.
                            // Liveness callbacks run later and may overlap stop.
                            let state = if instance.cleanup_error.is_some() {
                                Some("cleanup_failed")
                            } else if instance.actor.targets_closed() {
                                Some("draining")
                            } else if instance.actor.forwarding.is_closed() {
                                Some("forwarding_sealed")
                            } else {
                                None
                            };
                            rows.push((
                                instance.path.clone(),
                                if entry.committed {
                                    entry.command.version.clone()
                                } else {
                                    String::new()
                                },
                                Some((instance.clone(), state)),
                            ));
                        }
                    }
                }
            }
            rows
        };
        let mut result = Vec::new();
        for (path, version, instance) in rows {
            let state = match instance {
                None => "deploying",
                Some((_, Some(state))) => state,
                Some((instance, None)) => {
                    if instance_alive(&instance, Some(cleanup)).await {
                        "running"
                    } else {
                        "unavailable"
                    }
                }
            };
            result.push(ComponentStateReport {
                path,
                version,
                state: state.into(),
            });
        }
        result
    }

    async fn metrics_snapshot(&self, cleanup: &callback::Cleanup) -> MetricsSnapshot {
        let states = self.states("/user/", cleanup).await;
        let components = self.owner.records.lock().unwrap().len() as u64;
        MetricsSnapshot {
            ts_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or_default(),
            runtime: format!("parrot/{}", env!("CARGO_PKG_VERSION")),
            components,
            component_states: states,
            processes: self.ts.actor_count() as u64,
            ..Default::default()
        }
    }
}

fn is_node_engine(ts: &Arc<ThreadActorSystem>) -> bool {
    crate::NODE
        .get()
        .is_some_and(|node| Arc::ptr_eq(&node.ts, ts))
}
fn not_found(req_id: u64, prefix: &str) -> R {
    failed_v2(
        req_id,
        v2_err::COMPONENT_NOT_FOUND,
        format!("no owned instances selected by {prefix}"),
    )
}
fn map_app_error(error: parrot_app::DeployError) -> Failure {
    let code = match error.primary_error() {
        parrot_app::DeployError::ArtifactDigest(_) => v2_err::ARTIFACT_DIGEST,
        parrot_app::DeployError::Artifact(_) => v2_err::ARTIFACT_FETCH,
        _ => v2_err::SPAWN_FAILED,
    };
    (code, error.to_string())
}
fn validate(command: &ComponentDeploy) -> Result<(), Failure> {
    let bad = |detail: &str| (v2_err::SPAWN_FAILED, detail.into());
    let name = &command.name;
    if name.is_empty()
        || name.len() > 1024
        || matches!(name.as_str(), "." | "..")
        || !name
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return Err(bad("invalid component path segment"));
    }
    if !matches!(
        command.artifact,
        AdminArtifactRef::Props { .. }
            | AdminArtifactRef::Wasm { .. }
            | AdminArtifactRef::Dylib { .. }
    ) {
        return Err((
            v2_err::DIALECT_MISMATCH,
            "unsupported artifact dialect".into(),
        ));
    }
    if command.version.len() > 256 || !parrot_app::manifest::is_valid_semver(&command.version) {
        return Err(bad("invalid component semantic version"));
    }
    if !(1..=MAX_COMPONENT_INSTANCES).contains(&command.instances.instance_count()) {
        return Err(bad("instance count must be in 1..=1024"));
    }
    if command
        .config
        .as_ref()
        .is_some_and(|bytes| bytes.len() > MAX_CONFIG_BYTES)
    {
        return Err(bad("component config exceeds byte limit"));
    }
    match &command.artifact {
        AdminArtifactRef::Props { factory } if factory.is_empty() || factory.len() > 1024 => {
            return Err(bad("invalid Props factory name length"))
        }
        AdminArtifactRef::Wasm { digest, uri } | AdminArtifactRef::Dylib { digest, uri, .. }
            if digest.len() > 71 || uri.len() > 8192 =>
        {
            return Err(bad("artifact metadata exceeds byte limit"))
        }
        _ => {}
    }
    Ok(())
}
fn parse_config(bytes: Option<&[u8]>) -> Result<Option<toml::Table>, Failure> {
    bytes
        .map(|bytes| {
            let text = std::str::from_utf8(bytes).map_err(|_| {
                (
                    v2_err::SPAWN_FAILED,
                    "component config must be UTF-8 TOML".into(),
                )
            })?;
            toml::from_str(text)
                .map_err(|e| (v2_err::SPAWN_FAILED, format!("component config: {e}")))
        })
        .transpose()
}

async fn instance_alive(instance: &Instance, parent: Option<&callback::Cleanup>) -> bool {
    let cleanup = callback::Cleanup::default();
    let _report = cleanup.report_to(parent);
    match callback::run(&cleanup, || instance.actor.is_alive()).await {
        Ok(alive) if !cleanup.failed() => alive,
        _ => {
            let _ = call_catching(|| {
                tracing::warn!(path = %instance.path, "Node liveness callback panicked");
            });
            false
        }
    }
}

async fn stop_instance(instance: &Instance) -> Result<(), String> {
    callback::discard(
        || parrot_api::address::stop_for_cleanup(&**instance.actor),
        |result| match result {
            Ok(()) => Ok(()),
            Err(error) => Err(error.to_string()),
        },
        "actor stop panicked",
    )
    .await
}
#[derive(Clone, Copy)]
enum DrainMode {
    Node,
    Deployment,
}

async fn wait_for_business(
    engine: &ThreadActorSystem,
    instance: &Instance,
    mode: DrainMode,
) -> Result<(), String> {
    if let Some(drain) = instance.actor.custom_drain()? {
        drain.seal();
        return drain.wait().await.map_err(|error| error.to_string());
    }
    if let Some(watch) = instance.actor.root_watch {
        return engine
            .drain_dynamic_tree(&instance.path, watch)
            .await
            .map_err(|error| error.to_string());
    }
    if matches!(mode, DrainMode::Deployment) {
        return Err(format!(
            "cannot confirm business drain for {}",
            instance.path
        ));
    }
    callback::discard(
        || {
            instance.actor.send(Box::new(
                parrot::thread::envelope::ControlMessage::HealthCheck,
            ))
        },
        |result| result.as_ref().map(|_| ()).map_err(ToString::to_string),
        "actor drain callback panicked",
    )
    .await
}
async fn rollback(instances: Vec<Instance>) -> (Vec<Instance>, String) {
    let mut retained = Vec::new();
    let mut errors = String::new();
    for mut instance in instances.into_iter().rev() {
        if let Err(error) = stop_instance(&instance).await {
            errors.push_str(&format!("; rollback {}: {error}", instance.path));
            instance.cleanup_error = Some(error);
            retained.push(instance);
        } else if let Err(error) = instance.release() {
            errors.push_str(&format!("; rollback {error}"));
        }
    }
    retained.reverse();
    (retained, errors)
}

impl NodeComponentExecutor {
    async fn retirement_phase(
        &self,
        req_id: u64,
        name: &str,
        generation: [u8; 16],
        timeout_ms: u64,
        phase: Option<parrot_remote::admin_v2::ForwardingBarrier>,
    ) -> R {
        use parrot_remote::admin_v2::ForwardingBarrier;
        if name.is_empty() || name.len() > 1024 {
            return failed_v2(req_id, v2_err::COMPONENT_CHANGED, "invalid component name");
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms.min(60_000));
        let name = name.to_owned();
        let owner = self.clone();
        self.owned(req_id, "node/retire", async move {
            let lock = owner.operation_locks(vec![name.clone()]).remove(0);
            let Ok(_guard) = tokio::time::timeout_at(deadline, lock.lock_owned()).await else {
                return failed_v2(
                    req_id,
                    v2_err::DRAIN_TIMEOUT,
                    "component mutation lock timeout",
                );
            };
            let selected: Vec<_> = {
                let records = owner.owner.records.lock().unwrap();
                let Some(entry) = records.get(&name) else {
                    return not_found(req_id, &name);
                };
                if !entry.committed || *entry.generation.as_bytes() != generation {
                    return failed_v2(
                        req_id,
                        v2_err::COMPONENT_CHANGED,
                        "deployment generation changed",
                    );
                }
                if entry.wiring_barrier.held {
                    return failed_v2(
                        req_id,
                        v2_err::COMPONENT_CHANGED,
                        "wiring is held for activation",
                    );
                }
                // Serialize retirement admission with Hold's source-ready check.
                for instance in &entry.instances {
                    match phase {
                        Some(ForwardingBarrier::Seal) => instance.actor.forwarding.close(),
                        Some(ForwardingBarrier::Wait) if !instance.actor.forwarding.is_closed() => {
                            return failed_v2(
                                req_id,
                                v2_err::COMPONENT_CHANGED,
                                "forwarding admission is open",
                            )
                        }
                        Some(ForwardingBarrier::SealRoots | ForwardingBarrier::WaitRoots)
                            if !instance.actor.forwarding.is_drained() =>
                        {
                            return failed_v2(
                                req_id,
                                v2_err::DRAIN_TIMEOUT,
                                "source forwarding is not drained",
                            );
                        }
                        Some(_) => (),
                        None => instance.actor.close_admission(),
                    }
                }
                entry
                    .instances
                    .iter()
                    .cloned()
                    .map(|instance| (name.clone(), instance))
                    .collect()
            };
            if let Some(phase) = phase {
                if matches!(
                    phase,
                    ForwardingBarrier::SealRoots | ForwardingBarrier::WaitRoots
                ) {
                    for (_, instance) in &selected {
                        let operation = owner.root_retirement_barrier(instance, phase);
                        match tokio::time::timeout_at(deadline, operation).await {
                            Ok(Ok(())) => (),
                            Ok(Err(detail)) => {
                                return failed_v2(req_id, v2_err::COMPONENT_CHANGED, detail)
                            }
                            Err(_) => {
                                return failed_v2(
                                    req_id,
                                    v2_err::DRAIN_TIMEOUT,
                                    format!(
                                        "root retirement deadline expired for {}",
                                        instance.path
                                    ),
                                )
                            }
                        }
                    }
                }
                if phase == ForwardingBarrier::Wait {
                    for (_, instance) in &selected {
                        match tokio::time::timeout_at(deadline, instance.actor.forwarding.wait())
                            .await
                        {
                            Ok(true) => (),
                            Ok(false) => {
                                return failed_v2(
                                    req_id,
                                    v2_err::DRAIN_TIMEOUT,
                                    "target completion of a forwarded call is unknown",
                                )
                            }
                            Err(_) => {
                                return failed_v2(
                                    req_id,
                                    v2_err::DRAIN_TIMEOUT,
                                    "forwarding retirement deadline expired",
                                )
                            }
                        }
                    }
                }
                return R::ComponentGeneration {
                    req_id,
                    generation,
                    remaining: selected.len() as u32,
                };
            }
            owner
                .drain_instances(req_id, selected, deadline, DrainMode::Deployment)
                .await
        })
        .await
    }

    async fn root_retirement_barrier(
        &self,
        instance: &Instance,
        phase: parrot_remote::admin_v2::ForwardingBarrier,
    ) -> Result<(), String> {
        use parrot_remote::admin_v2::ForwardingBarrier;
        if instance.actor.retired_after_barrier() {
            return Ok(());
        }
        if phase == ForwardingBarrier::SealRoots {
            if let Some(drain) = instance.actor.custom_drain()? {
                drain.seal();
            } else {
                let watch = instance.actor.root_watch.ok_or_else(|| {
                    format!("cannot confirm the root mailbox for {}", instance.path)
                })?;
                self.ts
                    .seal_dynamic_tree(&instance.path, watch)
                    .await
                    .map_err(|error| error.to_string())?;
            }
            instance.actor.close_admission();
            return Ok(());
        }
        if !instance.actor.targets_closed() {
            return Err(format!("root admission is open for {}", instance.path));
        }
        wait_for_business(&self.ts, instance, DrainMode::Deployment).await?;
        instance.actor.record_drain_barrier();
        Ok(())
    }
}

#[async_trait::async_trait]
impl ComponentExecutor for NodeComponentExecutor {
    async fn resolve_wire_target(
        &self,
        req_id: u64,
        expected: &ComponentDeploy,
        path: &str,
        source_node: &str,
    ) -> R {
        let Some(remote) = self.remote.upgrade() else {
            return failed_v2(
                req_id,
                v2_err::COMPONENT_CHANGED,
                "target node transport unavailable",
            );
        };
        if source_node != remote.config.node_id && remote.component_peer(source_node).is_err() {
            return failed_v2(
                req_id,
                v2_err::COMPONENT_CHANGED,
                "target requires a direct mTLS source connection",
            );
        }
        if remote
            .config
            .actor_acl
            .as_ref()
            .is_some_and(|acl| !acl.permits(path, source_node))
        {
            return failed_v2(
                req_id,
                parrot_remote::ErrCode::Forbidden as u16,
                "target actor ACL denies the source node",
            );
        }
        self.resolve_instance(req_id, expected, path).await
    }
    async fn reconcile_wiring(
        &self,
        req_id: u64,
        wiring: &parrot_remote::component_instance::ComponentWiring,
    ) -> R {
        self.replace_manifest_wires(req_id, wiring)
    }
    async fn reconcile_node_wiring(
        &self,
        req_id: u64,
        sources: &[parrot_remote::component_instance::ComponentWiring],
        validate_only: bool,
    ) -> R {
        self.replace_node_wires(req_id, sources, validate_only)
    }
    async fn activate_node_wiring(
        &self,
        req_id: u64,
        sources: &[parrot_remote::component_instance::ComponentWiring],
        decision: [u8; 16],
        phase: parrot_remote::admin_v2::WiringPhase,
    ) -> R {
        self.activate_wires(req_id, sources, decision, phase, None)
    }
    async fn request_wiring_permit(
        &self,
        req_id: u64,
        fence: parrot_remote::admin_v2::WiringFence,
    ) -> R {
        let mut permits = self.owner.wiring_permits.lock().unwrap();
        let now = std::time::Instant::now();
        permits.retain(|_, (_, until)| *until > now);
        if fence.epoch == 0 || permits.len() >= MAX_PENDING_OPERATIONS {
            return failed_v2(
                req_id,
                v2_err::COMPONENT_CHANGED,
                "invalid epoch or wiring permit capacity reached",
            );
        }
        let ticket = *uuid::Uuid::new_v4().as_bytes();
        permits.insert(
            ticket,
            (fence, now + parrot_remote::admin_v2::WIRING_PERMIT_LIFETIME),
        );
        R::WiringPermitIssued {
            req_id,
            permit: parrot_remote::admin_v2::WiringPermit { fence, ticket },
        }
    }
    async fn activate_permitted_node_wiring(
        &self,
        req_id: u64,
        sources: &[parrot_remote::component_instance::ComponentWiring],
        decision: [u8; 16],
        phase: parrot_remote::admin_v2::WiringPhase,
        permit: parrot_remote::admin_v2::WiringPermit,
    ) -> R {
        self.activate_wires(req_id, sources, decision, phase, Some(permit))
    }
    async fn bind_wire(
        &self,
        req_id: u64,
        wire: &parrot_remote::component_instance::ComponentWire,
    ) -> R {
        self.install_wire(req_id, wire)
    }
    async fn resolve_instance(&self, req_id: u64, expected: &ComponentDeploy, path: &str) -> R {
        if let Err((code, detail)) = validate(expected) {
            return failed_v2(req_id, code, detail);
        }
        self.query(req_id, "node/resolve-instance", |cleanup| async move {
            let (generation, instance, target_id) = {
                let records = self.owner.records.lock().unwrap();
                let Some(entry) = records.get(&expected.name) else {
                    return not_found(req_id, &expected.name);
                };
                if !entry.committed || entry.command != *expected {
                    return failed_v2(
                        req_id,
                        v2_err::COMPONENT_CHANGED,
                        "component specification differs or deployment has not committed",
                    );
                }
                if path.starts_with("/wiring/") {
                    return if entry.wires.get(path).is_some_and(|wire| wire.managed) {
                        R::InstanceResolved {
                            req_id,
                            generation: *entry.generation.as_bytes(),
                        }
                    } else {
                        not_found(req_id, path)
                    };
                }
                let Some(instance) = entry.root_for(path) else {
                    return not_found(req_id, path);
                };
                let Some((id, _)) = entry.target(&self.ts, path) else {
                    return not_found(req_id, path);
                };
                (entry.generation, instance.clone(), id)
            };
            if !instance_alive(&instance, Some(&cleanup)).await {
                return not_found(req_id, path);
            }
            let records = self.owner.records.lock().unwrap();
            if records.get(&expected.name).is_some_and(|e| {
                e.generation == generation
                    && e.target(&self.ts, path)
                        .is_some_and(|(id, _)| id == target_id)
            }) {
                R::InstanceResolved {
                    req_id,
                    generation: *target_id.as_bytes(),
                }
            } else {
                failed_v2(
                    req_id,
                    v2_err::COMPONENT_CHANGED,
                    "instance changed during resolution",
                )
            }
        })
        .await
    }
    async fn inspect(&self, req_id: u64, expected: &ComponentDeploy) -> R {
        if let Err((code, detail)) = validate(expected) {
            return failed_v2(req_id, code, detail);
        }
        let records = self.owner.records.lock().unwrap();
        match records.get(&expected.name) {
            None => not_found(req_id, &expected.name),
            Some(entry) if entry.committed && entry.command == *expected => {
                R::ComponentGeneration {
                    req_id,
                    generation: *entry.generation.as_bytes(),
                    remaining: entry.instances.len() as u32,
                }
            }
            Some(_) => failed_v2(
                req_id,
                v2_err::COMPONENT_CHANGED,
                "component specification differs or deployment has not committed",
            ),
        }
    }

    async fn retire(&self, req_id: u64, name: &str, generation: [u8; 16], timeout_ms: u64) -> R {
        self.retirement_phase(req_id, name, generation, timeout_ms, None)
            .await
    }
    async fn prepare_component_retirement(
        &self,
        req_id: u64,
        name: &str,
        generation: [u8; 16],
        phase: parrot_remote::admin_v2::ForwardingBarrier,
        timeout_ms: u64,
    ) -> R {
        self.retirement_phase(req_id, name, generation, timeout_ms, Some(phase))
            .await
    }
    async fn deploy(&self, req_id: u64, command: &ComponentDeploy) -> R {
        self.start_deployment(req_id, command, DeployMode::Deploy)
            .await
    }
    async fn stage(&self, req_id: u64, command: &ComponentDeploy) -> R {
        self.start_deployment(req_id, command, DeployMode::Stage)
            .await
    }
    async fn stage_attempt(
        &self,
        req_id: u64,
        command: &ComponentDeploy,
        id: [u8; 16],
        inspect_only: bool,
    ) -> R {
        self.start_deployment(req_id, command, DeployMode::Attempt { id, inspect_only })
            .await
    }
    async fn stop(&self, req_id: u64, prefix: &str) -> R {
        let owner = self.clone();
        let prefix = prefix.to_owned();
        self.owned(req_id, "node/stop", async move {
            owner.stop_owned(req_id, prefix).await
        })
        .await
    }
    async fn drain(&self, req_id: u64, prefix: &str, timeout_ms: u64) -> R {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms.min(60_000));
        let owner = self.clone();
        let prefix = prefix.to_owned();
        self.owned(req_id, "node/drain", async move {
            owner.drain_owned(req_id, prefix, deadline).await
        })
        .await
    }
    async fn status(&self, req_id: u64, prefix: &str) -> R {
        if let Some((kind, name)) = prefix
            .strip_prefix("/_wiring/")
            .and_then(|p| p.split_once('/'))
        {
            let records = self.owner.records.lock().unwrap();
            return match records.get(name).filter(|entry| match kind {
                "held" => entry.wiring_barrier.held,
                "managed" => entry.wires.values().any(|b| b.managed),
                _ => false,
            }) {
                Some(entry) => R::Status {
                    req_id,
                    states: vec![ComponentStateReport {
                        path: prefix.into(),
                        state: kind.into(),
                        version: entry.command.version.clone(),
                    }],
                },
                None => not_found(req_id, prefix),
            };
        }
        self.query(req_id, "node/status", |cleanup| async move {
            let states = self.states(prefix, &cleanup).await;
            if states.is_empty() {
                not_found(req_id, prefix)
            } else {
                R::Status { req_id, states }
            }
        })
        .await
    }
    async fn metrics(&self, req_id: u64) -> R {
        self.query(req_id, "node/metrics", |cleanup| async move {
            R::Metrics {
                req_id,
                snapshot: self.metrics_snapshot(&cleanup).await,
            }
        })
        .await
    }
    async fn measured_metrics(&self) -> parrot_remote::metrics::MeasuredMetrics {
        use parrot_remote::metrics::{field, MeasuredMetrics};
        let reply = self
            .query(0, "node/measured_metrics", |cleanup| async move {
                R::MeasuredMetrics {
                    req_id: 0,
                    metrics: MeasuredMetrics {
                        snapshot: self.metrics_snapshot(&cleanup).await,
                        available: field::TS_MS
                            | field::RUNTIME
                            | field::COMPONENTS
                            | field::COMPONENT_STATES
                            | field::PROCESSES,
                        epoch: String::new(),
                        process_kind: "parrot_actor_entries".into(),
                    },
                }
            })
            .await;
        match reply {
            R::MeasuredMetrics { metrics, .. } => metrics,
            // The trait has no failure reply. Leave all fields unavailable.
            _ => MeasuredMetrics::default(),
        }
    }
}

/// Convenience deploy for the process NODE. The process-owned executor retains
/// metadata and original instance references across subsequent helper calls.
pub async fn exec_deploy_v2(
    ts: &Arc<ThreadActorSystem>,
    command: ComponentDeploy,
) -> Result<Vec<String>, Failure> {
    if !is_node_engine(ts) {
        return Err((v2_err::SPAWN_FAILED, "engine mismatch: convenience deploy requires NODE; use a retained NodeComponentExecutor for an independent engine".into()));
    }
    match NodeComponentExecutor::new(ts.clone())
        .deploy(0, &command)
        .await
    {
        R::Deployed { instances, .. } => Ok(instances),
        R::Failed { code, detail, .. } => Err((code, detail)),
        _ => unreachable!(),
    }
}
/// Execute commands on the process NODE's persistent management owner.
pub async fn exec_command_v2(ts: &Arc<ThreadActorSystem>, command: AdminCommandV2) -> R {
    if !is_node_engine(ts) {
        return failed_v2(command.req_id(), v2_err::SPAWN_FAILED, "engine mismatch: convenience command requires NODE; retain a NodeComponentExecutor for an independent engine");
    }
    let executor = NodeComponentExecutor::new(ts.clone());
    match command {
        AdminCommandV2::PrepareComponentRetirement {
            req_id,
            name,
            generation,
            phase,
            timeout_ms,
        } => {
            executor
                .prepare_component_retirement(req_id, &name, generation, phase, timeout_ms)
                .await
        }
        AdminCommandV2::RequestWiringPermit { req_id, fence } => {
            executor.request_wiring_permit(req_id, fence).await
        }
        AdminCommandV2::ActivatePermittedNodeWiring {
            req_id,
            sources,
            decision,
            phase,
            permit,
        } => {
            executor
                .activate_permitted_node_wiring(req_id, &sources, decision, phase, permit)
                .await
        }
        AdminCommandV2::BindComponentWire { req_id, wire } => {
            executor.bind_wire(req_id, &wire).await
        }
        AdminCommandV2::ActivateNodeWiring {
            req_id,
            sources,
            decision,
            phase,
        } => {
            executor
                .activate_node_wiring(req_id, &sources, decision, phase)
                .await
        }
        AdminCommandV2::ActivateElectedNodeWiring {
            req_id,
            sources,
            decision,
            phase,
            fence,
        } => {
            executor
                .activate_elected_node_wiring(req_id, &sources, decision, phase, fence)
                .await
        }
        AdminCommandV2::ReconcileComponentWiring { req_id, wiring } => {
            executor.reconcile_wiring(req_id, &wiring).await
        }
        AdminCommandV2::ReconcileNodeWiring {
            req_id,
            sources,
            validate_only,
        } => {
            executor
                .reconcile_node_wiring(req_id, &sources, validate_only)
                .await
        }
        AdminCommandV2::ResolveWireTarget {
            req_id,
            expected,
            path,
            source_node,
        } => {
            executor
                .resolve_wire_target(req_id, &expected, &path, &source_node)
                .await
        }
        AdminCommandV2::ResolveComponentInstance {
            req_id,
            expected,
            path,
        } => executor.resolve_instance(req_id, &expected, &path).await,
        AdminCommandV2::InspectComponent { req_id, expected } => {
            executor.inspect(req_id, &expected).await
        }
        AdminCommandV2::RetireComponent {
            req_id,
            name,
            generation,
            timeout_ms,
        } => executor.retire(req_id, &name, generation, timeout_ms).await,
        AdminCommandV2::DeployComponent { req_id, component } => {
            executor.deploy(req_id, &component).await
        }
        AdminCommandV2::StageComponent { req_id, component } => {
            executor.stage(req_id, &component).await
        }
        AdminCommandV2::StageAttempt {
            req_id,
            component,
            attempt,
            inspect_only,
        } => {
            executor
                .stage_attempt(req_id, &component, attempt, inspect_only)
                .await
        }
        AdminCommandV2::DrainComponent {
            req_id,
            path_prefix,
            timeout_ms,
        } => executor.drain(req_id, &path_prefix, timeout_ms).await,
        AdminCommandV2::StopComponent {
            req_id,
            path_prefix,
        } => executor.stop(req_id, &path_prefix).await,
        AdminCommandV2::ComponentStatus {
            req_id,
            path_prefix,
        } => executor.status(req_id, &path_prefix).await,
        AdminCommandV2::MetricsReport { req_id } => executor.metrics(req_id).await,
        AdminCommandV2::MetricsReportV2 { req_id } => R::MeasuredMetrics {
            req_id,
            metrics: executor.measured_metrics().await,
        },
        AdminCommandV2::DeployConnectionComponent { req_id, .. } => failed_v2(
            req_id,
            v2_err::DIALECT_MISMATCH,
            "connection-owned deployments require a supporting gateway",
        ),
        AdminCommandV2::MirrorControl { req_id, .. } => failed_v2(
            req_id,
            v2_err::DIALECT_MISMATCH,
            "mirror control requires the owning RemoteActorSystem",
        ),
    }
}

#[cfg(test)]
mod operation_tests;
#[cfg(test)]
mod query_tests;
#[cfg(test)]
mod selection_tests;
