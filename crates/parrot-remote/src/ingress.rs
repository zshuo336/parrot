//! 职责：入站帧分发——ASK/TELL/STOP → 本地 actor；REPLY → 回调表（05 §6.1）。
//!
//! I2（06）：入站 ASK 在系统级容量/编码长度预算内并发处理（慢 actor 不再
//! 阻塞同连接的后续帧；REPLY 乱序经 cid 配对天然支持）。TELL 保持串行
//! deliver（05 §6.3 背压贯通语义——对端过载时读循环挂起是有意行为）。
//! 本地解析经 LocalLookup trait 倒置（parrot-remote 不依赖 parrot crate，
//! E5.2 分层铁律）。

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::codec_registry::CodecRegistry;
use crate::component_instance::receipts;
use crate::durable::timing::{Phase, TARGET};
use crate::error::{decode_err_payload, ErrCode};
use crate::frame::{frame_type, Frame};
use crate::node::NodeState;
use crate::registry::{CallbackRegistry, ReplyPayload};
use crate::topology::hop_forward;
use crate::transport::FrameSender;
use parrot_api::address::ActorRef as _;
use tracing::Instrument;

#[cfg(test)]
mod admin_trace_tests;
#[cfg(test)]
mod notification_contracts;
mod ordered;
mod reorder_budget;
mod request_budget;
pub(crate) mod unwind;
use reorder_budget::Pending as ReorderPending;
use unwind::Cleanup;

/// TELL 重排：迟到帧（缺口超时放行后到达）丢弃计数。
pub static LATE_TELL_DROPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// TELL 重排：缺口超时放行计数（丢帧不卡死语义的触发次数）。
pub static REORDER_GAP_FLUSHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// TELL 重排：实际缓冲过的帧数（乱序真正发生才 >0——切换点观测指标）。
pub static REORDER_BUFFERED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// TELL 重排：关闭时尚在接收队列或重排缓冲区、未投递的帧数。
pub static REORDER_DROPPED_ON_SHUTDOWN: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
/// TELL 重排：重排任务空闲自清次数（idle GC——防任务累积）。
pub static REORDER_TASK_RECYCLED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
/// Frames rejected by the node-wide reorder worker/frame/encoded-byte budget.
pub static REORDER_REJECTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 本地 actor 解析出口（trait 倒置：parrot facade 在应用层注入实现）。
#[async_trait::async_trait]
pub trait LocalLookup: Send + Sync + 'static {
    /// Prove that the resolved recipient belongs to the originally deployed source.
    fn owns_mirror_source(
        &self,
        root: &str,
        owner: &dyn parrot_api::address::ActorRef,
        path: &str,
        recipient: &dyn parrot_api::address::ActorRef,
    ) -> bool {
        owner
            .mailbox_id()
            .zip(recipient.mailbox_id())
            .is_some_and(|(a, b)| {
                if root == path {
                    a == b
                } else {
                    self.owns_mirror_descendant(root, a, path, b)
                }
            })
    }
    fn owns_mirror_descendant(
        &self,
        _root: &str,
        _root_id: uuid::Uuid,
        _path: &str,
        _recipient: uuid::Uuid,
    ) -> bool {
        false
    }
    /// Capture the exact resolved actor's mailbox before path mirror delivery.
    /// Its mailbox ID must identify the same owned lifetime across lookups.
    /// Poll after the deliveries covered by this receipt have been admitted.
    fn mirror_path_mailbox_receipt(
        &self,
        _path: &str,
        _target: &dyn parrot_api::address::ActorRef,
    ) -> Option<futures::future::BoxFuture<'static, Result<(), String>>> {
        None
    }
    /// Capture a receipt for this exact instance. The returned future is first
    /// polled after target admissions are fenced, and must await prior handlers.
    fn mirror_mailbox_receipt(
        &self,
        _address: &crate::component_instance::ComponentAddress,
    ) -> Option<futures::future::BoxFuture<'static, Result<(), String>>> {
        None
    }
    /// Optional application projection for this exact deployment generation.
    fn mirror_state_view(
        &self,
        _address: &crate::component_instance::ComponentAddress,
    ) -> Option<parrot_api::published_state::StateView> {
        None
    }
    async fn lookup_wire_target(
        &self,
        component: &str,
        binding: [u8; 16],
        path: &str,
    ) -> Option<crate::component_instance::WireTarget> {
        self.lookup_wire(component, binding, path)
            .await
            .map(crate::component_instance::WireTarget::Remote)
    }
    async fn lookup_wire(
        &self,
        _component: &str,
        _binding: [u8; 16],
        _path: &str,
    ) -> Option<crate::component_instance::ComponentInstance> {
        None
    }
    /// Resolve an exact owned instance. Implementations without deployment
    /// identity tracking cannot deliver generation-bound component messages.
    async fn lookup_component(
        &self,
        _component: &str,
        _generation: [u8; 16],
        _path: &str,
    ) -> Option<parrot_api::types::BoxedActorRef> {
        None
    }
    /// 路径 → 本地 ActorRef（miss 返回 None → REPLY_ERR ActorNotFound）。
    async fn lookup(&self, path: &str) -> Option<Box<dyn parrot_api::address::ActorRef>>;

    /// Explicit durable endpoint. Ordinary actors are never treated as atomic
    /// durable receivers just because they can return a successful handler result.
    fn durable_receiver(&self, _path: &str) -> Option<Arc<dyn crate::durable::DurableReceiver>> {
        None
    }

    /// Explicit fixed-membership Directory endpoint. Ingress authenticates
    /// the direct peer before admitting any Raft bytes to its owner thread.
    fn directory_receiver(&self) -> Option<crate::roles::directory::network::DirectoryHandle> {
        None
    }

    /// Resolve a node/prefix through the locally assembled Directory. The
    /// default implementation is intentionally linearizable and bounded; an
    /// application may override it for a border proxy or another authority.
    async fn resolve_directory(
        &self,
        key: &str,
        min_version: u64,
    ) -> Result<Option<crate::roles::directory::DirEntry>, String> {
        let Some(handle) = self.directory_receiver() else {
            return Err("directory unavailable".to_owned());
        };
        let query = crate::roles::directory::DirQuery::Resolve {
            prefix_or_node: key.to_owned(),
        };
        let read = handle
            .query_linearizable(&query, std::time::Duration::from_secs(2))
            .await
            .map_err(|e| e.to_string())?;
        match read.entry {
            Some(entry) if entry.version < min_version => Err(format!(
                "directory version {} is older than required {}",
                entry.version, min_version
            )),
            other => Ok(other),
        }
    }

    /// Optional alias to a node-qualified remote actor path. Ordinary requests
    /// preserve opaque payloads; durable destinations cannot be rewritten.
    fn forwarding_target(&self, _path: &str) -> Option<String> {
        None
    }
}

/// 死信计数（TELL miss 目标——无回程信道，只记 metric + debug 日志）。
pub static DEAD_TELL_DROPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// hub 转发计数（observability：跨节点帧转发量）。
pub static RELAYED_ASK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static RELAYED_TELL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 转发指标门面（集成测试/运维观测——不暴露 Atomic 原语）。
pub struct RelayMetrics;

impl RelayMetrics {
    pub fn relayed_ask() -> u64 {
        RELAYED_ASK.load(std::sync::atomic::Ordering::Relaxed)
    }
    pub fn relayed_tell() -> u64 {
        RELAYED_TELL.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Forward correlation ID → original ID, return sender, destination and creation time.
///
/// hub 路由（07 §6）核心结构：入站 ASK 目标节点非本节点时，分配新 cid
/// 转发到目标节点；REPLY/REPLY_ERR 回来按新 cid 查表还原 orig_cid，经
/// 保存的回源 sender 送回发起方。节点和每来源容量可配置，65s TTL；系统每秒清理，
/// 来源/目标断连时按实际连接清理；同节点其他连接不受牵连。
pub struct RelayTable {
    slots: std::sync::Mutex<RelaySlots>,
    closed: std::sync::atomic::AtomicBool,
    ttl: std::time::Duration,
    capacity: usize,
    per_source: usize,
}

#[derive(Default)]
struct RelaySlots {
    pending: HashMap<u64, RelaySlot>,
    sources: HashMap<Arc<str>, usize>,
}

impl RelaySlots {
    fn remove(&mut self, cid: &u64) -> Option<RelaySlot> {
        let slot = self.pending.remove(cid)?;
        let count = self.sources.get_mut(&slot.source).expect("live relay slot");
        *count -= 1;
        if *count == 0 {
            self.sources.remove(&slot.source);
        }
        Some(slot)
    }
}

struct RelaySlot {
    source: Arc<str>,
    orig_cid: u64,
    back: FrameSender,
    target: FrameSender,
    created: std::time::Instant,
}

enum RelayReply {
    Missing,
    WrongSource,
    Matched {
        original_cid: u64,
        back: FrameSender,
        expired: bool,
    },
}

impl RelayTable {
    pub fn new() -> Self {
        Self {
            slots: Default::default(),
            closed: Default::default(),
            ttl: std::time::Duration::from_secs(65),
            capacity: parrot_config::Defaults::relay_capacity(),
            per_source: parrot_config::Defaults::relay_per_source(),
        }
    }

    /// Register before making the forwarded request visible to its destination.
    pub fn insert(
        &self,
        forward_cid: u64,
        orig_cid: u64,
        back: FrameSender,
        target: &FrameSender,
    ) -> bool {
        self.insert_for(
            forward_cid,
            orig_cid,
            &back,
            target,
            budget_source(None, &back),
        )
    }

    fn insert_for(
        &self,
        forward_cid: u64,
        orig_cid: u64,
        back: &FrameSender,
        target: &FrameSender,
        source: &str,
    ) -> bool {
        let mut slots = self.slots.lock().unwrap();
        if self.closed.load(Ordering::Acquire)
            || slots.pending.len() >= self.capacity
            || slots.pending.contains_key(&forward_cid)
            || back.is_closed()
            || target.is_closed()
        {
            return false;
        }
        let source = match slots.sources.get_key_value(source) {
            Some((key, count)) if *count < self.per_source => key.clone(),
            Some(_) => return false,
            None => Arc::from(source),
        };
        *slots.sources.entry(source.clone()).or_default() += 1;
        slots.pending.insert(
            forward_cid,
            RelaySlot {
                source,
                orig_cid,
                back: back.clone(),
                target: target.clone(),
                created: std::time::Instant::now(),
            },
        );
        true
    }

    /// Take a live mapping for a trusted local caller. An expired mapping
    /// still owes its caller the timeout that the expiry worker would send.
    pub fn take(&self, forward_cid: u64) -> Option<(u64, FrameSender)> {
        let slot = self.slots.lock().unwrap().remove(&forward_cid)?;
        if slot.created.elapsed() < self.ttl {
            return Some((slot.orig_cid, slot.back));
        }
        slot.back.send_reply(Frame::reply_err(
            slot.orig_cid,
            "",
            ErrCode::Timeout,
            "relay expired",
        ));
        None
    }

    /// Validate before consuming. Even an expired slot has a terminal reply;
    /// taking it must not prevent the expiry worker from notifying its source.
    fn take_from(&self, cid: u64, source: &FrameSender) -> RelayReply {
        let mut slots = self.slots.lock().unwrap();
        let Some(slot) = slots.pending.get(&cid) else {
            return RelayReply::Missing;
        };
        if !slot.target.same_connection(source) {
            crate::registry::WRONG_REPLY_SOURCE.fetch_add(1, Ordering::Relaxed);
            return RelayReply::WrongSource;
        }
        let slot = slots.remove(&cid).expect("slot checked under lock");
        RelayReply::Matched {
            original_cid: slot.orig_cid,
            back: slot.back,
            expired: slot.created.elapsed() >= self.ttl,
        }
    }

    /// Reclaim source-owned slots and fail only requests using this destination.
    /// Return replies after releasing the table lock.
    pub fn fail_connection(&self, connection: &FrameSender) -> Vec<(u64, FrameSender)> {
        let mut slots = self.slots.lock().unwrap();
        let ids: Vec<_> = slots
            .pending
            .iter()
            .filter(|(_, slot)| {
                slot.back.same_connection(connection) || slot.target.same_connection(connection)
            })
            .map(|(cid, _)| *cid)
            .collect();
        ids.into_iter()
            .filter_map(|cid| {
                let slot = slots.remove(&cid).expect("slot checked under lock");
                (!slot.back.same_connection(connection)).then_some((slot.orig_cid, slot.back))
            })
            .collect()
    }

    /// Explicit node-wide failure for administrative callers.
    pub fn fail_target(&self, target: &str) -> Vec<(u64, u64, FrameSender)> {
        let mut slots = self.slots.lock().unwrap();
        let ids: Vec<_> = slots
            .pending
            .iter()
            .filter(|(_, slot)| slot.target.node_id() == target)
            .map(|(cid, _)| *cid)
            .collect();
        ids.into_iter()
            .filter_map(|cid| {
                slots
                    .remove(&cid)
                    .map(|slot| (cid, slot.orig_cid, slot.back))
            })
            .collect()
    }

    /// Actively reclaim expired mappings even if no reply ever arrives.
    pub fn expire(&self) -> Vec<(u64, FrameSender)> {
        let mut slots = self.slots.lock().unwrap();
        let ids: Vec<_> = slots
            .pending
            .iter()
            .filter(|(_, slot)| slot.created.elapsed() >= self.ttl)
            .map(|(cid, _)| *cid)
            .collect();
        ids.into_iter()
            .filter_map(|cid| slots.remove(&cid).map(|slot| (slot.orig_cid, slot.back)))
            .collect()
    }

    pub fn len(&self) -> usize {
        self.slots.lock().unwrap().pending.len()
    }

    fn close_admission(&self) {
        self.closed.store(true, Ordering::Release);
    }

    fn drain_closed(&self) {
        debug_assert!(self.closed.load(Ordering::Acquire));
        let slots = std::mem::take(&mut *self.slots.lock().unwrap());
        let cleanup = Cleanup::default();
        for slot in slots.pending.into_values() {
            // The destination may already be executing the request.
            let _ = cleanup.call(|| {
                slot.back.send_reply(Frame::reply_err(
                    slot.orig_cid,
                    "",
                    ErrCode::ConnectionLost,
                    "relay closed",
                ));
            });
            cleanup.dispose(slot);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for RelayTable {
    fn default() -> Self {
        Self::new()
    }
}

fn budget_source<'a>(origin: Option<&'a str>, back: &'a FrameSender) -> &'a str {
    match back.authentication() {
        crate::PeerAuthentication::MutualTls => origin.unwrap_or(back.node_id()),
        crate::PeerAuthentication::InProcess => back.node_id(),
        // Unverified HELLO names share one allowance.
        crate::PeerAuthentication::Unauthenticated => "",
    }
}

/// Route hints are control-plane cache entries, not an unbounded discovery
/// database. Keep both cardinality and retained string bytes bounded even
/// when an authenticated relay sends a steady stream of new identities.
const ROUTE_HINT_MAX_ENTRIES: usize = 4096;
const ROUTE_HINT_MAX_BYTES: usize = 1024 * 1024;

pub struct Ingress {
    component_receipts: receipts::History,
    control_policy: crate::security::ControlPolicy,
    actor_acl: Option<parrot_config::actor_acl::ActorAcl>,
    /// Optional application route policy. When installed, every relay path
    /// is checked before a frame is admitted to the next-hop sender. The
    /// transport still authenticates the physical peer independently.
    route_acl: std::sync::RwLock<Option<(crate::acl::RouteAcl, String)>>,
    durable_relays: std::sync::RwLock<std::collections::BTreeSet<String>>,
    // Admission and tracker registration share a fence with close: no task can
    // appear after close has observed an empty tracker.
    ask_open: std::sync::Mutex<bool>,
    ask_budget: Arc<request_budget::Budget>,
    ask_tasks: tokio_util::task::TaskTracker,
    ask_cancel: tokio_util::sync::CancellationToken,
    pub local: Arc<dyn LocalLookup>,
    mirrors: crate::mirror::WireMirrorRegistry,
    path_target: Option<Arc<crate::mirror_control::path_target::Journal>>,
    mirror_control: crate::mirror_control::MirrorControlStore,
    pub(crate) mirror_targets: crate::mirror_control::target::Targets,
    pub(crate) mirror_dispatch: Option<Arc<crate::mirror_control::target_journal::TargetJournal>>,
    pub callbacks: Arc<CallbackRegistry>,
    trace_recorder: crate::trace_attachment::TraceRecorderSlot,
    /// Remote cache keys include authenticated authority identity.
    resolve_cache: std::sync::Mutex<crate::cache::ResolveCache>,
    /// Bound concurrent Directory lookups independently from actor ASK work.
    resolve_slots: Arc<tokio::sync::Semaphore>,
    pub(crate) wire_directory:
        std::sync::OnceLock<crate::roles::directory::network::DirectoryHandle>,
    resolve_pending: Arc<std::sync::Mutex<HashMap<u64, ResolvePending>>>,
    /// P2：SYSTEM_EVENT 分流钩子（admin/gossip/receptionist——system.rs 注入；
    /// None 时吞帧防御式丢弃）。
    sys_event: std::sync::RwLock<Option<Arc<dyn SysEventHook>>>,
    /// hub 转发出口（07 §6）：None = 本节点非路由节点（miss 一律 ActorNotFound）；
    /// Some = 目标 parrot://{node}/... 非本节点时查表转发（网关两两互通）。
    relay: std::sync::RwLock<Option<Arc<dyn RelayRouter>>>,
    /// 转发 cid 映射表（REPLY 回源还原）。
    pub relay_table: Arc<RelayTable>,
    /// 方案 A 学习缓存（node → 直连地址）。hub 注入 ROUTE_HINT 时写入；
    /// RemoteActorSystem::remote_ref 构建 ref 时读取（有直连表优先直连）。
    pub learned: std::sync::Mutex<std::collections::HashMap<String, String>>,
    /// TELL 端到端重排（per 源节点任务——直连连接 from_node=唯一 seq 源）。
    /// hub 中转帧多源复用同一连接，seq 流不可归因 → 不进重排（bypass）。
    reorder_tx: Arc<
        std::sync::Mutex<
            std::collections::HashMap<String, tokio::sync::mpsc::Sender<ReorderPending>>,
        >,
    >,
    reorder_budget: Arc<reorder_budget::Budget>,
    ordered: std::sync::Mutex<ordered::Sessions>,
    ordered_relays: std::sync::RwLock<std::collections::BTreeSet<String>>,
    reorder_tasks: tokio_util::task::TaskTracker,
    reorder_cancel: tokio_util::sync::CancellationToken,
    reorder_closed: std::sync::atomic::AtomicBool,
    /// 重排旋钮（配置切面 [remote.reorder]——默认=原写死值 250ms/1024）。
    reorder_gap_timeout: std::sync::Mutex<std::time::Duration>,
    reorder_buffer_cap: std::sync::Mutex<usize>,
}

struct ResolvePending {
    tx: tokio::sync::oneshot::Sender<ReplyPayload>,
    connection: FrameSender,
    key: String,
    cache_key: String,
    min_version: u64,
    fence: ResolveFence,
    identity: Arc<()>,
}

#[derive(PartialEq)]
enum ResolveFence {
    Open,
    Present,
    Absent,
    Invalidated,
}

impl ResolvePending {
    fn notify(self, reply: Option<ReplyPayload>) {
        let Self {
            tx,
            connection,
            key,
            cache_key,
            identity,
            ..
        } = self;
        let cleanup = Cleanup::default();
        let _ = cleanup.call(|| match reply {
            Some(reply) => {
                let _ = tx.send(reply);
            }
            None => drop(tx),
        });
        cleanup.dispose((connection, key, cache_key, identity));
    }
}

fn resolve_cache_key(source: &FrameSender, key: &str) -> String {
    if let Some(scope) = source.directory_scope() {
        return format!("group:{:?}:{scope}:{key}", source.authentication());
    }
    let authority = source.node_id();
    format!(
        "{:?}:{}:{authority}{key}",
        source.authentication(),
        authority.len()
    )
}

/// Owns one resolve registration and removes it if the caller future is
/// cancelled at any await point. Replies may remove the slot first; Drop is
/// intentionally idempotent.
struct ResolvePendingLease {
    table: Arc<std::sync::Mutex<HashMap<u64, ResolvePending>>>,
    cid: u64,
    identity: Arc<()>,
}
impl Drop for ResolvePendingLease {
    fn drop(&mut self) {
        let mut table = self.table.lock().unwrap();
        let removed = if table
            .get(&self.cid)
            .is_some_and(|slot| Arc::ptr_eq(&slot.identity, &self.identity))
        {
            table.remove(&self.cid)
        } else {
            None
        };
        drop(table);
        if let Some(slot) = removed {
            slot.notify(None);
        }
    }
}

// A stale worker must never remove a newer worker for the same source.
struct ReorderRegistration {
    map: std::sync::Weak<
        std::sync::Mutex<
            std::collections::HashMap<String, tokio::sync::mpsc::Sender<ReorderPending>>,
        >,
    >,
    source: String,
    sender: tokio::sync::mpsc::WeakSender<ReorderPending>,
    _stream: reorder_budget::Permit,
}
impl Drop for ReorderRegistration {
    fn drop(&mut self) {
        if let (Some(map), Some(sender)) = (self.map.upgrade(), self.sender.upgrade()) {
            let mut map = map.lock().unwrap();
            if map
                .get(&self.source)
                .is_some_and(|current| current.same_channel(&sender))
            {
                map.remove(&self.source);
            }
        }
    }
}

/// hub 转发出口（system.rs 注入——按 node 查出站 sender + 分配转发 cid）。
#[async_trait::async_trait]
pub trait RelayRouter: Send + Sync + 'static {
    /// 目标节点直连 sender（无直连 → None → RouteUnreachable 回源）。
    fn sender_of(&self, node: &str) -> Option<FrameSender>;
    /// Ordinary business traffic may use a more specific advertised prefix.
    fn sender_for_path(&self, node: &str, _path: &str) -> Option<FrameSender> {
        self.sender_of(node)
    }
    /// 新转发 cid（hub 侧唯一——与本地 ask 的 cid 空间共用计数器防撞）。
    fn next_cid(&self) -> u64;
    /// 本节点 id（判"目标是本节点还是他节点"）。
    fn self_node(&self) -> &str;
    /// 目标节点的直连拨号地址（方案 A：hub 中转时向源注入 ROUTE_HINT；
    /// 目标不可直拨 → None 不注入）。
    fn dial_addr_of(&self, node: &str) -> Option<String>;
    /// 学习通知（方案 A）：spoke 收到 ROUTE_HINT 后回调——触发后台拨号。
    fn on_hint(&self, node: &str, addr: &str);
}

impl Ingress {
    /// 构造（P1 兼容：无钩子、无转发）。
    pub fn new(local: Arc<dyn LocalLookup>, callbacks: Arc<CallbackRegistry>) -> Self {
        Self::with_ask_limits(
            local,
            callbacks,
            parrot_config::Defaults::inbound_ask_capacity(),
            parrot_config::Defaults::inbound_ask_bytes(),
        )
        .expect("valid default ASK limits")
    }

    /// Bound accepted ASK/completion-TELL futures and their encoded path, key and
    /// payload lengths. This is not a bound on decoded application memory.
    pub fn with_ask_limits(
        local: Arc<dyn LocalLookup>,
        callbacks: Arc<CallbackRegistry>,
        capacity: usize,
        bytes: usize,
    ) -> Result<Self, crate::error::RemoteError> {
        Self::with_ask_source_limits(local, callbacks, capacity, bytes, capacity, bytes)
    }

    /// Reserve node and authenticated-source budgets together for ASK and completion TELL.
    pub fn with_ask_source_limits(
        local: Arc<dyn LocalLookup>,
        callbacks: Arc<CallbackRegistry>,
        capacity: usize,
        bytes: usize,
        source_capacity: usize,
        source_bytes: usize,
    ) -> Result<Self, crate::error::RemoteError> {
        let max = tokio::sync::Semaphore::MAX_PERMITS.min(u32::MAX as usize);
        if [capacity, bytes, source_capacity, source_bytes]
            .into_iter()
            .any(|limit| !(1..=max).contains(&limit))
        {
            return Err(crate::error::RemoteError::Transport(
                "invalid inbound ASK limits".into(),
            ));
        }
        Ok(Self {
            control_policy: Default::default(),
            actor_acl: None,
            route_acl: std::sync::RwLock::new(None),
            durable_relays: Default::default(),
            ask_open: std::sync::Mutex::new(true),
            ask_budget: request_budget::Budget::new(capacity, bytes, source_capacity, source_bytes),
            component_receipts: Default::default(),
            ask_tasks: tokio_util::task::TaskTracker::new(),
            ask_cancel: tokio_util::sync::CancellationToken::new(),
            mirrors: crate::mirror::WireMirrorRegistry::new(&local),
            path_target: None,
            mirror_control: crate::mirror_control::MirrorControlStore::new(),
            mirror_targets: Default::default(),
            mirror_dispatch: None,
            local,
            callbacks,
            trace_recorder: crate::trace_attachment::TraceRecorderSlot::default(),
            resolve_cache: std::sync::Mutex::new(crate::cache::ResolveCache::new()),
            resolve_slots: Arc::new(tokio::sync::Semaphore::new(64)),
            wire_directory: Default::default(),
            resolve_pending: Arc::new(std::sync::Mutex::new(HashMap::new())),
            sys_event: std::sync::RwLock::new(None),
            relay: std::sync::RwLock::new(None),
            relay_table: Arc::new(RelayTable::new()),
            learned: std::sync::Mutex::new(Default::default()),
            reorder_tx: Arc::new(std::sync::Mutex::new(Default::default())),
            reorder_budget: reorder_budget::Budget::new(
                parrot_config::Defaults::reorder_stream_capacity(),
                parrot_config::Defaults::reorder_frame_capacity(),
                parrot_config::Defaults::reorder_byte_capacity(),
            )
            .expect("valid default reorder limits"),
            ordered: std::sync::Mutex::new(ordered::Sessions::new(
                parrot_config::Defaults::reorder_stream_capacity(),
            )),
            ordered_relays: Default::default(),
            reorder_tasks: tokio_util::task::TaskTracker::new(),
            reorder_cancel: tokio_util::sync::CancellationToken::new(),
            reorder_closed: false.into(),
            reorder_gap_timeout: std::sync::Mutex::new(std::time::Duration::from_millis(250)),
            reorder_buffer_cap: std::sync::Mutex::new(1024),
        })
    }

    pub(crate) fn with_relay_limits(mut self, capacity: usize, per_source: usize) -> Self {
        self.relay_table = Arc::new(RelayTable {
            capacity,
            per_source,
            ..RelayTable::new()
        });
        self
    }

    /// Set the record and charged-byte limits of this ingress's directory cache.
    pub fn with_resolve_cache_limits(mut self, capacity: usize, bytes: usize) -> Self {
        self.resolve_cache =
            std::sync::Mutex::new(crate::cache::ResolveCache::with_limits(capacity, bytes));
        self
    }

    pub(crate) fn with_resolve_cache_stale_window(mut self, window: std::time::Duration) -> Self {
        self.resolve_cache.get_mut().unwrap().stale_window = window;
        self
    }

    pub(crate) fn with_actor_acl(
        mut self,
        acl: Option<parrot_config::actor_acl::ActorAcl>,
    ) -> Self {
        self.actor_acl = acl;
        self
    }

    fn allows_actor(&self, path: &str, back: &FrameSender, source: Option<&str>) -> bool {
        let Some(acl) = &self.actor_acl else {
            return true;
        };
        self.is_remote_target(path)
            || (back.authentication() == crate::PeerAuthentication::MutualTls
                && source.is_some_and(|node| acl.permits(local_path(path), node)))
    }

    fn business_source<'a>(frame: &'a Frame, back: &'a FrameSender) -> Option<&'a str> {
        if back.authentication() != crate::PeerAuthentication::MutualTls {
            return None;
        }
        if frame.header.hop_count == 0 {
            return Some(back.node_id());
        }
        if !back.receive_actor_origin {
            return None;
        }
        frame.actor_origin().map(|(node, _)| node)
    }

    pub(crate) fn with_mirror_receipts(
        mut self,
        node: &str,
        directory: Option<&std::path::Path>,
    ) -> Result<Self, crate::RemoteError> {
        if let Some(directory) = directory {
            let target = Arc::new(
                crate::mirror_control::path_target::Journal::open(node, directory, true)
                    .map_err(crate::RemoteError::Transport)?,
            );
            self.mirrors.path_journal = Some(Arc::new(
                crate::mirror_control::path_journal::PathJournal::open(
                    node,
                    directory,
                    target.clone(),
                )
                .map_err(crate::RemoteError::Transport)?,
            ));
            self.path_target = Some(target);
            self.mirror_control
                .open_receipts(node, directory)
                .map_err(crate::RemoteError::Transport)?;
            self.mirror_targets.journal = Some(Arc::new(
                crate::mirror_control::target_journal::TargetJournal::open(node, directory, true)
                    .map_err(crate::RemoteError::Transport)?,
            ));
            self.mirror_dispatch = Some(Arc::new(
                crate::mirror_control::target_journal::TargetJournal::open_dispatch(
                    node, directory, true,
                )
                .map_err(crate::RemoteError::Transport)?,
            ));
        }
        Ok(self)
    }
    pub fn with_control_policy(mut self, policy: crate::security::ControlPolicy) -> Self {
        self.control_policy = policy;
        self
    }

    /// Install the route policy used by business ASK/TELL/STOP relays.
    ///
    /// The supplied realm is this ingress's configured application principal,
    /// not a realm inferred from each inbound connection. TLS/control policy
    /// must authenticate peers separately. Replacement is atomic with that
    /// principal; rejected input leaves the current policy unchanged.
    pub fn set_route_acl(
        &self,
        acl: crate::acl::RouteAcl,
        source_realm: impl Into<String>,
    ) -> Result<(), String> {
        acl.validate()?;
        let source_realm = source_realm.into();
        crate::acl::RouteAcl::validate_principal(&source_realm)?;
        *self
            .route_acl
            .write()
            .map_err(|_| "route ACL policy poisoned".to_owned())? = Some((acl, source_realm));
        Ok(())
    }

    /// Remove route-prefix authorization for subsequent relay decisions.
    /// Transport/control policy is unchanged. To replace an ACL without this
    /// unrestricted interval, call `set_route_acl` directly instead.
    pub fn clear_route_acl(&self) -> Result<(), String> {
        *self
            .route_acl
            .write()
            .map_err(|_| "route ACL policy poisoned".to_owned())? = None;
        Ok(())
    }

    fn route_allowed(&self, target: &str) -> bool {
        let Ok(policy) = self.route_acl.read() else {
            return false;
        };
        policy.as_ref().is_none_or(|(acl, source_realm)| {
            acl.check_route(source_realm, target) == crate::acl::AclDecision::Allow
        })
    }

    /// Authorize these authenticated nodes to vouch for durable origins on
    /// forwarded frames. Empty by default; HELLO roles never grant this authority.
    pub fn set_durable_relays(
        &self,
        nodes: std::collections::BTreeSet<String>,
    ) -> Result<(), String> {
        if nodes.len() > 4096 {
            return Err("durable relay budget exceeded".into());
        }
        let mut bytes = 0usize;
        for node in &nodes {
            parrot_config::endpoint::validate_node_id(node)?;
            bytes = bytes
                .checked_add(node.len())
                .ok_or("durable relay byte overflow")?;
            if node.len() > 1024 || bytes > 1024 * 1024 {
                return Err("durable relay identity byte budget exceeded".into());
            }
        }
        *self
            .durable_relays
            .write()
            .map_err(|_| "durable relay policy poisoned")? = nodes;
        Ok(())
    }

    /// Fence admission synchronously, then cancel all accepted ASK futures.
    pub fn close_asks(&self) {
        *self.ask_open.lock().unwrap() = false;
        self.relay_table.close_admission();
        let cleanup = Cleanup::default();
        let _ = cleanup.call(|| self.ask_tasks.close());
        let _ = cleanup.call(|| self.ask_cancel.cancel());
        self.relay_table.drain_closed();
    }

    /// Wait until every accepted ASK future has been dropped. Call close first.
    pub async fn wait_for_asks(&self) {
        crate::transport::notify_safely(self.ask_tasks.wait()).await;
    }

    /// Commit admission without invoking notification callbacks under owner locks.
    pub(crate) fn close_admission(&self) {
        let _map = self.reorder_tx.lock().unwrap();
        self.reorder_closed.store(true, Ordering::Release);
        drop(_map);
        *self.ask_open.lock().unwrap() = false;
        self.relay_table.close_admission();
        self.mirror_control.close_admission();
        self.mirror_targets.close_admission();
        self.mirrors.close_admission();
    }

    /// Close ASK and TELL admission and cancel all owned asynchronous work.
    pub fn close(&self) {
        self.close_admission();
        let retired = {
            let mut map = self.reorder_tx.lock().unwrap();
            std::mem::take(&mut *map)
        };
        let pending = std::mem::take(&mut *self.resolve_pending.lock().unwrap());
        let cleanup = Cleanup::default();
        let _ = cleanup.call(|| self.reorder_tasks.close());
        let _ = cleanup.call(|| self.ask_tasks.close());
        let _ = cleanup.call(|| self.ask_cancel.cancel());
        let _ = cleanup.call(|| self.reorder_cancel.cancel());
        let _ = cleanup.call(|| self.close_ordered());
        self.relay_table.drain_closed();
        for sender in retired.into_values() {
            cleanup.dispose(sender);
        }
        for slot in pending.into_values() {
            slot.notify(Some(ReplyPayload::Err(
                ErrCode::Stopped,
                "resolve ingress closed".into(),
            )));
        }
        let _ = cleanup.call(|| self.mirror_control.close());
        let _ = cleanup.call(|| self.mirrors.close());
    }

    /// Completion barrier for close; no retained reorder future remains afterwards.
    pub async fn wait_closed(&self) {
        crate::transport::notify_safely(async {
            self.ask_tasks.wait().await;
            self.reorder_tasks.wait().await;
            self.mirrors.wait_closed().await;
        })
        .await;
    }

    /// Configure node-wide live workers, retained frames and encoded bytes.
    /// An admitted frame keeps its charge through queueing, gaps and delivery.
    /// Windowed TELL waits for frame and byte capacity on its dispatch lane.
    /// Legacy and ordered admissions keep their immediate refusal semantics.
    /// This bounds encoded frames, not decoded application allocations.
    pub fn with_reorder_limits(
        mut self,
        streams: usize,
        frames: usize,
        bytes: usize,
    ) -> Result<Self, crate::error::RemoteError> {
        if !self.reorder_budget.is_empty()
            || !self.ordered.lock().unwrap().is_empty()
            || self.reorder_closed.load(Ordering::Acquire)
        {
            return Err(crate::error::RemoteError::Transport(
                "cannot replace active or closed reorder limits".into(),
            ));
        }
        self.reorder_budget =
            reorder_budget::Budget::new(streams, frames, bytes).ok_or_else(|| {
                crate::error::RemoteError::Transport("invalid node reorder limits".into())
            })?;
        self.ordered.lock().unwrap().set_capacity(streams);
        Ok(self)
    }

    /// 配置切面：重排旋钮注入（RemoteActorSystem 构造时下发）。
    pub fn set_reorder_knobs(&self, gap_timeout: std::time::Duration, buffer_cap: usize) {
        if let Ok(mut g) = self.reorder_gap_timeout.lock() {
            *g = gap_timeout;
        }
        if let Ok(mut c) = self.reorder_buffer_cap.lock() {
            *c = buffer_cap;
        }
    }

    /// 转发出口注入（system.rs——星型拓扑两两互通的关键一步）。
    pub fn relay_slot(&self) -> std::sync::RwLockWriteGuard<'_, Option<Arc<dyn RelayRouter>>> {
        self.relay.write().unwrap()
    }

    /// 钩子注入/替换（system.rs install_admin_hook 用）。
    pub fn sys_event_slot(&self) -> std::sync::RwLockWriteGuard<'_, Option<Arc<dyn SysEventHook>>> {
        self.sys_event.write().unwrap()
    }
}

/// SYSTEM_EVENT 入站钩子；处理与回执由实现负责。
#[async_trait::async_trait]
pub trait SysEventHook: Send + Sync + 'static {
    /// Legacy REPLY_ERR compatibility. Return true only after consuming a
    /// connection-bound administrative slot; default hooks handle no such slots.
    fn on_reply_error(
        &self,
        _id: u64,
        _code: ErrCode,
        _detail: &str,
        _source: &FrameSender,
    ) -> bool {
        false
    }
    async fn on_event(&self, event: crate::admin::SysEvent, back: &FrameSender, from: &str);
}

/// 帧路径 → 本地查找路径：剥 parrot://{node}/ 前缀（节点寻址已在连接层完成，
/// Native Actix tails are restored to the engine's exact `actix://...` key.
fn local_path(path: &str) -> &str {
    if let Some((_, local)) = crate::actor_path::split(path) {
        return local;
    }
    if let Some(rest) = path.strip_prefix("parrot://") {
        if let Some(idx) = rest.find('/') {
            return &rest[idx..];
        }
    }
    path
}

/// 路径 → 目标节点 id（parrot://{node}/...；其他形态返回 None——非路由路径）。
pub(crate) fn target_node(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("parrot://")?;
    let idx = rest.find('/')?;
    Some(&rest[..idx])
}

/// Reject commands on the originating connection using only the outer CID.
/// Malformed replies must not become commands or consume a pending request.
fn reject_admin_command(frame: &Frame, back: &FrameSender, detail: &str) {
    use crate::admin::{reply_frame, sys_event_tag, AdminReply};
    use crate::admin_v2::{reply_frame_v2, v2_err, AdminReplyV2};
    let req_id = frame.header.correlation_id;
    let reply = match frame.payload.first() {
        Some(&sys_event_tag::ADMIN_CMD) => reply_frame(
            req_id,
            "",
            &AdminReply::Failed {
                req_id,
                code: ErrCode::ProtocolViolation as u16,
                detail: detail.into(),
            },
        ),
        Some(&sys_event_tag::ADMIN_CMD_V2) => reply_frame_v2(
            req_id,
            "",
            &AdminReplyV2::Failed {
                req_id,
                code: v2_err::DIALECT_MISMATCH,
                detail: detail.into(),
            },
        ),
        _ => return,
    };
    back.send_reply(reply);
}

impl Ingress {
    /// 处理一帧入站（来自 ConnectionTask 的 inbound 队列）。
    /// `back` 是该连接的回程发送端（REPLY 用）。
    ///
    /// I2：ASK 并发分发——spawn 独立任务（慢 actor 不阻塞同连接的后续帧；
    /// REPLY 乱序经 cid 配对天然支持）。FrameSender 是 Clone，move 安全。
    /// This low-level entry point awaits TELL/STOP/control work. The system
    /// calls it through bounded per-connection lanes; direct callers own their
    /// own ordering, admission and cancellation. ASK remains independently owned.
    pub async fn dispatch(self: &Arc<Self>, frame: Frame, back: &FrameSender, from_node: &str) {
        crate::transport::notify_safely(self.dispatch_inner(frame, back, from_node)).await;
    }

    async fn dispatch_inner(self: &Arc<Self>, frame: Frame, back: &FrameSender, from_node: &str) {
        if frame.is_ordered_batch() {
            if back.check_negotiated_features(&frame).is_err() {
                back.close();
                return;
            }
        } else if matches!(
            frame.type_key.as_str(),
            crate::ordered::CONTROL_KEY | crate::ordered::DATA_KEY
        ) && !back.supports_ordered_tell()
            || frame.type_key == crate::ordered::ADMIT_KEY && !back.supports_ordered_admission()
            || crate::ordered::requires_actor_sessions(&frame) && !back.supports_actor_sessions()
            || crate::ordered::requires_sender_sessions(&frame) && !back.supports_sender_sessions()
        {
            back.close();
            return;
        }
        if frame.validate_payload_flags().is_err()
            || (frame.header.flags & crate::frame::flags::DIRECT_SERIAL != 0
                && (!back.direct_serial || self.is_remote_target(&frame.path)))
            || (frame.header.flags & crate::frame::flags::ACTOR_ORIGIN != 0
                && !back.receive_actor_origin)
            || (frame.header.flags & crate::frame::flags::TRACE_CONTEXT != 0
                && !back.supports_trace_for(&frame))
            || (frame.header.flags & crate::frame::flags::MIRROR_SHADOW != 0
                && (!back.supports_mirror_shadow() || !self.control_policy.allows(back)))
            || (frame.header.flags & crate::frame::flags::PATH_SHADOW_DRAIN != 0
                && !back.path_shadow_drain)
            || (frame.header.flags & crate::frame::flags::PATH_TARGET_JOURNAL != 0
                && !back.path_target_journal)
        {
            back.close();
            return;
        }
        if frame.header.flags & crate::frame::flags::BATCH != 0 {
            let Ok(members) = frame.batch_frames() else {
                back.close();
                return;
            };
            for member in members {
                if back.is_closed() {
                    break;
                }
                tokio::task::consume_budget().await;
                self.dispatch_one(member, back, from_node).await;
            }
        } else {
            self.dispatch_one(frame, back, from_node).await;
        }
    }
    async fn dispatch_one(self: &Arc<Self>, frame: Frame, back: &FrameSender, from_node: &str) {
        match frame.header.frame_type {
            frame_type::ASK => {
                self.admit_request(frame, back);
            }
            frame_type::TELL if frame.header.flags & crate::frame::flags::TELL_ACK != 0 => {
                // Completion TELL shares bounded request ownership, panic/close
                // handling and connection-bound return routing with ASK.
                self.admit_request(frame, back);
            }
            frame_type::TELL => self.on_tell(frame, back, from_node).await,
            frame_type::STOP => {
                if self.control_policy.allows(back) {
                    self.on_stop(frame).await;
                } else {
                    back.close();
                }
            }
            frame_type::REPLY | frame_type::REPLY_ERR => self.on_reply(frame, back),
            frame_type::RESOLVE_Q => self.on_resolve_query(frame, back).await,
            frame_type::RESOLVE_R => self.on_resolve_response(frame, back),
            frame_type::INVALIDATE => self.on_invalidate(frame, back),
            frame_type::SYSTEM_EVENT => {
                let mut frame = frame;
                let parent = match frame.take_trace_parent() {
                    Ok(parent) => parent,
                    Err(_) => {
                        back.close();
                        return;
                    }
                };
                // P2 管理通道：admin/gossip/receptionist 同帧不同标签
                match crate::admin::decode_sys_event(&frame.payload) {
                    Ok(event) => {
                        if matches!(
                            event,
                            crate::admin::SysEvent::MembershipGossip(_)
                                | crate::admin::SysEvent::PrefixRoutes(_)
                                | crate::admin::SysEvent::MembershipProbe(_)
                                | crate::admin::SysEvent::ReceptionistSync(_)
                                | crate::admin::SysEvent::ReceptionistSegment(_)
                                | crate::admin::SysEvent::ReceptionistRoutes(_)
                                | crate::admin::SysEvent::ReceptionistRoutesSegment(_)
                        ) && !self.control_policy.allows_cluster(back)
                        {
                            back.close();
                            return;
                        }
                        if matches!(event, crate::admin::SysEvent::PrefixRoutes(_))
                            && (back.prefix_routes.is_none()
                                || frame.header.correlation_id != 0
                                || frame.header.flags != 0
                                || frame.header.seq != crate::frame::SEQ_NONE
                                || !frame.path.is_empty()
                                || !frame.type_key.is_empty())
                        {
                            back.close();
                            return;
                        }
                        if let crate::admin::SysEvent::MembershipProbe(probe) = &event {
                            if probe.request_id() != frame.header.correlation_id
                                || back.peer_capabilities()
                                    & crate::handshake::caps::MEMBERSHIP_PROBES
                                    == 0
                                || frame.header.flags != 0
                                || !frame.path.is_empty()
                                || !frame.type_key.is_empty()
                            {
                                back.close();
                                return;
                            }
                        }
                        if matches!(
                            event,
                            crate::admin::SysEvent::ReceptionistSync(_)
                                | crate::admin::SysEvent::ReceptionistSegment(_)
                                | crate::admin::SysEvent::ReceptionistRoutes(_)
                                | crate::admin::SysEvent::ReceptionistRoutesSegment(_)
                        ) && (back.peer_capabilities()
                            & crate::handshake::caps::RECEPTIONIST_SYNC
                            == 0
                            || frame.header.correlation_id != 0
                            || frame.header.flags != 0
                            || frame.header.seq != crate::frame::SEQ_NONE
                            || !frame.path.is_empty()
                            || !frame.type_key.is_empty())
                        {
                            back.close();
                            return;
                        }
                        if matches!(
                            event,
                            crate::admin::SysEvent::ReceptionistSegment(_)
                                | crate::admin::SysEvent::ReceptionistRoutesSegment(_)
                        ) && !back.supports_receptionist_segments()
                        {
                            back.close();
                            return;
                        }
                        if matches!(
                            event,
                            crate::admin::SysEvent::ReceptionistRoutes(_)
                                | crate::admin::SysEvent::ReceptionistRoutesSegment(_)
                        ) && back.peer_capabilities()
                            & crate::handshake::caps::RECEPTIONIST_ROUTES
                            == 0
                        {
                            back.close();
                            return;
                        }
                        let req_id = match &event {
                            crate::admin::SysEvent::AdminCommand(cmd) => Some(cmd.req_id()),
                            crate::admin::SysEvent::AdminCommandV2(cmd) => Some(cmd.req_id()),
                            crate::admin::SysEvent::AdminReply(reply) => Some(reply.req_id()),
                            crate::admin::SysEvent::AdminReplyV2(reply) => Some(reply.req_id()),
                            _ => None,
                        };
                        if req_id.is_some_and(|id| id != frame.header.correlation_id) {
                            tracing::warn!(
                                "admin frame correlation_id disagrees with payload req_id"
                            );
                            reject_admin_command(
                                &frame,
                                back,
                                "admin frame correlation_id disagrees with payload req_id",
                            );
                            return;
                        }
                        let hook = self.sys_event.read().unwrap().clone();
                        if let Some(hook) = hook {
                            // Import a validated parent only for authorized V2
                            // commands; untraced requests keep the explicit policy.
                            let context =
                                if matches!(&event, crate::admin::SysEvent::AdminCommandV2(_))
                                    && crate::admin::admin_allowed(&self.control_policy, back)
                                {
                                    self.trace_recorder
                                        .context(parent, frame.header.correlation_id)
                                } else {
                                    None
                                };
                            parrot_api::trace::scope(context, async {
                                let cleanup = Cleanup::default();
                                // A hook may already have sent a response. On failure,
                                // close only its connection; never fabricate another.
                                let _close = cleanup.close_on_failure(back);
                                let mut hook = cleanup.owned(hook);
                                let _ = unwind::run(&cleanup, || {
                                    hook.value().on_event(event, back, from_node)
                                })
                                .await;
                                hook.retire();
                            })
                            .await;
                        } else {
                            tracing::debug!("SYSTEM_EVENT ignored (no hook installed)");
                        }
                    }
                    Err(e) => {
                        tracing::warn!(err = %e, "malformed SYSTEM_EVENT rejected");
                        if matches!(frame.payload.first(), Some(0x11..=0x15)) {
                            back.close();
                            return;
                        }
                        reject_admin_command(&frame, back, "malformed administrative command");
                    }
                }
            }
            frame_type::ERROR => {
                let (code, detail) = decode_err_payload(&frame.payload)
                    .unwrap_or((ErrCode::ProtocolViolation, "<undecodable>".into()));
                tracing::warn!(node = %from_node, code = code.name(), %detail, "remote ERROR frame");
                back.close();
            }
            frame_type::ROUTE_HINT => {
                if !self.control_policy.allows_cluster(back) {
                    back.close();
                    return;
                }
                if !back.may_advertise_route() {
                    return;
                }
                // 方案 A 学习通道（07 §6.2）：hub 告知目标直连地址 → 记入
                // 学习缓存，由 direct_dialer 后台拨号（不阻塞分发循环）。
                match Frame::parse_route_hint(&frame.payload) {
                    Ok((node, addr)) => {
                        tracing::debug!(%node, %addr, "route hint learned");
                        self.on_route_hint(&node, &addr, back).await;
                    }
                    Err(e) => {
                        tracing::warn!(err = %e, "malformed ROUTE_HINT dropped");
                    }
                }
            }
            // 心跳/握手由 ConnectionTask 处理；其余已知帧交给 ingress。
            _ => {
                tracing::debug!(
                    ft = frame.header.frame_type,
                    "ingress: frame handled at conn layer"
                );
            }
        }
    }

    fn allows_resolve(&self, frame: &Frame, back: &FrameSender) -> bool {
        self.control_policy.allows_cluster(back)
            && (matches!(
                self.control_policy,
                crate::security::ControlPolicy::InsecureDevelopment
            ) || back.authentication() != crate::security::PeerAuthentication::Unauthenticated)
            && frame.header.hop_count == 0
    }

    /// Cached view scoped to the authenticated replica set, or to the issuing
    /// identity for peers without a persistent Directory roster.
    pub fn cached_resolve(
        &self,
        authority: &FrameSender,
        key: &str,
        now: std::time::Instant,
    ) -> Option<(Vec<String>, crate::cache::CacheState)> {
        if !self.control_policy.allows_cluster(authority) {
            return None;
        }
        self.resolve_cache
            .lock()
            .unwrap()
            .get(&resolve_cache_key(authority, key), now)
            .map(|(endpoints, state)| (endpoints.to_vec(), state))
    }

    /// Outstanding outgoing lookups (hard limit: 64 per ingress).
    pub fn pending_resolves(&self) -> usize {
        self.resolve_pending.lock().unwrap().len()
    }

    pub(crate) fn cached_directory_authority(&self, node: &str) -> Option<FrameSender> {
        self.resolve_cache
            .lock()
            .unwrap()
            .directory_for(node, std::time::Instant::now())
    }

    /// The subscription follows the physical connection that served RESOLVE.
    /// A reconnected authority must revalidate even an otherwise fresh mapping.
    pub(crate) fn cached_directory_route(
        &self,
        issuer: &FrameSender,
        node: &str,
        now: std::time::Instant,
    ) -> Option<(Vec<String>, crate::cache::CacheState)> {
        let key = resolve_cache_key(issuer, node);
        let mut cache = self.resolve_cache.lock().unwrap();
        if !cache.matches_connection(&key, issuer) {
            return None;
        }
        cache
            .get(&key, now)
            .map(|(rows, state)| (rows.to_vec(), state))
    }

    async fn on_resolve_query(&self, frame: Frame, back: &FrameSender) {
        let cleanup = Cleanup::default();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        let permit = match self.resolve_slots.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                let _ = tokio::time::timeout_at(
                    deadline,
                    back.send(Frame::reply_err(
                        frame.header.correlation_id,
                        &frame.path,
                        ErrCode::Overloaded,
                        "resolve concurrency limit reached",
                    )),
                )
                .await;
                return;
            }
        };
        let result = async {
            let _permit = permit;
            if !self.allows_resolve(&frame, back) {
                return Err((
                    ErrCode::Forbidden,
                    "resolve requires a direct authenticated peer".to_owned(),
                ));
            }
            let query = crate::resolve::decode_query(&frame.payload)
                .map_err(|e| (ErrCode::ProtocolViolation, e.to_string()))?;
            if frame.path != query.key
                || frame.type_key != crate::resolve::RESPONSE_KEY
                || frame.header.flags != 0
                || frame.header.seq != crate::frame::SEQ_NONE
                || frame.header.correlation_id == 0
            {
                return Err((
                    ErrCode::ProtocolViolation,
                    "resolve frame path/type key is not bound to its payload".to_owned(),
                ));
            }
            let entry = tokio::time::timeout_at(
                deadline,
                unwind::run(&cleanup, || match self.wire_directory.get() {
                    Some(handle) => Box::pin(handle.resolve_subscribed(&query.key, back)),
                    None => self.local.resolve_directory(&query.key, query.min_version),
                }),
            )
            .await
            .map_err(|_| {
                (
                    ErrCode::Timeout,
                    "directory resolver deadline elapsed".to_owned(),
                )
            })?
            .map_err(|()| {
                (
                    ErrCode::ProtocolViolation,
                    "directory resolver panicked".to_owned(),
                )
            })?
            .map_err(|detail| (ErrCode::DirectoryStale, detail))?;
            // Retain an explicit application error or deadline, but do not
            // publish a successful resolution before future cleanup completes.
            if cleanup.failed() {
                return Err((
                    ErrCode::ProtocolViolation,
                    "directory resolver cleanup panicked".into(),
                ));
            }
            if entry
                .as_ref()
                .is_some_and(|entry| entry.version < query.min_version)
            {
                return Err((
                    ErrCode::DirectoryStale,
                    "resolver returned an obsolete version".into(),
                ));
            }
            Ok(crate::resolve::Response {
                key: query.key,
                entry,
            })
        }
        .await;
        let response = match result {
            Ok(value) => match crate::resolve::encode_response(&value) {
                Ok(payload) => Frame {
                    header: crate::frame::FrameHeader {
                        frame_len: 0,
                        version: crate::frame::PROTOCOL_VERSION,
                        frame_type: frame_type::RESOLVE_R,
                        flags: 0,
                        correlation_id: frame.header.correlation_id,
                        hop_count: 0,
                        hop_limit: frame.header.hop_limit,
                        seq: crate::frame::SEQ_NONE,
                    },
                    path: frame.path,
                    type_key: crate::resolve::RESPONSE_KEY.to_owned(),
                    payload: bytes::Bytes::from(payload),
                },
                Err(e) => Frame::reply_err(
                    frame.header.correlation_id,
                    &frame.path,
                    ErrCode::ProtocolViolation,
                    &e.to_string(),
                ),
            },
            Err((code, detail)) => {
                Frame::reply_err(frame.header.correlation_id, &frame.path, code, &detail)
            }
        };
        // An immediately ready send can report the timeout result even if the
        // resolver consumed its budget. Capacity waits use the same deadline.
        let _ = tokio::time::timeout_at(deadline, back.send(response)).await;
    }

    fn on_resolve_response(&self, frame: Frame, source: &FrameSender) {
        if !self.allows_resolve(&frame, source) {
            source.close();
            return;
        }
        // Invalidation and response acceptance share this fence, including the
        // cache write. No invalidation can fall between consuming the ticket
        // and publishing its result into the cache.
        let mut pending_map = self.resolve_pending.lock().unwrap();
        let Some(slot) = pending_map.get(&frame.header.correlation_id) else {
            return;
        };
        if !slot.connection.same_connection(source) {
            return;
        }
        let response = crate::resolve::decode_response(&frame.payload);
        let valid = response.as_ref().is_ok_and(|response| {
            frame.path == response.key
                && frame.type_key == crate::resolve::RESPONSE_KEY
                && slot.key == response.key
                && frame.header.flags == 0
                && frame.header.seq == crate::frame::SEQ_NONE
                && frame.header.correlation_id != 0
        });
        let pending = pending_map
            .remove(&frame.header.correlation_id)
            .expect("slot checked under lock");
        if !valid {
            drop(pending_map);
            pending.notify(Some(ReplyPayload::Err(
                ErrCode::ProtocolViolation,
                "invalid resolve response or request binding".into(),
            )));
            return;
        }
        let response = response.unwrap();
        let stale = match &response.entry {
            Some(entry) => {
                pending.fence == ResolveFence::Absent || entry.version < pending.min_version
            }
            None => pending.fence == ResolveFence::Present,
        };
        if pending.fence == ResolveFence::Invalidated || stale {
            drop(pending_map);
            pending.notify(Some(ReplyPayload::Err(
                ErrCode::DirectoryStale,
                "resolve result invalidated or older than requested version".into(),
            )));
            return;
        }
        let mut cache = self.resolve_cache.lock().unwrap();
        for slot in pending_map.values_mut().filter(|slot| {
            slot.cache_key == pending.cache_key && slot.fence != ResolveFence::Invalidated
        }) {
            if let Some(entry) = &response.entry {
                slot.min_version = slot.min_version.max(entry.version);
                slot.fence = ResolveFence::Present;
            } else {
                // The authority did not supply a deletion version. A concurrent
                // lookup must retry before publishing another route.
                slot.fence = ResolveFence::Absent;
            }
        }
        if let Some(entry) = &response.entry {
            cache.put_response(
                &pending.cache_key,
                &pending.key,
                entry,
                source,
                std::time::Instant::now(),
            );
        } else {
            // An authoritative absence must not leave an earlier route usable.
            cache.invalidate(&pending.cache_key);
        }
        drop(cache);
        drop(pending_map);
        pending.notify(Some(ReplyPayload::Ok(
            frame.payload,
            crate::resolve::RESPONSE_KEY.to_owned(),
        )));
    }

    fn fail_resolve(&self, cid: u64, source: &FrameSender, code: ErrCode, detail: &str) -> bool {
        let mut pending_map = self.resolve_pending.lock().unwrap();
        let Some(pending) = pending_map.get(&cid) else {
            return false;
        };
        if !pending.connection.same_connection(source) {
            return false;
        }
        let pending = pending_map
            .remove(&cid)
            .expect("pending checked under lock");
        drop(pending_map);
        pending.notify(Some(ReplyPayload::Err(code, detail.to_owned())));
        true
    }

    fn on_invalidate(&self, frame: Frame, source: &FrameSender) {
        if !self.allows_resolve(&frame, source) {
            source.close();
            return;
        }
        match crate::resolve::decode_invalidate(&frame.payload) {
            Ok(value) => {
                if frame.path != value.key || frame.type_key != crate::resolve::RESPONSE_KEY {
                    tracing::warn!("INVALIDATE path does not match payload key");
                    return;
                }
                if frame.header.flags != 0
                    || frame.header.seq != crate::frame::SEQ_NONE
                    || frame.header.correlation_id != 0
                {
                    return;
                }
                let cache_key = resolve_cache_key(source, &value.key);
                let mut pending = self.resolve_pending.lock().unwrap();
                for slot in pending
                    .values_mut()
                    .filter(|slot| slot.cache_key == cache_key)
                {
                    slot.fence = ResolveFence::Invalidated;
                }
                self.resolve_cache
                    .lock()
                    .unwrap()
                    .invalidate_versioned(&cache_key, value.version);
            }
            Err(error) => tracing::warn!(err = %error, "malformed INVALIDATE dropped"),
        }
    }

    /// Issue one authenticated resolve request and update the shared cache.
    /// The callback is bound to the exact connection, so a reply from another
    /// peer cannot satisfy the query.
    pub async fn resolve_remote(
        &self,
        sender: &FrameSender,
        key: &str,
        min_version: u64,
        timeout: std::time::Duration,
    ) -> Result<Option<crate::roles::directory::DirEntry>, crate::RemoteError> {
        crate::transport::notify_safely(self.resolve_remote_inner(
            sender,
            key,
            min_version,
            timeout,
        ))
        .await
    }

    async fn resolve_remote_inner(
        &self,
        sender: &FrameSender,
        key: &str,
        min_version: u64,
        timeout: std::time::Duration,
    ) -> Result<Option<crate::roles::directory::DirEntry>, crate::RemoteError> {
        let deadline = tokio::time::Instant::now()
            .checked_add(timeout)
            .filter(|_| !timeout.is_zero())
            .ok_or_else(|| {
                crate::RemoteError::Transport(
                    "resolve timeout must be positive and representable".into(),
                )
            })?;
        if !self.control_policy.allows_cluster(sender) {
            return Err(crate::RemoteError::Transport(
                "resolve peer is not authorized".into(),
            ));
        }
        let cid = self.callbacks.next_cid();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let identity = Arc::new(());
        let payload = {
            let open = self.ask_open.lock().unwrap();
            let mut pending = self.resolve_pending.lock().unwrap();
            if !*open {
                return Err(crate::RemoteError::Transport(
                    "resolve ingress closed".into(),
                ));
            }
            if pending.len() >= 64 || pending.contains_key(&cid) || cid == 0 {
                return Err(crate::RemoteError::Transport(
                    "resolve pending limit or correlation collision".into(),
                ));
            }
            let cache_key = resolve_cache_key(sender, key);
            let min_version =
                min_version.max(self.resolve_cache.lock().unwrap().version_floor(&cache_key));
            let payload = crate::resolve::encode_query(&crate::resolve::Query {
                key: key.to_owned(),
                min_version,
            })
            .map_err(|e| crate::RemoteError::Codec(e.to_string()))?;
            pending.insert(
                cid,
                ResolvePending {
                    tx,
                    connection: sender.clone(),
                    key: key.to_owned(),
                    cache_key,
                    min_version,
                    fence: ResolveFence::Open,
                    identity: identity.clone(),
                },
            );
            payload
        };
        let _lease = ResolvePendingLease {
            table: self.resolve_pending.clone(),
            cid,
            identity,
        };
        let frame = Frame {
            header: crate::frame::FrameHeader {
                frame_len: 0,
                version: crate::frame::PROTOCOL_VERSION,
                frame_type: frame_type::RESOLVE_Q,
                flags: 0,
                correlation_id: cid,
                hop_count: 0,
                hop_limit: crate::frame::DEFAULT_HOP_LIMIT,
                seq: crate::frame::SEQ_NONE,
            },
            path: key.to_owned(),
            type_key: crate::resolve::RESPONSE_KEY.to_owned(),
            payload: bytes::Bytes::from(payload),
        };
        let sent = tokio::select! {
            biased;
            _ = self.ask_cancel.cancelled() => return Err(crate::RemoteError::Transport("resolve ingress closed".into())),
            result = tokio::time::timeout_at(deadline, sender.send(frame)) => result,
        };
        match sent {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                return Err(crate::RemoteError::Transport(format!(
                    "resolve send failed: {error}"
                )))
            }
            Err(_) => return Err(crate::RemoteError::Transport("resolve send timeout".into())),
        }
        let received = tokio::select! {
            biased;
            _ = self.ask_cancel.cancelled() => return Err(crate::RemoteError::Transport("resolve ingress closed".into())),
            _ = sender.closed() => return Err(crate::RemoteError::Transport("resolve connection closed".into())),
            result = tokio::time::timeout_at(deadline, rx) => result,
        };
        let reply = match received {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => {
                return Err(crate::RemoteError::Transport(
                    "resolve connection closed".into(),
                ))
            }
            Err(_) => return Err(crate::RemoteError::Transport("resolve timeout".into())),
        };
        match reply {
            ReplyPayload::Ok(bytes, _) => {
                let response = crate::resolve::decode_response(&bytes)
                    .map_err(|e| crate::RemoteError::Codec(e.to_string()))?;
                if response.key != key {
                    return Err(crate::RemoteError::Codec(
                        "resolve response key does not match request".into(),
                    ));
                }
                Ok(response.entry)
            }
            ReplyPayload::Err(code, detail) => Err(crate::RemoteError::Codec(format!(
                "{}: {}",
                code.name(),
                detail
            ))),
        }
    }

    /// Push a versioned invalidation over an authenticated cluster link.
    pub async fn invalidate_remote(
        &self,
        sender: &FrameSender,
        key: &str,
        version: u64,
    ) -> Result<(), crate::RemoteError> {
        if !self.control_policy.allows_cluster(sender) {
            return Err(crate::RemoteError::Transport(
                "invalidate peer is not authorized".into(),
            ));
        }
        sender
            .send(crate::resolve::invalidate_frame(key, version)?)
            .await
    }

    fn is_remote_target(&self, path: &str) -> bool {
        target_node(path).is_some_and(|target| {
            self.relay
                .read()
                .unwrap()
                .as_ref()
                .is_some_and(|router| target != router.self_node())
        })
    }

    /// Mirror ingress to a raw local actor with independent, bounded admission.
    pub fn register_wire_mirror(
        &self,
        policy: crate::mirror::WireMirrorPolicy,
        options: crate::mirror::WireMirrorOptions,
    ) -> Result<crate::mirror::WireMirrorHandle, crate::mirror::WireMirrorError> {
        self.mirrors.register(policy, options)
    }

    pub(crate) fn attach_mirror_system(&self, system: std::sync::Weak<crate::RemoteActorSystem>) {
        self.mirrors.attach_remote(system);
    }

    pub(crate) async fn control_mirror(
        &self,
        command: crate::mirror_control::MirrorControl,
    ) -> Result<crate::mirror_control::MirrorControlReply, String> {
        use crate::mirror_control::MirrorControl;
        command.validate()?;
        match command {
            MirrorControl::TargetCandidate => self.mirror_targets.candidate(),
            MirrorControl::InspectTarget { session, target } => {
                self.mirror_targets.inspect(session, target)
            }
            MirrorControl::ReadTargetState {
                session,
                target,
                view_id,
            } => self.mirror_targets.read_state(session, target, view_id),
            MirrorControl::BindTarget { session, target } => {
                if !self
                    .relay
                    .read()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|r| r.self_node() == target.address.node)
                {
                    return Err("foreign target node".into());
                }
                self.mirror_targets
                    .bind(session, target, self.local.as_ref())
            }
            MirrorControl::RetireTarget { session, target } => {
                self.mirror_targets.retire(session, &target).await
            }
            other => self.mirror_control.execute(&self.mirrors, other).await,
        }
    }

    /// Atomically install an owned policy group; existing sources are never replaced.
    pub fn register_wire_mirror_group(
        &self,
        policies: Vec<(
            crate::mirror::WireMirrorPolicy,
            crate::mirror::WireMirrorOptions,
        )>,
    ) -> Result<crate::mirror::WireMirrorGroup, crate::mirror::WireMirrorError> {
        self.mirrors.register_group(policies)
    }

    pub fn remove_wire_mirror(&self, prefix: &str) -> Option<crate::mirror::WireMirrorHandle> {
        self.mirrors.remove(prefix)
    }

    pub(crate) fn register_local_component_mirrors(
        &self,
        policies: Vec<(
            crate::mirror::WireMirrorPolicy,
            crate::mirror::WireMirrorOptions,
        )>,
        owners: &std::collections::BTreeMap<String, Arc<dyn parrot_api::address::ActorRef>>,
        bind_sources: bool,
    ) -> Result<crate::mirror::WireMirrorGroup, crate::mirror::WireMirrorError> {
        self.mirrors.replace_group_deferred(
            None,
            policies,
            &mut Default::default(),
            None,
            Some(crate::mirror::AssemblyOwners {
                actors: owners,
                bind_sources,
            }),
        )
    }

    fn select_application_mirror(&self, frame: &Frame) -> Option<crate::mirror::WireMirrorHandle> {
        if !self.mirrors.is_enabled()
            || frame.header.flags & crate::frame::flags::MIRROR_SHADOW != 0
        {
            return None;
        }
        // A qualified destination is eligible only when an installed router
        // proves it is this node. Transit/unknown authorities are not local.
        if let Some(node) = target_node(&frame.path) {
            if !self
                .relay
                .read()
                .unwrap()
                .as_ref()
                .is_some_and(|r| r.self_node() == node)
            {
                return None;
            }
        }
        if matches!(
            frame.type_key.as_str(),
            crate::durable::DURABLE_KEY
                | crate::roles::directory::client::READ_KEY
                | crate::roles::directory::client::CLIENT_KEY
                | crate::roles::directory::ownership::KEY
                | crate::roles::directory::membership::KEY
                | crate::roles::directory::network::RAFT_KEY
        ) {
            return None;
        }
        self.mirrors.select(local_path(&frame.path))
    }

    fn offer_application_mirror(handle: &crate::mirror::WireMirrorHandle, frame: &Frame) {
        if frame.header.frame_type == frame_type::ASK {
            if let Ok(payload) = frame.borrowed_ask_payload() {
                handle.offer_bytes(local_path(&frame.path), frame.application_key(), payload);
            }
        } else {
            handle.offer_bytes(
                local_path(&frame.path),
                frame.application_key(),
                &frame.payload,
            );
        }
    }

    fn application_forward(&self, frame: &Frame) -> Option<String> {
        if self.is_remote_target(&frame.path) {
            return None;
        }
        self.local
            .forwarding_target(local_path(&frame.path))
            .filter(|target| self.is_remote_target(target))
    }

    fn resolve_application_path(&self, frame: &mut Frame) {
        if let Some(target) = self.application_forward(frame) {
            frame.path = target;
        }
    }

    fn prepare_application(
        &self,
        frame: &mut Frame,
        forward: bool,
    ) -> Option<crate::mirror::WireMirrorHandle> {
        let bound = self.select_application_mirror(frame).filter(|handle| {
            if handle.source_owner().is_some() {
                true
            } else {
                Self::offer_application_mirror(handle, frame);
                false
            }
        });
        if let Some(target) = forward.then(|| self.application_forward(frame)).flatten() {
            if let Some(handle) = &bound {
                if let Some((root, owner)) = handle.source_owner() {
                    if root == local_path(&frame.path)
                        && Cleanup::default().call(|| owner.path() == target) == Ok(true)
                    {
                        Self::offer_application_mirror(handle, frame);
                    }
                }
            }
            frame.path = target;
            return None;
        }
        bound
    }

    async fn pin_mirror_source<'a>(
        &self,
        handle: Option<&crate::mirror::WireMirrorHandle>,
        frame: &Frame,
        pinned: Option<ordered::PinnedActor>,
        cleanup: &'a Cleanup,
    ) -> Option<unwind::Owned<'a, Result<Option<parrot_api::types::BoxedActorRef>, ()>>> {
        if handle.is_none() && pinned.is_none() {
            return None;
        }
        let path = local_path(&frame.path);
        let target = cleanup.owned(match pinned {
            Some(actor) => Ok(Some(actor.take())),
            None => unwind::run(cleanup, || self.local.lookup(path)).await,
        });
        if let (Some(handle), Ok(Some(actor))) = (handle, target.value()) {
            if let Some((root, owner)) = handle.source_owner() {
                if !cleanup.failed()
                    && Cleanup::default().call(|| {
                        self.local
                            .owns_mirror_source(root, owner, path, actor.as_ref())
                    }) == Ok(true)
                {
                    Self::offer_application_mirror(handle, frame);
                }
            }
        }
        Some(target)
    }

    fn admit_request(self: &Arc<Self>, frame: Frame, back: &FrameSender) {
        let open = self.ask_open.lock().unwrap();
        if back.is_closed() {
            return;
        }
        let bytes = frame
            .payload
            .len()
            .checked_add(frame.path.len())
            .and_then(|n| n.checked_add(frame.type_key.len()));
        let permits = if *open {
            let source = budget_source(Self::business_source(&frame, back), back);
            bytes.and_then(|bytes| self.ask_budget.acquire(source, bytes))
        } else {
            None
        };
        let Some(permits) = permits else {
            let code = if *open {
                ErrCode::Overloaded
            } else {
                ErrCode::Stopped
            };
            drop(open);
            // Do not create a waiting task for rejection. If even the error
            // cannot fit, disconnect this exact connection so callers observe
            // failure and a full writer cannot block the global dispatcher.
            if back
                .send_frame_sync(Frame::reply_err(
                    frame.header.correlation_id,
                    &frame.path,
                    code,
                    "inbound request admission closed or at capacity",
                ))
                .is_err()
            {
                back.close();
            }
            return;
        };
        let back = back.clone();
        let this = self.clone();
        self.ask_tasks.spawn(async move {
            let _permits = permits;
            let local_delivery = std::sync::atomic::AtomicBool::new(false);
            let request = async {
                // Cover lookup, synchronous ActorRef::send construction,
                // codecs and reply encoding as well as polling the actor.
                let cid = frame.header.correlation_id;
                let path = frame.path.clone();
                let cleanup = Cleanup::default();
                if unwind::run(&cleanup, || {
                    Box::pin(this.handle_request(frame, &back, &local_delivery))
                })
                .await
                .is_err()
                {
                    let _ = back
                        .send(Frame::reply_err(
                            cid,
                            &path,
                            ErrCode::ProtocolViolation,
                            "inbound request handler panicked",
                        ))
                        .await;
                }
            };
            tokio::pin!(request);
            tokio::select! {
                biased;
                _ = this.ask_cancel.cancelled() => {},
                _ = back.closed() => {
                    // A local actor may still be processing. Keep the original
                    // budget and receipt until completion or system shutdown.
                    if local_delivery.load(Ordering::Relaxed) {
                        tokio::select! {
                            _ = this.ask_cancel.cancelled() => {},
                            _ = request => {},
                        }
                    }
                },
                _ = &mut request => {},
            }
        });
    }

    /// Attach a local recorder to future requests carrying a negotiated causal
    /// parent. Existing operations retain their recorder; None disables capture
    /// without disabling metadata propagation. This does not authenticate peers.
    pub fn set_trace_recorder(&self, recorder: Option<parrot_api::trace::TraceRecorder>) {
        self.trace_recorder.set(recorder);
    }

    pub(crate) fn attach_trace_recorder(
        &self,
        recorder: parrot_api::trace::TraceRecorder,
        policy: crate::IncomingTracePolicy,
    ) -> crate::TraceRecorderAttachment {
        self.trace_recorder.attach(recorder, policy)
    }

    fn request_context(
        &self,
        frame: &mut Frame,
    ) -> Result<Option<parrot_api::trace::TraceContext>, crate::frame::FrameError> {
        let parent = frame.take_trace_parent()?;
        Ok(self
            .trace_recorder
            .context(parent, frame.header.correlation_id))
    }

    #[cfg(test)]
    async fn on_request(self: &Arc<Self>, frame: Frame, back: &FrameSender) {
        self.handle_request(frame, back, &std::sync::atomic::AtomicBool::new(false))
            .await;
    }

    async fn handle_request(
        self: &Arc<Self>,
        mut frame: Frame,
        back: &FrameSender,
        local_delivery: &std::sync::atomic::AtomicBool,
    ) {
        if frame.type_key == crate::ordered::ADMIT_KEY {
            self.on_ordered_tell(frame, back).await;
            return;
        }
        if frame.type_key == crate::ordered::CONTROL_KEY {
            self.on_ordered_control(frame, back).await;
            return;
        }
        let Ok(context) = self.request_context(&mut frame) else {
            back.close();
            return;
        };
        let shadow = frame.header.flags & crate::frame::flags::MIRROR_SHADOW != 0;
        if shadow {
            // Validated by dispatch. A relative receiver budget bounds pending
            // lookup/admission even when the source times out or disconnects.
            let millis = u32::from_le_bytes(
                frame.payload[..4]
                    .try_into()
                    .expect("validated shadow budget"),
            );
            frame.payload = frame.payload.slice(4..);
            let cid = frame.header.correlation_id;
            let path = frame.path.clone();
            let deadline =
                tokio::time::Instant::now() + std::time::Duration::from_millis(millis.into());
            parrot_api::trace::scope(context, async {
                if tokio::time::timeout_at(
                    deadline,
                    self.on_request_scoped(frame, back, local_delivery, Some(deadline)),
                )
                .await
                .is_err()
                {
                    back.send_reply(Frame::reply_err(
                        cid,
                        &path,
                        ErrCode::Timeout,
                        "shadow admission deadline elapsed; admission may have occurred",
                    ));
                }
            })
            .await;
        } else {
            parrot_api::trace::scope(
                context,
                self.on_request_scoped(frame, back, local_delivery, None),
            )
            .await;
        }
    }

    async fn on_request_scoped(
        &self,
        mut frame: Frame,
        back: &FrameSender,
        local_delivery: &std::sync::atomic::AtomicBool,
        shadow_deadline: Option<tokio::time::Instant>,
    ) {
        if frame.type_key == crate::roles::directory::membership::KEY {
            self.on_directory_membership(frame, back).await;
            return;
        }
        if frame.type_key == crate::roles::directory::ownership::KEY {
            self.on_directory_ownership(frame, back).await;
            return;
        }
        if frame.type_key == crate::roles::directory::client::READ_KEY {
            self.on_directory_read(frame, back).await;
            return;
        }
        if frame.type_key == crate::roles::directory::client::CLIENT_KEY {
            self.on_directory_client(frame, back).await;
            return;
        }
        if frame.type_key == crate::roles::directory::network::RAFT_KEY {
            self.on_directory_request(frame, back).await;
            return;
        }
        if frame.type_key == crate::durable::DURABLE_KEY {
            self.on_durable_request(frame, back).await;
            return;
        }
        let source = Self::business_source(&frame, back);
        if !self.allows_actor(&frame.path, back, source) {
            back.send_reply(Frame::reply_err(
                frame.header.correlation_id,
                &frame.path,
                ErrCode::Forbidden,
                "actor access denied",
            ));
            return;
        }
        let shadow = frame.header.flags & crate::frame::flags::MIRROR_SHADOW != 0;
        let tracked = frame.type_key == receipts::TRACKED;
        let query = frame.type_key == receipts::QUERY;
        let leased = frame.type_key == crate::mirror_control::target::KEY;
        let bound = leased || tracked || query || frame.type_key == crate::component_instance::KEY;
        if bound
            && ((leased && !shadow)
                || (shadow
                    && (!back.instance_shadow
                        || tracked
                        || query
                        || !local_path(&frame.path).starts_with("/user/")))
                || ((tracked || query)
                    && (!back.component_receipts
                        || !local_path(&frame.path).starts_with("/user/")))
                || (query && frame.header.frame_type != frame_type::ASK)
                || back.authentication() != crate::PeerAuthentication::MutualTls
                || frame.header.hop_count != 0
                || !crate::actor_path::split(&frame.path).is_some_and(|(node, path)| {
                    (path.starts_with("/user/")
                        || (path.starts_with("/wiring/") && self.actor_acl.is_some()))
                        && self
                            .relay
                            .read()
                            .unwrap()
                            .as_ref()
                            .is_some_and(|r| node == r.self_node())
                }))
        {
            back.send_reply(Frame::reply_err(
                frame.header.correlation_id,
                &frame.path,
                ErrCode::Forbidden,
                "component calls require a direct authenticated destination",
            ));
            return;
        }
        let mut source_mirror = None;
        if shadow {
            let path = local_path(&frame.path);
            let local = target_node(&frame.path).is_none_or(|node| {
                self.relay
                    .read()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|r| r.self_node() == node)
            });
            if !local
                || !crate::mirror::canonical(path)
                || path == "/"
                || self.local.forwarding_target(path).is_some()
            {
                back.send_reply(Frame::reply_err(
                    frame.header.correlation_id,
                    &frame.path,
                    ErrCode::ProtocolViolation,
                    "shadow destination must be a raw actor on this node",
                ));
                return;
            }
        } else if !bound {
            source_mirror = self.prepare_application(&mut frame, true);
        }
        let cid = frame.header.correlation_id;
        let completion = frame.header.frame_type == frame_type::TELL;
        // Node identity precedes local lookup and codec dispatch. A router
        // can forward opaque payloads and cannot capture a remote namesake.
        if self.is_remote_target(&frame.path) {
            self.try_relay_request(&frame, back, cid).await;
            return;
        }
        // 剥 reply_to 前缀（DEV_01 §3.1 约定）
        frame.forward_actor_origin(None);
        let decoded_payload = if completion {
            Ok((None, frame.payload.clone()))
        } else {
            frame.split_reply_to()
        };
        let (reply_to, payload) = match decoded_payload {
            Ok(v) => v,
            Err(e) => {
                let _ = back
                    .send(Frame::reply_err(
                        cid,
                        &frame.path,
                        ErrCode::ProtocolViolation,
                        &e.to_string(),
                    ))
                    .await;
                return;
            }
        };
        let (path_identity, payload) = if frame.header.flags
            & crate::frame::flags::PATH_TARGET_JOURNAL
            != 0
        {
            let Some((identity, payload)) =
                crate::mirror_control::path_target::decode(back.node_id(), &frame.path, &payload)
            else {
                back.send_reply(Frame::reply_err(
                    cid,
                    &frame.path,
                    ErrCode::ProtocolViolation,
                    "invalid mirror path identity",
                ));
                return;
            };
            (Some(identity), payload)
        } else {
            (None, payload)
        };
        let (id, payload) = if tracked {
            let Some((id, _)) = payload.split_first_chunk::<16>() else {
                back.send_reply(Frame::reply_err(
                    cid,
                    &frame.path,
                    ErrCode::ProtocolViolation,
                    "missing call identity",
                ));
                return;
            };
            (Some(*id), payload.slice(16..))
        } else {
            (None, payload)
        };
        let (slot, payload) = if leased {
            let Some((bytes, _)) = payload.split_first_chunk::<24>() else {
                back.send_reply(Frame::reply_err(
                    cid,
                    &frame.path,
                    ErrCode::ProtocolViolation,
                    "missing mirror target slot",
                ));
                return;
            };
            (
                Some(crate::mirror_control::MirrorSessionId {
                    incarnation: bytes[..16].try_into().unwrap(),
                    sequence: u64::from_le_bytes(bytes[16..].try_into().unwrap()),
                }),
                payload.slice(24..),
            )
        } else {
            (None, payload)
        };
        let binding = if bound {
            match crate::component_instance::InstanceMessage::decode(&payload) {
                Ok(message) => Some(message),
                Err(detail) => {
                    back.send_reply(Frame::reply_err(
                        cid,
                        &frame.path,
                        ErrCode::ProtocolViolation,
                        detail,
                    ));
                    return;
                }
            }
        } else {
            None
        };
        let _admission = if let Some(slot) = slot {
            let Some(permit) = self.mirror_targets.admit(
                slot,
                back.node_id(),
                local_path(&frame.path),
                binding.as_ref().expect("bound target"),
            ) else {
                back.send_reply(Frame::reply_err(
                    cid,
                    &frame.path,
                    ErrCode::Forbidden,
                    "mirror target is closed or does not match",
                ));
                return;
            };
            Some(permit)
        } else {
            None
        };
        if query {
            let message = binding.as_ref().expect("bound query");
            let Ok(id) = <&[u8; 16]>::try_from(message.payload) else {
                back.send_reply(Frame::reply_err(
                    cid,
                    &frame.path,
                    ErrCode::ProtocolViolation,
                    "invalid call identity",
                ));
                return;
            };
            let path = local_path(&frame.path);
            let scope = receipts::scope(back.node_id(), path, message);
            let mut status = self.component_receipts.status(id, scope);
            if message.key != receipts::QUERY
                || (status != receipts::Status::Unknown
                    && self
                        .local
                        .lookup_component(message.component, message.generation, path)
                        .await
                        .is_none())
            {
                status = receipts::Status::Unknown;
            }
            let _ = back
                .send(Frame::reply(cid, "", receipts::STATUS, status.response(id)))
                .await;
            return;
        }
        let (key, data) = binding
            .as_ref()
            .map_or((frame.type_key.as_str(), payload.as_ref()), |m| {
                (m.key, m.payload)
            });
        let cleanup = Cleanup::default();
        let pinned = self
            .pin_mirror_source(source_mirror.as_ref(), &frame, None, &cleanup)
            .await;
        let decoded = match cleanup.call(|| CodecRegistry::global().decode_incoming(key, data)) {
            Ok(Ok(message)) => message,
            outcome => {
                let (code, detail) = match outcome {
                    Ok(Err(code)) => (code, format!("type_key={}", frame.type_key)),
                    _ => (
                        ErrCode::ProtocolViolation,
                        "inbound request decoder panicked".into(),
                    ),
                };
                let _ = back
                    .send(Frame::reply_err(cid, &frame.path, code, &detail))
                    .await;
                return;
            }
        };
        let mut decoded = cleanup.owned(decoded);
        let path = local_path(&frame.path);
        enum Destination {
            Actor(parrot_api::types::BoxedActorRef),
            Wire(crate::component_instance::WireTarget),
        }
        // Poll and drop the lookup future independently, before mapping the
        // returned reference. A wrapper awaiting it could unwind through both.
        let target = match &binding {
            Some(m) if path.starts_with("/wiring/") => unwind::run(&cleanup, || {
                self.local
                    .lookup_wire_target(m.component, m.generation, path)
            })
            .await
            .map(|target| target.map(Destination::Wire)),
            Some(m) => unwind::run(&cleanup, || {
                self.local.lookup_component(m.component, m.generation, path)
            })
            .await
            .map(|target| target.map(Destination::Actor)),
            None if pinned.is_some() => pinned
                .unwrap()
                .take()
                .map(|target| target.map(Destination::Actor)),
            None => unwind::run(&cleanup, || self.local.lookup(path))
                .await
                .map(|target| target.map(Destination::Actor)),
        };
        let target = match target {
            Ok(Some(target)) => target,
            Ok(None) => {
                decoded.retire();
                if cleanup.failed() {
                    let _ = back
                        .send(Frame::reply_err(
                            cid,
                            &frame.path,
                            ErrCode::ProtocolViolation,
                            "inbound lookup/input cleanup panicked",
                        ))
                        .await;
                    return;
                }
                if bound
                    || self.try_relay_request(&frame, back, cid).await
                        == Some(ErrCode::ActorNotFound)
                {
                    let _ = back
                        .send(Frame::reply_err(
                            cid,
                            &frame.path,
                            ErrCode::ActorNotFound,
                            &frame.path,
                        ))
                        .await;
                }
                return;
            }
            Err(()) => {
                decoded.retire();
                let _ = back
                    .send(Frame::reply_err(
                        cid,
                        &frame.path,
                        ErrCode::ProtocolViolation,
                        "inbound lookup panicked",
                    ))
                    .await;
                return;
            }
        };
        let mut target = cleanup.owned(target);
        if cleanup.failed() {
            target.retire();
            decoded.retire();
            let _ = back
                .send(Frame::reply_err(
                    cid,
                    &frame.path,
                    ErrCode::ProtocolViolation,
                    "lookup cleanup panicked",
                ))
                .await;
            return;
        }
        // Construct, poll and retire the user future independently. Both owners
        // also remain guarded if connection or system cancellation drops us.
        let execution = if let Some(id) = id {
            let scope = receipts::scope(
                back.node_id(),
                path,
                binding.as_ref().expect("tracked component"),
            );
            match self.component_receipts.begin(id, scope) {
                Ok(execution) => {
                    local_delivery.store(true, Ordering::Relaxed);
                    Some(execution)
                }
                Err(code) => {
                    back.send_reply(Frame::reply_err(
                        cid,
                        &frame.path,
                        code,
                        "component receipt admission failed",
                    ));
                    return;
                }
            }
        } else {
            None
        };
        let outcome = unwind::run(&cleanup, || {
            let target = match target.value() {
                Destination::Actor(actor) => actor,
                Destination::Wire(crate::component_instance::WireTarget::Local {
                    actor,
                    source,
                }) => {
                    let message = decoded.take();
                    return Box::pin(async move {
                        let call = source.admit(completion).map_err(|e| e.to_actor_error())?;
                        local_delivery.store(true, Ordering::Relaxed);
                        call.mark_queued();
                        let result = if frame.header.flags & crate::frame::flags::URGENT != 0 {
                            actor
                                .send_with_options(
                                    message,
                                    parrot_api::message::MessageOptions {
                                        priority: parrot_api::message::MessagePriority::HIGH,
                                        ..Default::default()
                                    },
                                )
                                .await
                        } else {
                            actor.send(message).await
                        };
                        if result.is_ok()
                            || matches!(
                                &result,
                                Err(parrot_api::errors::ActorError::ActorNotFound(_))
                            )
                        {
                            call.local_completed();
                        }
                        result
                    }) as parrot_api::types::BoxedFuture<'_, _>;
                }
                Destination::Wire(crate::component_instance::WireTarget::Remote(instance)) => {
                    // Bound the second hop even if its peer stops responding.
                    // A completion TELL must not require a serializable actor reply.
                    let deadline = std::time::Duration::from_secs(5);
                    let message = decoded.take();
                    let target = instance.0.clone().for_forwarding();
                    let urgent = frame.header.flags & crate::frame::flags::URGENT != 0;
                    return Box::pin(async move {
                        if completion {
                            target.deliver_with_ack(message, deadline).await?;
                            return Ok(Box::new(()) as parrot_api::types::BoxedMessage);
                        }
                        target
                            .send_with_options(
                                message,
                                parrot_api::message::MessageOptions {
                                    timeout: Some(deadline),
                                    priority: if urgent {
                                        parrot_api::message::MessagePriority::HIGH
                                    } else {
                                        Default::default()
                                    },
                                    ..Default::default()
                                },
                            )
                            .await
                    });
                }
            };
            if let Some(deadline) = shadow_deadline {
                // A synchronous decoder, lookup or future constructor can
                // outlast the outer timeout or the connection in a single poll.
                let check = move || {
                    if back.is_closed() || self.ask_cancel.is_cancelled() {
                        Err(parrot_api::errors::ActorError::Stopped)
                    } else if tokio::time::Instant::now() >= deadline {
                        Err(parrot_api::errors::ActorError::Timeout)
                    } else {
                        Ok(())
                    }
                };
                if let Err(error) = check() {
                    return Box::pin(async move { Err(error) });
                }
                // Capture before delivery; a later lookup could resolve a replacement.
                let mailbox = if frame.header.flags & crate::frame::flags::PATH_SHADOW_DRAIN != 0 {
                    self.local
                        .mirror_path_mailbox_receipt(path, target.as_ref())
                        .map(crate::mirror_control::target::share_mailbox)
                } else {
                    None
                };
                let mailbox_id =
                    if path_identity.is_some() || (mailbox.is_some() && back.path_mailbox_id) {
                        target.mailbox_id()
                    } else {
                        None
                    };
                if let Err(error) = check() {
                    return Box::pin(async move { Err(error) });
                }
                let journal = _admission
                    .as_ref()
                    .and_then(|(_, scope)| scope.as_ref())
                    .zip(self.mirror_targets.journal.as_ref());
                let decoded = &mut decoded;
                let path_record = path_identity.as_ref().zip(self.path_target.as_ref());
                Box::pin(async move {
                    if let Some((id, log)) = path_record {
                        log.begin(id, cid, key, data, mailbox_id)
                            .await
                            .map_err(parrot_api::errors::ActorError::InternalError)?;
                        check()?;
                    }
                    if let Some((scope, journal)) = journal {
                        journal
                            .begin(scope, cid, key, data)
                            .await
                            .map_err(parrot_api::errors::ActorError::InternalError)?;
                        check()?;
                    }
                    let mut admission = target.deliver(decoded.take());
                    std::future::poll_fn(|cx| {
                        check()?;
                        admission.as_mut().poll(cx)
                    })
                    .await?;
                    if let Some((id, log)) = path_record {
                        local_delivery.store(true, Ordering::Relaxed);
                        log.admit(id, cid)
                            .await
                            .map_err(parrot_api::errors::ActorError::InternalError)?;
                    }
                    if let Some((scope, journal)) = journal {
                        journal
                            .admit(scope, cid)
                            .await
                            .map_err(parrot_api::errors::ActorError::InternalError)?;
                    }
                    let drained = mailbox.is_some();
                    if let Some(mailbox) = mailbox {
                        mailbox
                            .await
                            .map_err(parrot_api::errors::ActorError::InternalError)?;
                        if let Some((id, log)) = path_record {
                            log.drain(id, cid)
                                .await
                                .map_err(parrot_api::errors::ActorError::InternalError)?;
                        }
                    }
                    Ok(Box::new((
                        drained,
                        mailbox_id.filter(|_| drained && back.path_mailbox_id),
                    )) as parrot_api::types::BoxedMessage)
                })
                    as parrot_api::types::BoxedFuture<
                        '_,
                        parrot_api::types::ActorResult<parrot_api::types::BoxedMessage>,
                    >
            } else if frame.header.flags & crate::frame::flags::URGENT != 0 {
                target.send_with_options(
                    decoded.take(),
                    parrot_api::message::MessageOptions {
                        priority: parrot_api::message::MessagePriority::HIGH,
                        ..Default::default()
                    },
                )
            } else {
                target.send(decoded.take())
            }
        })
        .await;
        // A successful business result is terminal even if encoding or sending
        // its reply subsequently fails. An ambiguous actor error stays unknown.
        if outcome.as_ref().is_ok_and(|result| result.is_ok()) {
            if let Some(execution) = execution {
                execution.finish();
            }
        }
        let mut response = match outcome {
            Ok(Ok(reply)) => {
                let mut reply = cleanup.owned(reply);
                let response = if shadow {
                    let (drained, mailbox) = reply
                        .value()
                        .downcast_ref::<(bool, Option<uuid::Uuid>)>()
                        .copied()
                        .unwrap_or_default();
                    let key = if frame.header.flags & crate::frame::flags::PATH_SHADOW_DRAIN != 0
                        && drained
                    {
                        crate::frame::MIRROR_PATH_DRAINED_KEY
                    } else {
                        crate::frame::MIRROR_ADMISSION_KEY
                    };
                    let data = mailbox
                        .map(|id| bytes::Bytes::copy_from_slice(id.as_bytes()))
                        .unwrap_or_default();
                    Frame::reply(cid, "", key, data)
                } else if completion {
                    Frame::tell_completed(cid)
                } else {
                    match cleanup.call(|| CodecRegistry::global().encode_outgoing(reply.value())) {
                        Ok(Ok((key, payload))) => Frame::reply(
                            cid,
                            &reply_to.unwrap_or_default(),
                            &key,
                            bytes::Bytes::from(payload),
                        ),
                        Ok(Err(code)) => {
                            Frame::reply_err(cid, &frame.path, code, "reply type not remotable")
                        }
                        Err(()) => Frame::reply_err(
                            cid,
                            &frame.path,
                            ErrCode::ProtocolViolation,
                            "reply encoder panicked",
                        ),
                    }
                };
                reply.retire();
                response
            }
            Ok(Err(error)) => {
                let mut error = cleanup.owned(error);
                let (code, detail) = cleanup
                    .call(|| ErrCode::from_actor_error(error.value()))
                    .unwrap_or((
                        ErrCode::ProtocolViolation,
                        "error formatter panicked".into(),
                    ));
                error.retire();
                Frame::reply_err(cid, &frame.path, code, &detail)
            }
            Err(()) => Frame::reply_err(
                cid,
                &frame.path,
                ErrCode::ProtocolViolation,
                "inbound actor invocation panicked",
            ),
        };
        target.retire();
        decoded.retire();
        // Keep an already failed request's stable error; never acknowledge a
        // successful operation before its independently owned inputs retire.
        if cleanup.failed() && response.header.frame_type == frame_type::REPLY {
            response = Frame::reply_err(
                cid,
                &frame.path,
                ErrCode::ProtocolViolation,
                "inbound request cleanup panicked",
            );
        }
        let _ = back.send(response).await;
    }

    fn authorize_directory_client(
        &self,
        frame: &Frame,
        back: &FrameSender,
        path: &str,
    ) -> Result<(), crate::roles::directory::network::NetworkDirectoryError> {
        use crate::roles::directory::network::NetworkDirectoryError;
        if !self.control_policy.allows(back)
            || !matches!(
                back.authentication(),
                crate::PeerAuthentication::MutualTls | crate::PeerAuthentication::InProcess
            )
            || frame.header.hop_count != 0
        {
            return Err(NetworkDirectoryError::Forbidden);
        }
        let node = self
            .relay
            .read()
            .ok()
            .and_then(|r| r.as_ref().map(|r| r.self_node().to_owned()));
        if frame.header.frame_type != frame_type::ASK
            || node.is_none_or(|node| frame.path != format!("parrot://{node}{path}"))
        {
            return Err(NetworkDirectoryError::Invalid(
                "Directory client requires an ASK bound to this node".into(),
            ));
        }
        Ok(())
    }
    async fn on_directory_read(&self, frame: Frame, back: &FrameSender) {
        use crate::roles::directory::{client, network::NetworkDirectoryError};
        let result = async {
            self.authorize_directory_client(&frame, back, client::READ_PATH)?;
            let endpoint = self
                .local
                .directory_receiver()
                .ok_or(NetworkDirectoryError::Closed)?;
            let (_, bytes) = frame
                .split_reply_to()
                .map_err(|e| NetworkDirectoryError::Invalid(e.to_string()))?;
            client::receive_read(&endpoint, &bytes).await
        }
        .await;
        let reply = match bincode::serde::encode_to_vec(result, bincode::config::standard()) {
            Ok(bytes) => Frame::reply(
                frame.header.correlation_id,
                "",
                client::READ_REPLY_KEY,
                bytes::Bytes::from(bytes),
            ),
            Err(e) => Frame::reply_err(
                frame.header.correlation_id,
                &frame.path,
                ErrCode::CodecError,
                &e.to_string(),
            ),
        };
        let _ = back.send(reply).await;
    }
    async fn on_directory_client(&self, frame: Frame, back: &FrameSender) {
        use crate::roles::directory::{client, network::NetworkDirectoryError};
        let result = async {
            self.authorize_directory_client(&frame, back, client::CLIENT_PATH)?;
            let endpoint = self
                .local
                .directory_receiver()
                .ok_or(NetworkDirectoryError::Closed)?;
            let (_, payload) = frame
                .split_reply_to()
                .map_err(|e| NetworkDirectoryError::Invalid(e.to_string()))?;
            client::receive(&endpoint, back.node_id(), payload).await
        }
        .await;
        let reply = match bincode::serde::encode_to_vec(result, bincode::config::standard()) {
            Ok(bytes) => Frame::reply(
                frame.header.correlation_id,
                "",
                client::CLIENT_REPLY_KEY,
                bytes::Bytes::from(bytes),
            ),
            Err(e) => Frame::reply_err(
                frame.header.correlation_id,
                &frame.path,
                ErrCode::CodecError,
                &e.to_string(),
            ),
        };
        let _ = back.send(reply).await;
    }
    async fn on_directory_ownership(&self, frame: Frame, back: &FrameSender) {
        use crate::roles::directory::{network::NetworkDirectoryError, ownership};
        let result = async {
            self.authorize_directory_client(&frame, back, ownership::PATH)?;
            let endpoint = self
                .local
                .directory_receiver()
                .ok_or(NetworkDirectoryError::Closed)?;
            let (_, payload) = frame
                .split_reply_to()
                .map_err(|e| NetworkDirectoryError::Invalid(e.to_string()))?;
            ownership::receive(&endpoint, back.node_id(), payload).await
        }
        .await;
        let reply = match bincode::serde::encode_to_vec(result, bincode::config::standard()) {
            Ok(bytes) => Frame::reply(
                frame.header.correlation_id,
                "",
                ownership::REPLY_KEY,
                bytes::Bytes::from(bytes),
            ),
            Err(e) => Frame::reply_err(
                frame.header.correlation_id,
                &frame.path,
                ErrCode::CodecError,
                &e.to_string(),
            ),
        };
        let _ = back.send(reply).await;
    }
    async fn on_directory_membership(&self, frame: Frame, back: &FrameSender) {
        use crate::roles::directory::{membership, network::NetworkDirectoryError};
        let result = async {
            self.authorize_directory_client(&frame, back, membership::PATH)?;
            let endpoint = self
                .local
                .directory_receiver()
                .ok_or(NetworkDirectoryError::Closed)?;
            let (_, payload) = frame
                .split_reply_to()
                .map_err(|e| NetworkDirectoryError::Invalid(e.to_string()))?;
            endpoint.membership_request(payload).await
        }
        .await;
        let reply = match bincode::serde::encode_to_vec(result, bincode::config::standard()) {
            Ok(bytes) => Frame::reply(
                frame.header.correlation_id,
                "",
                membership::REPLY,
                bytes.into(),
            ),
            Err(e) => Frame::reply_err(
                frame.header.correlation_id,
                &frame.path,
                ErrCode::CodecError,
                &e.to_string(),
            ),
        };
        let _ = back.send(reply).await;
    }
    async fn on_directory_request(&self, frame: Frame, back: &FrameSender) {
        use crate::roles::directory::network::{RAFT_ACK_KEY, RAFT_PATH};
        use crate::security::PeerAuthentication;
        let result = async {
            if !matches!(
                back.authentication(),
                PeerAuthentication::MutualTls | PeerAuthentication::InProcess
            ) || frame.header.hop_count != 0
            {
                return Err((
                    ErrCode::Forbidden,
                    "Raft requires a direct authenticated peer".into(),
                ));
            }
            let node = self
                .relay
                .read()
                .ok()
                .and_then(|r| r.as_ref().map(|r| r.self_node().to_owned()));
            if frame.header.frame_type != frame_type::ASK
                || node.is_none_or(|node| frame.path != format!("parrot://{node}{RAFT_PATH}"))
            {
                return Err((
                    ErrCode::ProtocolViolation,
                    "Raft requires an ASK bound to this node".into(),
                ));
            }
            let endpoint = self
                .local
                .directory_receiver()
                .ok_or((ErrCode::ActorNotFound, "no Directory owner".into()))?;
            let (_, payload) = frame
                .split_reply_to()
                .map_err(|e| (ErrCode::ProtocolViolation, e.to_string()))?;
            endpoint
                .receive(back.node_id(), payload)
                .await
                .map_err(|e| (e.code(), e.to_string()))
        }
        .await;
        let response = match result {
            Ok(()) => Frame::reply(
                frame.header.correlation_id,
                "",
                RAFT_ACK_KEY,
                bytes::Bytes::new(),
            ),
            Err((code, detail)) => {
                Frame::reply_err(frame.header.correlation_id, &frame.path, code, &detail)
            }
        };
        let _ = back.send(response).await;
    }

    async fn on_durable_request(&self, frame: Frame, back: &FrameSender) {
        use crate::durable::{DurableEnvelope, InboxError, DURABLE_RECEIPT_KEY};
        let cid = frame.header.correlation_id;
        let cleanup = Cleanup::default();
        let mut span = tracing::Span::none();
        let result = async {
            if !self.control_policy.allows_cluster(back) {
                return Err((
                    ErrCode::Forbidden,
                    "durable origin requires an authenticated connection".into(),
                ));
            }
            let envelope = DurableEnvelope::decode(frame.payload.clone())
                .map_err(|e| (ErrCode::ProtocolViolation, e))?;
            let authorized = if frame.header.hop_count == 0 {
                back.node_id() == envelope.source
            } else {
                self.durable_relays
                    .read()
                    .map(|nodes| nodes.contains(back.node_id()))
                    .unwrap_or(false)
            };
            if !authorized {
                return Err((
                    ErrCode::Forbidden,
                    "durable source/relay identity not authorized".into(),
                ));
            }
            if frame.path != envelope.target_path() {
                return Err((
                    ErrCode::ProtocolViolation,
                    "durable destination differs from bound envelope".into(),
                ));
            }
            if !self.allows_actor(&frame.path, back, Some(&envelope.source)) {
                return Err((ErrCode::Forbidden, "actor access denied".into()));
            }
            span = tracing::trace_span!(target: TARGET, "durable.ingress",
                source = %envelope.source, session = %envelope.session,
                receiver = %envelope.receiver, path = %envelope.path,
                sequence = envelope.sequence, cid);
            if self.is_remote_target(&frame.path) {
                self.try_relay_request(&frame, back, cid).await;
                return Ok(None);
            }
            let self_node = self
                .relay
                .read()
                .ok()
                .and_then(|r| r.as_ref().map(|r| r.self_node().to_owned()));
            if self_node.as_deref() != Some(envelope.receiver.as_str()) {
                return Err((
                    ErrCode::ProtocolViolation,
                    "durable receiver node identity unavailable or mismatched".into(),
                ));
            }
            let endpoint = cleanup
                .call(|| self.local.durable_receiver(&envelope.path))
                .map_err(|()| {
                    (
                        ErrCode::ProtocolViolation,
                        "durable receiver lookup panicked".into(),
                    )
                })?
                .ok_or((
                    ErrCode::ActorNotFound,
                    "no transactional receiver at this path".into(),
                ))?;
            let mut endpoint = cleanup.owned(endpoint);
            let seq = envelope.sequence;
            let timing = Phase::new(span.clone(), "ingress.receiver");
            let result = unwind::run(&cleanup, || endpoint.value().receive(envelope))
                .instrument(span.clone())
                .await;
            endpoint.retire();
            timing.finish(matches!(&result, Ok(Ok(()))) && !cleanup.failed());
            result
                .map_err(|()| {
                    (
                        ErrCode::ProtocolViolation,
                        "durable receiver invocation panicked".into(),
                    )
                })?
                .map_err(|e| {
                    let code = match &e {
                        InboxError::Capacity => ErrCode::Overloaded,
                        InboxError::Closed => ErrCode::Stopped,
                        InboxError::Invalid(_) | InboxError::Gap { .. } => {
                            ErrCode::ProtocolViolation
                        }
                        _ => ErrCode::CodecError,
                    };
                    (code, e.to_string())
                })?;
            if cleanup.failed() {
                return Err((
                    ErrCode::ProtocolViolation,
                    "durable receiver cleanup panicked".into(),
                ));
            }
            Ok(Some(seq))
        }
        .await;
        match result {
            Ok(Some(seq)) => {
                let timing = Phase::new(span.clone(), "ingress.receipt_admission");
                let result = back
                    .send(Frame::reply(
                        cid,
                        "",
                        DURABLE_RECEIPT_KEY,
                        bytes::Bytes::copy_from_slice(&seq.to_le_bytes()),
                    ))
                    .await;
                timing.finish(result.is_ok());
            }
            Ok(None) => {}
            Err((code, detail)) => {
                let _ = back
                    .send(Frame::reply_err(cid, &frame.path, code, &detail))
                    .await;
            }
        }
    }

    /// hub 转发 ASK：目标是其他节点且本节点有路由能力 → 转发 + 映射登记。
    /// 返回 Some(code) = 未转发（code 是应回源的错误码；ActorNotFound =
    /// 常规 miss 语义）；None = 已转发（等 REPLY 自动回源）。
    async fn try_relay_request(
        &self,
        frame: &Frame,
        back: &FrameSender,
        orig_cid: u64,
    ) -> Option<ErrCode> {
        // ① 非 parrot://{node}/ 路径 → 常规 ActorNotFound（不是路由问题）
        let Some(target) = target_node(&frame.path) else {
            return Some(ErrCode::ActorNotFound);
        };
        let routed = crate::ordered::route::required(frame);
        let acl_path = if routed {
            crate::ordered::route::head(&frame.path)
        } else {
            &frame.path
        };
        if !self.route_allowed(acl_path) {
            back.send_reply(Frame::reply_err(
                orig_cid,
                &frame.path,
                ErrCode::Forbidden,
                "route ACL denied target prefix",
            ));
            return Some(ErrCode::Forbidden);
        }
        // ② 路由能力未注入（非 hub 节点）或目标是本节点 → 常规 ActorNotFound
        let Some(router) = self
            .relay
            .read()
            .ok()
            .and_then(|g| g.clone())
            .filter(|r| target != r.self_node())
        else {
            return Some(ErrCode::ActorNotFound);
        };
        let next_hop = match hop_forward(frame.header.hop_count, frame.header.hop_limit) {
            Ok(next_hop) => next_hop,
            Err(_) => {
                back.send_reply(Frame::reply_err(
                    orig_cid,
                    &frame.path,
                    ErrCode::RouteUnreachable,
                    "relay hop limit exhausted",
                ));
                return Some(ErrCode::RouteUnreachable);
            }
        };
        // ③ 有路由能力但无直连 → RouteUnreachable（比 ActorNotFound 语义准）
        let Some(sender) = router.sender_for_path(target, acl_path) else {
            let _ = back
                .send(Frame::reply_err(
                    orig_cid,
                    &frame.path,
                    ErrCode::RouteUnreachable,
                    &format!("no route to {target}"),
                ))
                .await;
            return Some(ErrCode::RouteUnreachable);
        };
        if crate::ordered::requires_sender_sessions(frame) && !sender.supports_sender_sessions() {
            back.send_reply(Frame::reply_err(
                orig_cid,
                "",
                ErrCode::NotRemotable,
                "next hop does not support ordered sender sessions",
            ));
            return Some(ErrCode::NotRemotable);
        }
        if crate::ordered::requires_actor_sessions(frame) && !sender.supports_actor_sessions() {
            back.send_reply(Frame::reply_err(
                orig_cid,
                "",
                ErrCode::NotRemotable,
                crate::ordered::ACTOR_UNSUPPORTED,
            ));
            return Some(ErrCode::NotRemotable);
        }
        if routed && !sender.supports_ordered_route() {
            back.send_reply(Frame::reply_err(
                orig_cid,
                "",
                ErrCode::NotRemotable,
                crate::ordered::route::UNSUPPORTED,
            ));
            return Some(ErrCode::NotRemotable);
        }
        if frame.type_key == crate::ordered::CONTROL_KEY
            && frame
                .borrowed_ask_payload()
                .is_ok_and(|p| crate::ordered::control_operation(p) == Some(5))
            && !sender.supports_ordered_endpoint()
        {
            back.send_reply(Frame::reply_err(
                orig_cid,
                &frame.path,
                ErrCode::NotRemotable,
                "next hop does not support ordered endpoint lookup",
            ));
            return Some(ErrCode::NotRemotable);
        }
        if (frame.type_key == crate::ordered::ADMIT_KEY
            || (frame.type_key == crate::ordered::CONTROL_KEY
                && frame
                    .borrowed_ask_payload()
                    .is_ok_and(|p| crate::ordered::control_operation(p) == Some(4))))
            && !sender.supports_ordered_admission()
        {
            back.send_reply(Frame::reply_err(
                orig_cid,
                &frame.path,
                ErrCode::NotRemotable,
                "next hop does not support ordered admission",
            ));
            return Some(ErrCode::NotRemotable);
        }
        if frame.header.flags & crate::frame::flags::TELL_ACK != 0
            && sender.peer_capabilities() & crate::handshake::caps::TELL_COMPLETION == 0
        {
            back.send_reply(Frame::reply_err(
                orig_cid,
                &frame.path,
                ErrCode::ProtocolViolation,
                "next hop does not support completion TELL",
            ));
            return Some(ErrCode::ProtocolViolation);
        }
        if frame.type_key == crate::ordered::CONTROL_KEY && !sender.supports_ordered_tell() {
            back.send_reply(Frame::reply_err(
                orig_cid,
                &frame.path,
                ErrCode::NotRemotable,
                "next hop does not support ordered TELL sessions",
            ));
            return Some(ErrCode::NotRemotable);
        }
        if frame.type_key == crate::durable::DURABLE_KEY
            && sender.peer_capabilities() & crate::handshake::caps::DURABLE_DELIVERY == 0
        {
            back.send_reply(Frame::reply_err(
                orig_cid,
                &frame.path,
                ErrCode::ProtocolViolation,
                "next hop does not support durable delivery",
            ));
            return Some(ErrCode::ProtocolViolation);
        }
        // 转发：新 cid + hop_count+1（防环；≥hop_limit 由对端 Frame 校验拒收）
        let forward_cid = router.next_cid();
        let mut fwd = frame.clone();
        fwd.header.correlation_id = forward_cid;
        fwd.header.hop_count = next_hop;
        let origin = Self::business_source(frame, back);
        fwd.forward_actor_origin(if sender.send_actor_origin {
            origin
        } else {
            None
        });
        let traced = if fwd.type_key == crate::ordered::CONTROL_KEY {
            Ok(fwd)
        } else {
            sender.trace_request(fwd)
        };
        let fwd = match traced {
            Ok(frame) => frame,
            Err(error) => {
                back.send_reply(Frame::reply_err(
                    orig_cid,
                    &frame.path,
                    ErrCode::ProtocolViolation,
                    &error.to_string(),
                ));
                return Some(ErrCode::ProtocolViolation);
            }
        };
        // Reserve before registering, then publish without an intervening await:
        // fast replies and cancellation cannot race map insertion.
        let permit = match tokio::time::timeout(self.relay_table.ttl, sender.reserve(&fwd)).await {
            Ok(Ok(permit)) => permit,
            Ok(Err(error @ crate::error::RemoteError::OutboundFull)) => {
                back.send_reply(Frame::reply_err(
                    orig_cid,
                    &frame.path,
                    ErrCode::Overloaded,
                    &error.to_string(),
                ));
                return Some(ErrCode::Overloaded);
            }
            Ok(Err(crate::error::RemoteError::Frame(error))) => {
                let code = error.to_errcode();
                back.send_reply(Frame::reply_err(
                    orig_cid,
                    &frame.path,
                    code,
                    &error.to_string(),
                ));
                return Some(code);
            }
            _ => {
                back.send_reply(Frame::reply_err(
                    orig_cid,
                    &frame.path,
                    ErrCode::ConnectionLost,
                    "relay unavailable",
                ));
                return Some(ErrCode::ConnectionLost);
            }
        };
        if !self.relay_table.insert_for(
            forward_cid,
            orig_cid,
            back,
            &sender,
            budget_source(origin, back),
        ) {
            let code = if self.relay_table.closed.load(Ordering::Acquire) {
                ErrCode::Stopped
            } else if sender.is_closed() || back.is_closed() {
                ErrCode::ConnectionLost
            } else {
                ErrCode::Overloaded
            };
            back.send_reply(Frame::reply_err(
                orig_cid,
                &frame.path,
                code,
                "relay admission unavailable",
            ));
            return Some(code);
        }
        permit.send(fwd);
        if frame.header.frame_type == frame_type::TELL {
            RELAYED_TELL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        } else {
            RELAYED_ASK.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        // 方案 A：目标可直拨 → 向源注入 ROUTE_HINT（源学直连，后续帧不再
        // 经 hub——try_send 队列满仅丢弃 hint，学习退化为继续中转，无害）
        if let Some(addr) = router.dial_addr_of(target) {
            if let Ok(hint) = Frame::try_route_hint(target, &addr) {
                back.send_frame(hint);
            }
        }
        tracing::debug!(%target, forward_cid, orig_cid, "relayed ask");
        None
    }

    /// REPLY 回源：先查转发映射（本节点作为 hub 中转的回程），命中则
    /// 还原 orig_cid 送回源连接；未命中走本地回调表（本节点发起的 ask）。
    fn relay_reply(&self, frame: &Frame, source: &FrameSender) -> bool {
        let cid = frame.header.correlation_id;
        match self.relay_table.take_from(cid, source) {
            RelayReply::Missing => false,
            RelayReply::WrongSource => true,
            RelayReply::Matched {
                original_cid,
                back,
                expired,
            } => {
                if expired {
                    back.send_reply(Frame::reply_err(
                        original_cid,
                        "",
                        ErrCode::Timeout,
                        "relay expired",
                    ));
                } else {
                    let mut out = frame.clone();
                    out.header.correlation_id = original_cid;
                    if out.header.frame_type == frame_type::REPLY
                        && out.type_key == crate::ordered::RECEIPT_KEY
                        && !back.supports_ordered_recovery()
                    {
                        if let Ok(mut receipt) = crate::ordered::Receipt::decode(&out.payload) {
                            receipt.epoch = None;
                            out.payload = receipt.encode();
                        }
                    }
                    back.send_reply(out);
                }
                tracing::debug!(cid, original_cid, expired, "relayed reply finalized");
                true
            }
        }
    }

    /// ROUTE_HINT 学习（方案 A）：hub 背书的直连地址入缓存；地址变化
    /// （节点重启换端口）覆盖旧值。拨号由 system 侧 watcher 异步执行。
    async fn on_route_hint(&self, node: &str, addr: &str, _back: &FrameSender) {
        if parrot_config::endpoint::validate_node_id(node).is_err()
            || addr
                .parse::<std::net::SocketAddr>()
                .ok()
                .filter(|address| address.port() != 0)
                .is_none()
        {
            tracing::warn!(%node, %addr, "route hint has invalid node or socket address");
            return;
        }
        let changed = {
            let mut g = self.learned.lock().unwrap();
            let changed = g.get(node).map(|a| a != addr).unwrap_or(true);
            if changed {
                let replacing_bytes = g
                    .get(node)
                    .map(|old| old.len().saturating_add(node.len()))
                    .unwrap_or(0);
                let retained_bytes = g
                    .iter()
                    .map(|(known_node, known_addr)| {
                        known_node.len().saturating_add(known_addr.len())
                    })
                    .sum::<usize>()
                    .saturating_sub(replacing_bytes);
                let new_bytes = retained_bytes
                    .saturating_add(node.len())
                    .saturating_add(addr.len());
                if (!g.contains_key(node) && g.len() >= ROUTE_HINT_MAX_ENTRIES)
                    || new_bytes > ROUTE_HINT_MAX_BYTES
                {
                    tracing::warn!(
                        %node,
                        %addr,
                        entries = g.len(),
                        bytes = new_bytes,
                        "route hint cache budget exceeded"
                    );
                    return;
                }
                g.insert(node.to_string(), addr.to_string());
            }
            changed
        };
        if changed {
            tracing::info!(%node, %addr, "learned direct route (hub-endorsed)");
            // 通知 dial watcher（system.rs——同地址已在拨/已连则忽略）
            if let Some(router) = self.relay.read().ok().and_then(|g| g.clone()) {
                router.on_hint(node, addr);
            }
        }
    }

    /// TELL 入站：端到端重排网关。
    ///
    /// 三类路径：
    /// 1. **终点是本节点的直连 seq 帧**：per-from 重排任务——seq 流来自
    ///    唯一源（直连对端），流身份成立，可安全重排
    /// 2. **中转帧**（目标节点非本节点或 hop_count > 0）：线上缺原始
    ///    发送方标识，多源 seq 不可按 hub 身份合并 → bypass 直转
    /// 3. **seq==0 帧**：旧实现/异构网关 → bypass 直投（兼容语义）
    ///
    /// 重排任务冷启动：首帧 seq=N>1（切换后直连新流）→ 缓冲等 250ms——
    /// 超时放行 N。Wire 1.0 未带原始发送方/会话标识，当前不能保证
    /// hub/直连切换的端到端 FIFO；等待窗口不能替代此保证。
    /// 协商接收窗口的直连 TELL 在实际投递退出后归还额度；等待期间连接可继续处理心跳及 ASK。
    async fn on_tell(self: &Arc<Self>, mut frame: Frame, back: &FrameSender, from_node: &str) {
        let credit = if frame.header.flags & crate::frame::flags::TELL_WINDOW != 0 {
            let Some(window) = &back.tell_window else {
                back.close();
                return;
            };
            let Ok(body) = frame.validate_size(back.max_frame_len()) else {
                back.close();
                return;
            };
            if self.is_remote_target(&frame.path) {
                back.close();
                return;
            }
            let Some(credit) = window.accept(body + 4) else {
                back.close();
                return;
            };
            frame.header.flags &= !crate::frame::flags::TELL_WINDOW;
            Some((credit, body + 4))
        } else {
            None
        };
        // Instance calls require a correlated terminal result. Ordinary TELL
        // may otherwise enter the reorder, alias or relay paths.
        if matches!(
            frame.type_key.as_str(),
            crate::component_instance::KEY
                | receipts::TRACKED
                | receipts::QUERY
                | crate::mirror_control::target::KEY
        ) {
            DEAD_TELL_DROPPED.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if self.reorder_closed.load(Ordering::Acquire) {
            DEAD_TELL_DROPPED.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if frame.type_key == crate::ordered::DATA_KEY {
            self.on_ordered_tell(frame, back).await;
            return;
        }
        let source = Self::business_source(&frame, back);
        if !self.allows_actor(&frame.path, back, source) {
            DEAD_TELL_DROPPED.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let seq = frame.header.seq;
        let self_node = self
            .relay
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(|r| r.self_node().to_string()));
        // 终点判定：无 relay（非路由节点）→ 本地路径直投；有 relay →
        // 目标节点 == 本节点才重排（中转帧 bypass）
        let destined_here = match &self_node {
            None => true,
            Some(me) => target_node(&frame.path).map(|t| t == me).unwrap_or(true),
        };
        if seq == crate::frame::SEQ_NONE || !destined_here || frame.header.hop_count > 0 {
            self.tell_deliver_or_relay(frame, back).await;
            return;
        }
        // An idle worker may retire between sender acquisition and enqueue.
        // Retry through the registered worker, never bypass FIFO via direct delivery.
        let authenticated = source == Some(from_node);
        let pending = if let Some((credit, bytes)) = credit {
            let permit = tokio::select! {
                biased;
                _ = self.reorder_cancel.cancelled() => return,
                permit = self.reorder_budget.wait_frame(bytes as usize) => permit,
            };
            permit.map(|permit| ReorderPending {
                frame,
                permit,
                credit: Some(credit),
                direct_source: authenticated,
            })
        } else {
            self.charge_reorder(frame).map(|mut pending| {
                pending.direct_source = authenticated;
                pending
            })
        };
        let Some(mut pending) = pending else {
            self.reject_reorder(back, None);
            return;
        };
        loop {
            let Some(tx) = self.reorder_tx_of(from_node) else {
                self.reject_reorder(back, None);
                return;
            };
            tokio::select! {
                biased;
                _ = self.reorder_cancel.cancelled() => {
                    DEAD_TELL_DROPPED.fetch_add(1, Ordering::Relaxed);
                    return;
                },
                result = tx.send(pending) => match result {
                    Ok(()) => return,
                    Err(error) => pending = error.0,
                },
            }
        }
    }

    fn charge_reorder(&self, frame: Frame) -> Option<ReorderPending> {
        let bytes = frame.validate_size(crate::frame::MAX_FRAME_LEN).ok()? as usize + 4;
        let permit = self.reorder_budget.frame(bytes)?;
        Some(ReorderPending {
            frame,
            permit,
            credit: None,
            direct_source: false,
        })
    }

    fn reject_reorder(&self, back: &FrameSender, reply: Option<Frame>) {
        DEAD_TELL_DROPPED.fetch_add(1, Ordering::Relaxed);
        let open = !self.reorder_closed.load(Ordering::Acquire);
        if open {
            REORDER_REJECTED.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(reply) = reply {
            back.send_reply(reply);
        } else if open {
            back.close();
        }
    }

    /// Register at most one worker per source, atomically with the close fence.
    fn reorder_tx_of(
        self: &Arc<Self>,
        from: &str,
    ) -> Option<tokio::sync::mpsc::Sender<ReorderPending>> {
        let mut map = self.reorder_tx.lock().unwrap();
        if self.reorder_closed.load(Ordering::Acquire) {
            return None;
        }
        if let Some(tx) = map.get(from).filter(|tx| !tx.is_closed()) {
            return Some(tx.clone());
        }
        let stream = self.reorder_budget.stream()?;
        let (tx, rx) = tokio::sync::mpsc::channel::<ReorderPending>(256);
        let registration = ReorderRegistration {
            map: Arc::downgrade(&self.reorder_tx),
            source: from.to_owned(),
            sender: tx.downgrade(),
            _stream: stream,
        };
        let this = Arc::downgrade(self);
        let cancel = self.reorder_cancel.clone();
        map.insert(from.to_owned(), tx.clone());
        self.reorder_tasks.spawn(async move {
            let _registration = registration;
            Ingress::reorder_loop(this, &_registration, rx, cancel, None).await;
        });
        Some(tx)
    }

    /// Forward distance in the ordered sequence space; zero is an unordered sentinel.
    fn sequence_distance(expected: u64, sequence: u64) -> u64 {
        if sequence >= expected {
            sequence - expected
        } else if expected > u64::from(u32::MAX) {
            u64::MAX
        } else {
            u64::from(u32::MAX) - expected + sequence
        }
    }

    fn late_sequence(expected: u64, sequence: u64) -> bool {
        if expected.max(sequence) > u64::from(u32::MAX) {
            sequence < expected
        } else {
            Self::sequence_distance(expected, sequence) > u64::from(u32::MAX / 2)
        }
    }

    fn next_sequence(sequence: u64) -> u64 {
        if sequence == u64::from(u32::MAX) {
            1
        } else {
            sequence + 1
        }
    }

    /// per 源节点重排循环：expected/BTreeMap 状态机 + 缺口期限冲刷。
    ///
    /// 冷启动缺口（expected=1，首帧 seq=N>1）与运行中缺口共用同一条
    /// 250ms 超时路径：超时放行最小 seq（跳缺口），expected 跳至其+1；
    /// 缓冲余帧若与放行帧连续则一并投递。丢帧绝不永久阻塞。
    ///
    /// Idle workers retire only when no dispatcher holds a sender and no frame
    /// is queued. Cancellation also interrupts awaited local lookup/delivery.
    async fn reorder_loop(
        weak_ing: std::sync::Weak<Ingress>,
        registration: &ReorderRegistration,
        mut rx: tokio::sync::mpsc::Receiver<ReorderPending>,
        cancel: tokio_util::sync::CancellationToken,
        initial_expected: Option<u32>,
    ) {
        let from = &registration.source;
        let mut buf: std::collections::BTreeMap<u64, ReorderPending> = Default::default();
        let mut established = initial_expected.is_some();
        let mut expected = u64::from(initial_expected.unwrap_or(1));
        let mut newest = expected;
        // 旋钮启动时快照（任务生命周期内固定——避免运行中改配置引发
        // expected 语义漂移；下个任务自然用新值）
        let (idle_gap, buffer_cap) = weak_ing
            .upgrade()
            .map(|this| {
                (
                    *this
                        .reorder_gap_timeout
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()),
                    *this
                        .reorder_buffer_cap
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()),
                )
            })
            .unwrap_or((std::time::Duration::from_millis(250), 1024));
        let idle_gc = tokio::time::Duration::from_secs(30);
        let mut gap_deadline = tokio::time::Instant::now() + idle_gap;
        let work = async {
            loop {
                let f = tokio::select! {
                    biased;
                    _ = tokio::time::sleep_until(gap_deadline), if !buf.is_empty() => {
                        // Numeric key order does not represent serial order across wrap.
                        let min_seq = *buf.keys().min_by_key(|seq| Self::sequence_distance(expected, **seq)).unwrap();
                        let f = buf.remove(&min_seq).unwrap();
                        established = true;
                        REORDER_GAP_FLUSHED.fetch_add(1, Ordering::Relaxed);
                        tracing::warn!(
                            from = %from, expected, got = min_seq,
                            "reorder gap timeout: released buffered TELL (missing frame presumed lost)"
                        );
                        expected = Self::next_sequence(min_seq);
                        // 连续后继一并放行
                        let mut chain = vec![f];
                        while let Some(frame) = buf.remove(&expected) {
                            chain.push(frame);
                            expected = Self::next_sequence(expected);
                        }
                        if let Some(this) = weak_ing.upgrade() {
                            for fr in chain {
                                this.deliver_reordered(fr, from).await;
                            }
                        } else {
                            REORDER_DROPPED_ON_SHUTDOWN
                                .fetch_add(chain.len() as u64, Ordering::Relaxed);
                        }
                        gap_deadline = tokio::time::Instant::now() + idle_gap;
                        continue;
                    },
                    f = rx.recv() => match f {
                        Some(f) => f,
                        None => return,
                    },
                    _ = tokio::time::sleep(idle_gc), if buf.is_empty() => {
                        // A sender clone may have been handed to a concurrent
                        // dispatcher. It and any queued frames must survive idle GC.
                        let Some(map) = registration.map.upgrade() else { return; };
                        let mut map = map.lock().unwrap();
                        let idle = map.get(from).is_some_and(|tx| tx.strong_count() == 1 && rx.is_empty());
                        if !idle { continue; }
                        rx.close();
                        map.remove(from);
                        drop(map);
                        REORDER_TASK_RECYCLED.fetch_add(1, Ordering::Relaxed);
                        tracing::debug!(from = %from, idle_secs = 30, "reorder task recycled (idle)");
                        return;
                    }
                };
                let previous_expected = expected;
                let had_gap = !buf.is_empty();
                let seq = if f.frame.header.flags & crate::frame::flags::DIRECT_SERIAL != 0 {
                    f.frame.header.correlation_id
                } else {
                    u64::from(f.frame.header.seq)
                };
                if !established {
                    // An idle worker forgets its cursor. Until the first delivery,
                    // keep the observed serial interval within one half-range.
                    if !had_gap {
                        expected = seq;
                        newest = seq;
                    } else {
                        let distance = Self::sequence_distance(expected, seq);
                        if Self::late_sequence(expected, seq) {
                            if !Self::late_sequence(seq, newest) {
                                expected = seq;
                            }
                        } else if distance > Self::sequence_distance(expected, newest) {
                            newest = seq;
                        }
                    }
                }
                if seq == expected && (established || seq == 1) {
                    established = true;
                    if let Some(this) = weak_ing.upgrade() {
                        this.deliver_reordered(f, from).await;
                    }
                    expected = Self::next_sequence(expected);
                    // drain 连续后继
                    while let Some(fr) = buf.remove(&expected) {
                        if let Some(this) = weak_ing.upgrade() {
                            this.deliver_reordered(fr, from).await;
                        }
                        expected = Self::next_sequence(expected);
                    }
                } else if Self::late_sequence(expected, seq) {
                    // seq "小于" expected（回绕安全比较）→ 迟到帧，丢弃
                    LATE_TELL_DROPPED.fetch_add(1, Ordering::Relaxed);
                    tracing::debug!(from = %from, seq, expected, "late TELL dropped (gap already flushed)");
                } else {
                    // Keep the first accepted content for a sequence. A later
                    // duplicate must not overwrite buffered business data.
                    if let std::collections::btree_map::Entry::Vacant(entry) = buf.entry(seq) {
                        entry.insert(f);
                        REORDER_BUFFERED.fetch_add(1, Ordering::Relaxed);
                    }
                    if buf.len() > buffer_cap {
                        // 防打爆上限：放行最小 seq（跳缺口）
                        let min_seq = *buf
                            .keys()
                            .min_by_key(|seq| Self::sequence_distance(expected, **seq))
                            .unwrap();
                        let f = buf.remove(&min_seq).unwrap();
                        established = true;
                        REORDER_GAP_FLUSHED.fetch_add(1, Ordering::Relaxed);
                        tracing::warn!(
                            from = %from, expected, got = min_seq, buffered = buf.len(),
                            "reorder buffer overflow cap: released min seq"
                        );
                        expected = Self::next_sequence(min_seq);
                        if let Some(this) = weak_ing.upgrade() {
                            this.deliver_reordered(f, from).await;
                        }
                        while let Some(fr) = buf.remove(&expected) {
                            if let Some(this) = weak_ing.upgrade() {
                                this.deliver_reordered(fr, from).await;
                            }
                            expected = Self::next_sequence(expected);
                        }
                    }
                }
                if !buf.is_empty() && (!had_gap || (established && expected != previous_expected)) {
                    gap_deadline = tokio::time::Instant::now() + idle_gap;
                }
            }
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {},
            _ = work => {},
        }
        REORDER_DROPPED_ON_SHUTDOWN.fetch_add((buf.len() + rx.len()) as u64, Ordering::Relaxed);
    }

    /// TELL 实际投递（本地命中 / hub 中转 / 死信）——原 on_tell 主体。
    async fn deliver_reordered(&self, pending: ReorderPending, source: &str) {
        let ReorderPending {
            mut frame,
            permit,
            direct_source,
            credit,
        } = pending;
        if frame.header.flags & crate::frame::flags::DIRECT_SERIAL != 0 {
            frame.header.flags &= !crate::frame::flags::DIRECT_SERIAL;
            frame.header.seq = crate::frame::SEQ_NONE;
            frame.header.correlation_id = 0;
        }
        self.tell_from(
            frame,
            &FrameSender::detached(),
            direct_source.then_some(source),
        )
        .await;
        drop(permit);
        drop(credit);
    }

    async fn tell_deliver_or_relay(&self, frame: Frame, back: &FrameSender) {
        self.tell_from(frame, back, None).await;
    }

    async fn tell_from(&self, frame: Frame, back: &FrameSender, queued_source: Option<&str>) {
        tokio::select! {
            biased;
            _ = self.reorder_cancel.cancelled() => {},
            _ = async {
                let cleanup = Cleanup::default();
                if unwind::run(&cleanup, || Box::pin(self.tell_deliver_open(frame, back, queued_source))).await.is_err() {
                    DEAD_TELL_DROPPED.fetch_add(1, Ordering::Relaxed);
                }
            } => {},
        }
    }

    async fn tell_deliver_open(
        &self,
        mut frame: Frame,
        back: &FrameSender,
        queued_source: Option<&str>,
    ) {
        let Ok(context) = self.request_context(&mut frame) else {
            back.close();
            return;
        };
        parrot_api::trace::scope(
            context,
            self.tell_deliver_scoped(frame, back, true, None, queued_source),
        )
        .await;
    }

    async fn tell_deliver_scoped(
        &self,
        mut frame: Frame,
        back: &FrameSender,
        forward: bool,
        pinned: Option<ordered::PinnedActor>,
        queued_source: Option<&str>,
    ) {
        let source_mirror = self.prepare_application(&mut frame, forward);
        if self.is_remote_target(&frame.path) {
            if !self.try_relay_tell(&frame, back, queued_source) {
                DEAD_TELL_DROPPED.fetch_add(1, Ordering::Relaxed);
            }
            return;
        }
        let cleanup = Cleanup::default();
        let pinned = self
            .pin_mirror_source(source_mirror.as_ref(), &frame, pinned, &cleanup)
            .await;
        frame.forward_actor_origin(None);
        let decoded = match cleanup
            .call(|| CodecRegistry::global().decode_incoming(&frame.type_key, &frame.payload))
        {
            Ok(Ok(message)) => message,
            outcome => {
                let code = match outcome {
                    Ok(Err(code)) => code,
                    _ => ErrCode::ProtocolViolation,
                };
                let _ = cleanup.call(|| tracing::debug!(
                    type_key = %frame.type_key, path = %frame.path, code = code.name(),
                    payload_len = frame.payload.len(), "TELL decode failed → dead letter (codec registry drift?)"
                ));
                DEAD_TELL_DROPPED.fetch_add(1, Ordering::Relaxed);
                return;
            }
        };
        let mut decoded = cleanup.owned(decoded);
        let mut failed = false;
        let target = match pinned {
            Some(mut target) => target.take(),
            None => unwind::run(&cleanup, || self.local.lookup(local_path(&frame.path))).await,
        };
        match target {
            Ok(Some(target)) => {
                let mut target = cleanup.owned(target);
                let result = if cleanup.failed() {
                    Err(())
                } else {
                    unwind::run(&cleanup, || {
                        if frame.header.flags & crate::frame::flags::URGENT != 0 {
                            target.value().deliver_with_options(
                                decoded.take(),
                                parrot_api::message::MessageOptions {
                                    priority: parrot_api::message::MessagePriority::HIGH,
                                    ..Default::default()
                                },
                            )
                        } else {
                            target.value().deliver(decoded.take())
                        }
                    })
                    .await
                };
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        failed = true;
                        let mut error = cleanup.owned(error);
                        let _ = cleanup.call(|| tracing::debug!(path = %frame.path, error = %error.value(), "TELL admission rejected"));
                        error.retire();
                    }
                    Err(()) => failed = true,
                }
                target.retire();
            }
            Ok(None) => {
                decoded.retire();
                failed = cleanup.failed()
                    || !forward
                    || !self.try_relay_tell(&frame, back, queued_source);
            }
            Err(()) => failed = true,
        }
        decoded.retire();
        if failed || cleanup.failed() {
            DEAD_TELL_DROPPED.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// hub 转发 TELL（无回程语义——转发成功即完事）。
    fn try_relay_tell(
        &self,
        frame: &Frame,
        back: &FrameSender,
        queued_source: Option<&str>,
    ) -> bool {
        let Ok(next_hop) = hop_forward(frame.header.hop_count, frame.header.hop_limit) else {
            return false;
        };
        let Some(target) = target_node(&frame.path) else {
            tracing::debug!(
                path = %frame.path,
                "TELL relay skipped: path not parrot:// node-addressed"
            );
            return false;
        };
        if !self.route_allowed(&frame.path) {
            tracing::debug!(target = %target, "TELL relay denied by route ACL");
            return false;
        }
        let Ok(g) = self.relay.read() else {
            return false;
        };
        let Some(router) = g.as_ref() else {
            return false;
        };
        if target == router.self_node() {
            return false;
        }
        let sender = if frame.header.frame_type == frame_type::TELL {
            router.sender_for_path(target, &frame.path)
        } else {
            router.sender_of(target)
        };
        let Some(sender) = sender else {
            return false;
        };
        let mut fwd = frame.clone();
        fwd.header.hop_count = next_hop;
        let source = sender
            .send_actor_origin
            .then(|| queued_source.or_else(|| Self::business_source(frame, back)))
            .flatten();
        fwd.forward_actor_origin(source);
        let Ok(fwd) = sender.trace_request(fwd) else {
            return false;
        };
        if sender.send_frame_sync(fwd).is_err() {
            return false;
        }
        RELAYED_TELL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // 方案 A：同 ask——向源注入直连 hint
        if let Some(addr) = router.dial_addr_of(target) {
            if let Ok(hint) = Frame::try_route_hint(target, &addr) {
                back.send_frame(hint);
            }
        }
        tracing::debug!(%target, "relayed tell");
        true
    }

    async fn on_stop(&self, mut frame: Frame) {
        let cleanup = Cleanup::default();
        let _ = unwind::run(&cleanup, || {
            Box::pin(async {
                self.resolve_application_path(&mut frame);
                if self.is_remote_target(&frame.path) {
                    self.try_relay_tell(&frame, &FrameSender::detached(), None);
                    return;
                }
                if let Ok(Some(target)) =
                    unwind::run(&cleanup, || self.local.lookup(local_path(&frame.path))).await
                {
                    let mut target = cleanup.owned(target);
                    if !cleanup.failed() {
                        if let Ok(result) = unwind::run(&cleanup, || target.value().stop()).await {
                            cleanup.dispose(result);
                        }
                    }
                    target.retire();
                }
            })
        })
        .await;
    }

    pub(crate) fn connection_closed(&self, connection: &FrameSender) {
        self.callbacks
            .fail_connection(connection, ErrCode::ConnectionLost, "connection lost");
        let mut pending = self.resolve_pending.lock().unwrap();
        let ids: Vec<u64> = pending
            .iter()
            .filter_map(|(cid, slot)| slot.connection.same_connection(connection).then_some(*cid))
            .collect();
        let retired: Vec<_> = ids
            .into_iter()
            .filter_map(|cid| pending.remove(&cid))
            .collect();
        drop(pending);
        for slot in retired {
            slot.notify(Some(ReplyPayload::Err(
                ErrCode::ConnectionLost,
                "connection lost".into(),
            )));
        }
        for (cid, back) in self.relay_table.fail_connection(connection) {
            back.send_reply(Frame::reply_err(
                cid,
                "",
                ErrCode::ConnectionLost,
                "relay connection lost",
            ));
        }
    }

    fn on_reply(&self, frame: Frame, source: &FrameSender) {
        // hub 中转回程优先（本节点转发的 ask 的 REPLY——还原 cid 回源）
        if self.relay_reply(&frame, source) {
            return;
        }
        let cid = frame.header.correlation_id;
        match frame.header.frame_type {
            frame_type::REPLY => {
                if !self.callbacks.complete_from(
                    cid,
                    ReplyPayload::Ok(frame.payload.clone(), frame.type_key.clone()),
                    source,
                ) {
                    // 边界观测：无主 REPLY 常见于①ask 已超时回收 ②重复
                    // REPLY ③cid 漂移（hub 转发表错乱）。带 cid 便于对账。
                    tracing::debug!(
                        cid, type_key = %frame.type_key,
                        "REPLY completed no pending callback (timeout raced? duplicate?)"
                    );
                }
            }
            _ => {
                let (code, detail) = decode_err_payload(&frame.payload)
                    .unwrap_or((ErrCode::ProtocolViolation, "<undecodable>".into()));
                if self.fail_resolve(cid, source, code, &detail) {
                    return;
                }
                let hook = self.sys_event.read().unwrap().clone();
                if let Some(hook) = hook {
                    let cleanup = Cleanup::default();
                    let _close = cleanup.close_on_failure(source);
                    let mut hook = cleanup.owned(hook);
                    let consumed =
                        cleanup.call(|| hook.value().on_reply_error(cid, code, &detail, source));
                    hook.retire();
                    // An uncertain or consuming hook must not accidentally
                    // complete an ordinary actor callback with the same CID.
                    if cleanup.failed() || consumed != Ok(false) {
                        return;
                    }
                }
                if !self.callbacks.complete_from(
                    cid,
                    ReplyPayload::Err(code, detail.clone()),
                    source,
                ) {
                    tracing::debug!(
                        cid, code = code.name(), %detail,
                        "REPLY_ERR completed no pending callback (timeout raced? duplicate?)"
                    );
                }
            }
        }
    }
}

/// 断连清理钩子（RemoteActorSystem 注入 ConnectionTask）：
/// Only callbacks bound to the closed connection fail; supplied statuses must
/// belong exclusively to that connection.
pub fn make_on_disconnect(
    callbacks: Arc<CallbackRegistry>,
    statuses: Vec<Arc<crate::node::NodeStatus>>,
) -> crate::transport::OnDisconnect {
    Arc::new(move |connection: &FrameSender| {
        let node_id = connection.node_id();
        let n = callbacks.fail_connection(connection, ErrCode::ConnectionLost, "connection lost");
        if n > 0 {
            tracing::debug!(node = %node_id, pending = n, "callbacks failed on disconnect");
        }
        for st in &statuses {
            st.set(NodeState::Disconnected);
        }
    })
}

/// 测试消息（ingress 单测注册——全局 CodecRegistry 走 inventory）。
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TestAsk(pub u64);
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TestReply(pub u64);

#[cfg(test)]
parrot_api::message::inventory::submit! {
    parrot_api::message::CodecRegistration {
        type_key: "bin:parrot_remote::TestAsk#v1",
        type_id: std::any::TypeId::of::<TestAsk>(),
        encode: |msg: &parrot_api::types::BoxedMessage| {
            let m = msg.downcast_ref::<TestAsk>().ok_or("downcast TestAsk")?;
            parrot_api::message::serde_remote_serialize(&m)
        },
        decode: |b: &[u8]| {
            let v: TestAsk = parrot_api::message::serde_remote_deserialize(b)?;
            Ok(Box::new(v) as parrot_api::types::BoxedMessage)
        },
    }
}

#[cfg(test)]
parrot_api::message::inventory::submit! {
    parrot_api::message::CodecRegistration {
        type_key: "bin:parrot_remote::TestReply#v1",
        type_id: std::any::TypeId::of::<TestReply>(),
        encode: |msg: &parrot_api::types::BoxedMessage| {
            let m = msg.downcast_ref::<TestReply>().ok_or("downcast TestReply")?;
            parrot_api::message::serde_remote_serialize(&m)
        },
        decode: |b: &[u8]| {
            let v: TestReply = parrot_api::message::serde_remote_deserialize(b)?;
            Ok(Box::new(v) as parrot_api::types::BoxedMessage)
        },
    }
}

#[cfg(test)]
mod tests {
    mod shared_budget_tcp;

    use super::*;
    use crate::registry::CallbackRegistry;
    use async_trait::async_trait;
    use bytes::Bytes;
    use parrot_api::address::ActorRef;
    use parrot_api::types::{ActorResult, BoxedActorRef, BoxedFuture, BoxedMessage};
    use std::any::Any;
    use std::time::Duration;

    fn reorder_at(
        ingress: &Arc<Ingress>,
        expected: u32,
    ) -> tokio::sync::mpsc::Sender<ReorderPending> {
        let (sender, receiver) = tokio::sync::mpsc::channel(256);
        let registration = ReorderRegistration {
            map: Arc::downgrade(&ingress.reorder_tx),
            source: "wrap-source".into(),
            sender: sender.downgrade(),
            _stream: ingress.reorder_budget.stream().unwrap(),
        };
        ingress
            .reorder_tx
            .lock()
            .unwrap()
            .insert("wrap-source".into(), sender.clone());
        let weak = Arc::downgrade(ingress);
        let cancel = ingress.reorder_cancel.clone();
        ingress.reorder_tasks.spawn(async move {
            let _registration = registration;
            Ingress::reorder_loop(weak, &_registration, receiver, cancel, Some(expected)).await;
        });
        sender
    }

    async fn reorder_queue_consumed(sender: &tokio::sync::mpsc::Sender<ReorderPending>) {
        for _ in 0..1000 {
            if sender.capacity() == sender.max_capacity() {
                tokio::task::yield_now().await;
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("reorder worker did not consume admitted frames");
    }

    #[tokio::test(start_paused = true)]
    async fn wide_direct_preserves_buffered_legacy_work_and_rejects_late_duplicates() {
        let (ingress, sink) = recording_ingress();
        let mut back = FrameSender::anon(tokio::sync::mpsc::channel(8).0);
        back.direct_serial = true;
        let wide = |value, serial| {
            let mut frame = seq_tell(value, 1);
            frame.header.flags |= crate::frame::flags::DIRECT_SERIAL;
            frame.header.correlation_id = serial;
            frame
        };
        let base = u64::from(u32::MAX) + 1;
        for frame in [
            seq_tell(1, 1),
            seq_tell(3, 3),
            wide(5, base + 1),
            wide(4, base),
            wide(99, base),
            seq_tell(2, 2),
        ] {
            ingress.dispatch(frame, &back, "peer").await;
        }
        tokio::time::sleep(Duration::from_millis(251)).await;
        assert_eq!(*sink.lock().unwrap(), [1, 2, 3, 4, 5]);
        for frame in [seq_tell(99, 4), wide(99, base), wide(6, base + 2)] {
            ingress.dispatch(frame, &back, "peer").await;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert_eq!(*sink.lock().unwrap(), [1, 2, 3, 4, 5, 6]);
        let old = FrameSender::anon(tokio::sync::mpsc::channel(4).0);
        ingress.dispatch(wide(99, base + 3), &old, "peer").await;
        assert!(old.is_closed());
        assert_eq!(sink.lock().unwrap().len(), 6);
        ingress.close();
        ingress.wait_closed().await;
    }

    #[tokio::test(start_paused = true)]
    async fn cold_direct_stream_recovers_upper_half_after_idle_retirement() {
        let (ingress, sink) = recording_ingress();
        let back = FrameSender::anon(tokio::sync::mpsc::channel(4).0);
        let seq = 0x8000_0001;
        for (first, base) in [(seq, 10), (seq + 3, 20)] {
            ingress
                .dispatch(seq_tell(base + 1, first + 1), &back, "peer")
                .await;
            ingress
                .dispatch(seq_tell(base + 2, first + 1), &back, "peer")
                .await;
            ingress.dispatch(seq_tell(base, first), &back, "peer").await;
            tokio::time::sleep(Duration::from_millis(251)).await;
            ingress.dispatch(seq_tell(99, first), &back, "peer").await;
            ingress
                .dispatch(seq_tell(base + 2, first + 2), &back, "peer")
                .await;
            tokio::time::sleep(Duration::from_secs(31)).await;
            assert!(!ingress.reorder_tx.lock().unwrap().contains_key("peer"));
            assert_eq!(sink.lock().unwrap().last(), Some(&((base + 2) as u8)));
        }
        assert_eq!(*sink.lock().unwrap(), [10, 11, 12, 20, 21, 22]);
        ingress.close();
        ingress.wait_closed().await;
    }

    #[tokio::test(start_paused = true)]
    async fn cold_direct_wrap_uses_original_gap_deadline_and_preserves_first_payload() {
        let (ingress, sink) = recording_ingress();
        let back = FrameSender::anon(tokio::sync::mpsc::channel(4).0);
        for (value, seq, delay) in [
            (11, u32::MAX, 100),
            (12, 1, 100),
            (10, u32::MAX - 1, 20),
            (99, u32::MAX, 20),
        ] {
            ingress.dispatch(seq_tell(value, seq), &back, "peer").await;
            tokio::time::sleep(Duration::from_millis(delay)).await;
            assert!(sink.lock().unwrap().is_empty());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(*sink.lock().unwrap(), [10, 11, 12]);
        ingress.close();
        ingress.wait_closed().await;
    }

    #[tokio::test(start_paused = true)]
    async fn cold_direct_capacity_flush_establishes_live_cursor_across_wrap() {
        let (ingress, sink) = recording_ingress();
        ingress.set_reorder_knobs(Duration::from_secs(10), 1);
        let back = FrameSender::anon(tokio::sync::mpsc::channel(4).0);
        for (value, seq) in [(11, u32::MAX), (12, 1), (99, u32::MAX), (13, 2)] {
            ingress.dispatch(seq_tell(value, seq), &back, "peer").await;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(*sink.lock().unwrap(), [11, 12, 13]);
        ingress.close();
        ingress.wait_closed().await;
    }

    #[tokio::test(start_paused = true)]
    async fn reorder_wrap_contiguous_skips_unordered_zero() {
        let (ingress, sink) = recording_ingress();
        let sender = reorder_at(&ingress, u32::MAX);
        sender
            .send(ingress.charge_reorder(seq_tell(10, u32::MAX)).unwrap())
            .await
            .unwrap();
        sender
            .send(ingress.charge_reorder(seq_tell(11, 1)).unwrap())
            .await
            .unwrap();
        reorder_queue_consumed(&sender).await;
        assert_eq!(
            *sink.lock().unwrap(),
            vec![10, 11],
            "contiguous wrap must not wait for a nonexistent sequence zero"
        );
        ingress.close();
        ingress.wait_closed().await;
    }

    #[tokio::test(start_paused = true)]
    async fn reorder_wrap_drains_expected_instead_of_numeric_first() {
        let (ingress, sink) = recording_ingress();
        let sender = reorder_at(&ingress, u32::MAX - 1);
        for (value, seq) in [(12, 1), (11, u32::MAX), (10, u32::MAX - 1)] {
            sender
                .send(ingress.charge_reorder(seq_tell(value, seq)).unwrap())
                .await
                .unwrap();
        }
        reorder_queue_consumed(&sender).await;
        assert_eq!(
            *sink.lock().unwrap(),
            vec![10, 11, 12],
            "numeric BTree order must not hide the contiguous pre-wrap successor"
        );
        ingress.close();
        ingress.wait_closed().await;
    }

    #[tokio::test(start_paused = true)]
    async fn reorder_wrap_gap_flush_uses_serial_distance() {
        let (ingress, sink) = recording_ingress();
        let sender = reorder_at(&ingress, u32::MAX - 1);
        sender
            .send(ingress.charge_reorder(seq_tell(12, 1)).unwrap())
            .await
            .unwrap();
        sender
            .send(ingress.charge_reorder(seq_tell(11, u32::MAX)).unwrap())
            .await
            .unwrap();
        reorder_queue_consumed(&sender).await;
        assert!(sink.lock().unwrap().is_empty());
        tokio::time::advance(Duration::from_millis(251)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            *sink.lock().unwrap(),
            vec![11, 12],
            "missing MAX-1 permits MAX then 1, never 1 before MAX"
        );
        ingress.close();
        ingress.wait_closed().await;
    }

    #[tokio::test(start_paused = true)]
    async fn reorder_wrap_capacity_flush_uses_serial_distance() {
        let (ingress, sink) = recording_ingress();
        ingress.set_reorder_knobs(Duration::from_millis(250), 1);
        let sender = reorder_at(&ingress, u32::MAX - 1);
        sender
            .send(ingress.charge_reorder(seq_tell(12, 1)).unwrap())
            .await
            .unwrap();
        sender
            .send(ingress.charge_reorder(seq_tell(11, u32::MAX)).unwrap())
            .await
            .unwrap();
        reorder_queue_consumed(&sender).await;
        assert_eq!(
            *sink.lock().unwrap(),
            vec![11, 12],
            "capacity flush must preserve serial order across wrap"
        );
        ingress.close();
        ingress.wait_closed().await;
    }

    #[tokio::test(start_paused = true)]
    async fn reorder_gap_deadline_is_not_renewed_by_more_out_of_order_frames() {
        let (ingress, sink) = recording_ingress();
        let sender = reorder_at(&ingress, 1);
        sender
            .send(ingress.charge_reorder(seq_tell(3, 3)).unwrap())
            .await
            .unwrap();
        reorder_queue_consumed(&sender).await;
        for _ in 0..3 {
            tokio::time::advance(Duration::from_millis(100)).await;
            sender
                .send(ingress.charge_reorder(seq_tell(3, 3)).unwrap())
                .await
                .unwrap();
            reorder_queue_consumed(&sender).await;
        }
        assert_eq!(
            *sink.lock().unwrap(),
            vec![3],
            "traffic must not extend the original gap budget indefinitely"
        );
        ingress.close();
        ingress.wait_closed().await;
    }

    /// 回声 ActorRef 桩（LocalLookup 测试实现）。
    #[derive(Debug)]
    struct EchoRef;

    #[async_trait]
    impl ActorRef for EchoRef {
        fn send<'a>(&'a self, msg: BoxedMessage) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
            self.send_with_timeout(msg, None)
        }

        fn send_with_timeout<'a>(
            &'a self,
            msg: BoxedMessage,
            _timeout: Option<std::time::Duration>,
        ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
            Box::pin(async move { Ok(msg) })
        }
        fn deliver<'a>(&'a self, _msg: BoxedMessage) -> BoxedFuture<'a, ActorResult<()>> {
            Box::pin(async move { Ok(()) })
        }
        fn stop<'a>(&'a self) -> BoxedFuture<'a, ActorResult<()>> {
            Box::pin(async move { Ok(()) })
        }
        fn path(&self) -> String {
            "/user/echo".into()
        }
        fn is_alive<'a>(&'a self) -> BoxedFuture<'a, bool> {
            Box::pin(async move { true })
        }
        fn clone_boxed(&self) -> BoxedActorRef {
            Box::new(Self)
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    struct TestLookup;

    #[async_trait]
    impl LocalLookup for TestLookup {
        async fn lookup(&self, path: &str) -> Option<Box<dyn ActorRef>> {
            if path == "/user/echo" {
                Some(Box::new(EchoRef))
            } else {
                None
            }
        }
    }

    struct ApplicationAliases;
    #[async_trait]
    impl LocalLookup for ApplicationAliases {
        async fn lookup(&self, _: &str) -> Option<BoxedActorRef> {
            panic!("opaque gateway requests must not enter local codec/actor dispatch")
        }
        fn forwarding_target(&self, path: &str) -> Option<String> {
            (path == "/user/alias").then(|| "parrot://gateway/user/actual".into())
        }
    }
    struct AliasRouter(FrameSender);
    #[async_trait]
    impl RelayRouter for AliasRouter {
        fn sender_of(&self, node: &str) -> Option<FrameSender> {
            (node == "gateway" || node == "other").then(|| self.0.clone())
        }
        fn next_cid(&self) -> u64 {
            900
        }
        fn self_node(&self) -> &str {
            "host"
        }
        fn dial_addr_of(&self, _: &str) -> Option<String> {
            None
        }
        fn on_hint(&self, _: &str, _: &str) {}
    }
    #[tokio::test]
    async fn relay_waiting_for_capacity_cannot_publish_after_ingress_close() {
        let ingress = Ingress::new(Arc::new(TestLookup), Arc::new(CallbackRegistry::default()));
        let (tx, mut downstream) = tokio::sync::mpsc::channel(1);
        let target = FrameSender::new(tx, "gateway");
        target.send_frame_sync(Frame::heartbeat()).unwrap();
        *ingress.relay_slot() = Some(Arc::new(AliasRouter(target.clone())));
        let (tx, mut upstream) = tokio::sync::mpsc::channel(4);
        let source = FrameSender::new(tx, "source");
        assert!(ingress.relay_table.insert(901, 7, source.clone(), &target));
        let frame = Frame::ask(8, "parrot://gateway/actual", "business", Bytes::new(), None);
        let mut pending = std::pin::pin!(ingress.try_relay_request(&frame, &source, 8));
        assert!(futures::poll!(pending.as_mut()).is_pending());
        ingress.close();
        ingress.close();
        let reply = upstream.try_recv().unwrap();
        assert_eq!(reply.header.correlation_id, 7);
        assert_eq!(
            decode_err_payload(&reply.payload).unwrap().0,
            ErrCode::ConnectionLost
        );
        downstream.try_recv().unwrap();
        assert_eq!(pending.await, Some(ErrCode::Stopped));
        let reply = upstream.try_recv().unwrap();
        assert_eq!(reply.header.correlation_id, 8);
        assert_eq!(
            decode_err_payload(&reply.payload).unwrap().0,
            ErrCode::Stopped
        );
        ingress.on_reply(Frame::reply(901, "", "business", Bytes::new()), &target);
        assert!(downstream.try_recv().is_err());
        assert!(upstream.try_recv().is_err());
        assert!(ingress.relay_table.is_empty());
    }

    #[tokio::test]
    async fn admission_open_and_rerouted_data_stop_before_a_legacy_downstream_link() {
        use crate::{handshake::caps, ordered};
        let ingress = Ingress::new(Arc::new(TestLookup), Arc::new(CallbackRegistry::default()));
        let (tx, mut downstream) = tokio::sync::mpsc::channel(4);
        let legacy = FrameSender::capability_test_sender(
            tx,
            "gateway",
            caps::ORDERED_TELL | caps::TELL_COMPLETION,
        );
        *ingress.relay_slot() = Some(Arc::new(AliasRouter(legacy)));
        let (tx, mut replies) = tokio::sync::mpsc::channel(4);
        let back = FrameSender::anon(tx);
        let path = "parrot://gateway/target";
        let control = ordered::Control {
            operation: ordered::Operation::OpenAdmission,
            source: "source".into(),
            stream: [2; 16],
            incarnation: [1; 16],
            ticket: [0; 16],
        };
        let data = ordered::Data {
            source: control.source.clone(),
            incarnation: control.incarnation,
            stream: control.stream,
            ticket: [3; 16],
            sequence: 1,
            key: "work".into(),
            payload: Bytes::new(),
        };
        for frame in [
            Frame::ask(
                4,
                path,
                ordered::CONTROL_KEY,
                ordered::Control {
                    operation: ordered::Operation::ResolveEndpoint,
                    ..control.clone()
                }
                .encode()
                .unwrap(),
                None,
            ),
            Frame::ask(
                5,
                path,
                ordered::CONTROL_KEY,
                control.encode().unwrap(),
                None,
            ),
            Frame::tell_with_ack(
                6,
                path,
                ordered::ADMIT_KEY,
                data.encode_for(Some([4; 16])).unwrap(),
            ),
        ] {
            let cid = frame.header.correlation_id;
            assert_eq!(
                ingress.try_relay_request(&frame, &back, cid).await,
                Some(ErrCode::NotRemotable)
            );
            let reply = replies.try_recv().unwrap();
            assert_eq!(cid, reply.header.correlation_id);
            assert_eq!(
                decode_err_payload(&reply.payload).unwrap().0,
                ErrCode::NotRemotable
            );
            assert!(downstream.try_recv().is_err());
            assert!(ingress.relay_table.is_empty());
        }
    }

    #[tokio::test]
    async fn application_alias_forwards_opaque_ask_tell_stop_without_capturing_other_nodes() {
        let ingress = Arc::new(Ingress::new(
            Arc::new(ApplicationAliases),
            Arc::new(CallbackRegistry::new(8)),
        ));
        let (out, mut frames) = tokio::sync::mpsc::channel(8);
        let destination = FrameSender::anon(out);
        *ingress.relay_slot() = Some(Arc::new(AliasRouter(destination.clone())));
        let (tx, mut replies) = tokio::sync::mpsc::channel(8);
        let back = FrameSender::anon(tx);
        let payload = Bytes::from_static(b"\0\xffopaque");
        let request = Frame::ask(
            7,
            "parrot://host/user/alias",
            "unknown:business",
            payload.clone(),
            None,
        );
        ingress.on_request(request.clone(), &back).await;
        let forwarded = frames.recv().await.unwrap();
        assert_eq!(forwarded.path, "parrot://gateway/user/actual");
        assert_eq!(forwarded.type_key, request.type_key);
        assert_eq!(forwarded.payload, request.payload);
        assert_eq!(forwarded.header.hop_count, 1);
        assert_eq!(forwarded.header.correlation_id, 900);
        ingress.on_reply(
            Frame::reply(900, "", "unknown:reply", payload.clone()),
            &destination,
        );
        let reply = replies.recv().await.unwrap();
        assert_eq!(reply.header.correlation_id, 7);
        assert_eq!(reply.payload, payload);
        assert!(ingress.relay_table.is_empty());
        let mut exhausted = request;
        exhausted.header.hop_limit = 1;
        ingress.on_request(exhausted, &back).await;
        assert_eq!(
            replies.recv().await.unwrap().header.frame_type,
            frame_type::REPLY_ERR
        );
        assert!(frames.try_recv().is_err());

        // The relay gate must remain correct at the largest representable
        // hop values; a saturating increment must never turn an exhausted
        // frame into an admissible one.
        let mut near_max = Frame::ask(
            8,
            "parrot://host/user/alias",
            "unknown:business",
            payload.clone(),
            None,
        );
        near_max.header.hop_count = 253;
        near_max.header.hop_limit = u8::MAX;
        ingress.on_request(near_max, &back).await;
        assert_eq!(frames.recv().await.unwrap().header.hop_count, 254);

        let mut maxed = Frame::ask(
            9,
            "parrot://host/user/alias",
            "unknown:business",
            payload.clone(),
            None,
        );
        maxed.header.hop_count = 254;
        maxed.header.hop_limit = u8::MAX;
        ingress.on_request(maxed, &back).await;
        assert_eq!(
            replies.recv().await.unwrap().header.frame_type,
            frame_type::REPLY_ERR
        );
        assert!(frames.try_recv().is_err());

        for frame in [
            Frame::tell("/user/alias", "unknown:business", payload.clone()),
            Frame::stop("parrot://host/user/alias"),
            Frame::tell(
                "parrot://other/user/alias",
                "unknown:business",
                payload.clone(),
            ),
        ] {
            let kind = frame.header.frame_type;
            let expected_path = if frame.path.contains("other") {
                "parrot://other/user/alias"
            } else {
                "parrot://gateway/user/actual"
            };
            if kind == frame_type::STOP {
                ingress.on_stop(frame).await;
            } else {
                ingress.tell_deliver_or_relay(frame, &back).await;
            }
            let forwarded = frames.recv().await.unwrap();
            assert_eq!(forwarded.path, expected_path);
            assert_eq!(forwarded.header.frame_type, kind);
            assert_eq!(forwarded.header.hop_count, 1);
        }

        let mut near_max_tell = Frame::tell(
            "parrot://other/user/alias",
            "unknown:business",
            payload.clone(),
        );
        near_max_tell.header.hop_count = 253;
        near_max_tell.header.hop_limit = u8::MAX;
        ingress.tell_deliver_or_relay(near_max_tell, &back).await;
        assert_eq!(frames.recv().await.unwrap().header.hop_count, 254);

        let mut maxed_tell = Frame::tell("parrot://other/user/alias", "unknown:business", payload);
        maxed_tell.header.hop_count = 254;
        maxed_tell.header.hop_limit = u8::MAX;
        ingress.tell_deliver_or_relay(maxed_tell, &back).await;
        assert!(frames.try_recv().is_err());
    }

    #[tokio::test]
    async fn route_acl_is_enforced_before_ask_tell_and_stop_relay() {
        let ingress = Arc::new(Ingress::new(
            Arc::new(ApplicationAliases),
            Arc::new(CallbackRegistry::new(8)),
        ));
        let (out, mut frames) = tokio::sync::mpsc::channel(8);
        let destination = FrameSender::anon(out);
        *ingress.relay_slot() = Some(Arc::new(AliasRouter(destination)));
        ingress
            .set_route_acl(
                crate::acl::RouteAcl::from_json(
                    r#"{"routes":{"parrot://gateway/":["trusted-realm"]}}"#,
                )
                .unwrap(),
                "untrusted-realm",
            )
            .unwrap();
        let (tx, mut replies) = tokio::sync::mpsc::channel(8);
        let back = FrameSender::anon(tx);
        let request = Frame::ask(
            91,
            "parrot://gateway/user/actual",
            "unknown:business",
            Bytes::from_static(b"opaque"),
            None,
        );
        ingress.on_request(request, &back).await;
        let reply = replies
            .recv()
            .await
            .expect("denied ASK must receive a receipt");
        let (code, detail) = crate::error::decode_err_payload(&reply.payload).unwrap();
        assert_eq!(code, ErrCode::Forbidden);
        assert!(detail.contains("route ACL"));
        assert!(
            frames.try_recv().is_err(),
            "denied ASK must never reach relay"
        );

        ingress
            .tell_deliver_or_relay(
                Frame::tell(
                    "parrot://gateway/user/actual",
                    "unknown:business",
                    Bytes::from_static(b"opaque"),
                ),
                &back,
            )
            .await;
        ingress
            .on_stop(Frame::stop("parrot://gateway/user/actual"))
            .await;
        assert!(
            frames.try_recv().is_err(),
            "denied TELL/STOP must never relay"
        );

        ingress
            .set_route_acl(
                crate::acl::RouteAcl::from_json(
                    r#"{"routes":{"parrot://gateway/":["untrusted-realm"]}}"#,
                )
                .unwrap(),
                "untrusted-realm",
            )
            .unwrap();
        ingress
            .on_request(
                Frame::ask(
                    92,
                    "parrot://gateway/user/actual",
                    "unknown:business",
                    Bytes::from_static(b"opaque"),
                    None,
                ),
                &back,
            )
            .await;
        let forwarded = frames.recv().await.expect("allowed ASK must relay");
        assert_eq!(forwarded.header.correlation_id, 900);
    }

    fn route_acl_ingress() -> (
        Arc<Ingress>,
        FrameSender,
        tokio::sync::mpsc::Receiver<Frame>,
    ) {
        let ingress = Arc::new(Ingress::new(
            Arc::new(ApplicationAliases),
            Arc::new(CallbackRegistry::new(8)),
        ));
        let (out, frames) = tokio::sync::mpsc::channel(8);
        let destination = FrameSender::anon(out);
        *ingress.relay_slot() = Some(Arc::new(AliasRouter(destination.clone())));
        (ingress, destination, frames)
    }

    async fn check_route_acl_dispatch(
        ingress: &Arc<Ingress>,
        destination: &FrameSender,
        frames: &mut tokio::sync::mpsc::Receiver<Frame>,
        allowed: bool,
    ) {
        let (tx, mut replies) = tokio::sync::mpsc::channel(8);
        let back = FrameSender::anon(tx);
        let payload = Bytes::from_static(b"opaque\0\xff");
        let request = Frame::ask(71, "/user/alias", "unknown:business", payload.clone(), None);
        let encoded_request = request.payload.clone();
        ingress.on_request(request, &back).await;
        if allowed {
            let forwarded = frames.try_recv().expect("allowed ASK must relay");
            assert_eq!(forwarded.path, "parrot://gateway/user/actual");
            assert_eq!(forwarded.header.frame_type, frame_type::ASK);
            assert_eq!(forwarded.payload, encoded_request);
            ingress.on_reply(
                Frame::reply(900, "", "unknown:reply", payload.clone()),
                destination,
            );
            let reply = replies
                .try_recv()
                .expect("allowed ASK must retain its return mapping");
            assert_eq!(reply.header.correlation_id, 71);
            assert_eq!(reply.payload, payload);
            assert!(ingress.relay_table.is_empty());
        } else {
            let reply = replies
                .try_recv()
                .expect("denied ASK must return a receipt");
            assert_eq!(reply.header.correlation_id, 71);
            assert_eq!(
                crate::error::decode_err_payload(&reply.payload).unwrap().0,
                ErrCode::Forbidden
            );
        }
        for frame in [
            Frame::tell("/user/alias", "unknown:business", payload.clone()),
            Frame::stop("/user/alias"),
        ] {
            let kind = frame.header.frame_type;
            if kind == frame_type::STOP {
                ingress.on_stop(frame).await;
            } else {
                ingress.tell_deliver_or_relay(frame, &back).await;
            }
            if allowed {
                let forwarded = frames.try_recv().expect("allowed TELL/STOP must relay");
                assert_eq!(forwarded.path, "parrot://gateway/user/actual");
                assert_eq!(forwarded.header.frame_type, kind);
                assert_eq!(forwarded.header.hop_count, 1);
            }
        }
        assert!(
            frames.try_recv().is_err(),
            "denied or already consumed frames must not remain"
        );
    }

    #[tokio::test]
    async fn route_acl_rejected_updates_preserve_policy_and_principal() {
        let (ingress, destination, mut frames) = route_acl_ingress();
        let deny =
            crate::acl::RouteAcl::from_json(r#"{"routes":{"parrot://gateway/":["trusted"]}}"#)
                .unwrap();
        let allow =
            crate::acl::RouteAcl::from_json(r#"{"routes":{"parrot://gateway/":["*"]}}"#).unwrap();
        ingress.set_route_acl(deny, "untrusted").unwrap();
        check_route_acl_dispatch(&ingress, &destination, &mut frames, false).await;
        for principal in ["", "*", "realm//bad", "realm/..", "realm%2ftrusted"] {
            assert!(ingress.set_route_acl(allow.clone(), principal).is_err());
            check_route_acl_dispatch(&ingress, &destination, &mut frames, false).await;
        }
        let mut invalid = allow.clone();
        invalid
            .routes
            .insert("parrot://gateway/../".into(), vec!["*".into()]);
        assert!(ingress.set_route_acl(invalid, "trusted").is_err());
        check_route_acl_dispatch(&ingress, &destination, &mut frames, false).await;
        ingress.set_route_acl(allow, "untrusted").unwrap();
        check_route_acl_dispatch(&ingress, &destination, &mut frames, true).await;
    }

    #[tokio::test]
    async fn route_acl_clear_restores_relay_and_reinstallation_denies_it_again() {
        let (ingress, destination, mut frames) = route_acl_ingress();
        ingress
            .set_route_acl(crate::acl::RouteAcl::default(), "source")
            .unwrap();
        check_route_acl_dispatch(&ingress, &destination, &mut frames, false).await;
        for _ in 0..2 {
            ingress.clear_route_acl().unwrap();
            check_route_acl_dispatch(&ingress, &destination, &mut frames, true).await;
        }
        ingress
            .set_route_acl(crate::acl::RouteAcl::default(), "source")
            .unwrap();
        check_route_acl_dispatch(&ingress, &destination, &mut frames, false).await;
    }

    #[tokio::test]
    async fn route_acl_poison_fails_closed_and_reports_replacement_errors() {
        let (ingress, destination, mut frames) = route_acl_ingress();
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ingress.route_acl.write().unwrap();
            panic!("injected route policy writer failure");
        }));
        assert!(poisoned.is_err());
        check_route_acl_dispatch(&ingress, &destination, &mut frames, false).await;
        assert!(ingress.clear_route_acl().is_err());
        assert!(ingress
            .set_route_acl(crate::acl::RouteAcl::default(), "source")
            .is_err());
        check_route_acl_dispatch(&ingress, &destination, &mut frames, false).await;
    }

    #[test]
    fn route_acl_concurrent_replacements_keep_policy_and_principal_together() {
        let (ingress, _, _) = route_acl_ingress();
        let policies = ["left", "right"].map(|principal| {
            let mut acl = crate::acl::RouteAcl::default();
            acl.routes
                .insert("parrot://gateway/".into(), vec![principal.into()]);
            acl
        });
        ingress.set_route_acl(policies[0].clone(), "left").unwrap();
        let start = std::sync::Barrier::new(5);
        std::thread::scope(|scope| {
            for (acl, principal) in policies.into_iter().zip(["left", "right"]) {
                let ingress = &ingress;
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    for _ in 0..1024 {
                        ingress.set_route_acl(acl.clone(), principal).unwrap();
                    }
                });
            }
            for _ in 0..2 {
                let ingress = &ingress;
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    for _ in 0..4096 {
                        assert!(ingress.route_allowed("parrot://gateway/user/actual"));
                        assert!(!ingress.route_allowed("parrot://gateway-other/user/actual"));
                    }
                });
            }
            start.wait();
        });
        assert!(ingress.route_allowed("parrot://gateway/user/actual"));
    }

    #[test]
    fn local_path_strips_node_prefix() {
        assert_eq!(local_path("parrot://node-b/user/echo"), "/user/echo");
        assert_eq!(local_path("/user/echo"), "/user/echo");
        assert_eq!(
            local_path("parrot://node-b/actix://Echo/id"),
            "actix://Echo/id"
        );
        assert_eq!(local_path("actix://Echo/id"), "actix://Echo/id");
        assert_eq!(
            local_path("parrot://node-b/actix/Echo/id"),
            "/actix/Echo/id"
        );
    }

    fn ingress() -> (Arc<Ingress>, Arc<CallbackRegistry>) {
        let callbacks = Arc::new(CallbackRegistry::new(64));
        (
            Arc::new(Ingress::new(Arc::new(TestLookup), callbacks.clone())),
            callbacks,
        )
    }

    #[tokio::test]
    async fn route_hint_cache_rejects_invalid_addresses_and_stays_bounded() {
        let (ingress, _) = ingress();
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let back = FrameSender::anon(tx);
        ingress
            .on_route_hint("bad-address", "not-a-socket", &back)
            .await;
        assert!(ingress.learned.lock().unwrap().is_empty());

        for index in 0..=ROUTE_HINT_MAX_ENTRIES {
            let node = format!("hint-{index:04}");
            ingress.on_route_hint(&node, "127.0.0.1:1", &back).await;
        }
        let learned = ingress.learned.lock().unwrap();
        assert_eq!(learned.len(), ROUTE_HINT_MAX_ENTRIES);
        assert!(!learned.contains_key(&format!("hint-{ROUTE_HINT_MAX_ENTRIES:04}")));
    }

    /// 录制型 Lookup：按投递顺序记录 TELL payload 内容（重排测试观测点）。
    struct RecordingLookup(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    #[async_trait]
    impl LocalLookup for RecordingLookup {
        async fn lookup(&self, path: &str) -> Option<Box<dyn ActorRef>> {
            if path == "/user/echo" {
                Some(Box::new(RecordingRef(self.0.clone())))
            } else {
                None
            }
        }
    }

    /// 录制型 Ref：deliver 时把 TestAsk.0 追加进共享 Vec（投递顺序即答案）。
    #[derive(Debug)]
    struct RecordingRef(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    #[async_trait]
    impl ActorRef for RecordingRef {
        fn send<'a>(&'a self, msg: BoxedMessage) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
            self.send_with_timeout(msg, None)
        }
        fn send_with_timeout<'a>(
            &'a self,
            msg: BoxedMessage,
            _timeout: Option<std::time::Duration>,
        ) -> BoxedFuture<'a, ActorResult<BoxedMessage>> {
            Box::pin(async move { Ok(msg) })
        }
        fn deliver<'a>(&'a self, msg: BoxedMessage) -> BoxedFuture<'a, ActorResult<()>> {
            let sink = self.0.clone();
            Box::pin(async move {
                if let Some(m) = msg.downcast_ref::<TestAsk>() {
                    sink.lock().unwrap().push(m.0 as u8);
                }
                Ok(())
            })
        }
        fn stop<'a>(&'a self) -> BoxedFuture<'a, ActorResult<()>> {
            Box::pin(async move { Ok(()) })
        }
        fn path(&self) -> String {
            "/user/echo".into()
        }
        fn is_alive<'a>(&'a self) -> BoxedFuture<'a, bool> {
            Box::pin(async move { true })
        }
        fn clone_boxed(&self) -> BoxedActorRef {
            Box::new(RecordingRef(self.0.clone()))
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    fn recording_ingress() -> (Arc<Ingress>, std::sync::Arc<std::sync::Mutex<Vec<u8>>>) {
        recording_ingress_with_limits(256, 4096, 64 * 1024 * 1024)
    }

    fn recording_ingress_with_limits(
        streams: usize,
        frames: usize,
        bytes: usize,
    ) -> (Arc<Ingress>, std::sync::Arc<std::sync::Mutex<Vec<u8>>>) {
        let sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        (
            Arc::new(
                Ingress::new(
                    Arc::new(RecordingLookup(sink.clone())),
                    Arc::new(CallbackRegistry::new(64)),
                )
                .with_reorder_limits(streams, frames, bytes)
                .unwrap(),
            ),
            sink,
        )
    }

    /// 构造 seq TELL（TestAsk(v) 编码——v 同时用作投递序标记）。
    fn seq_tell(v: u64, seq: u32) -> Frame {
        seq_tell_to("nA", v, seq)
    }

    fn seq_tell_to(node: &str, v: u64, seq: u32) -> Frame {
        let (_, payload) = crate::codec_registry::CodecRegistry::global()
            .encode_outgoing(&(Box::new(TestAsk(v)) as BoxedMessage))
            .unwrap();
        Frame::tell_with_seq(
            &format!("parrot://{node}/user/echo"),
            "bin:parrot_remote::TestAsk#v1",
            Bytes::from(payload),
            seq,
        )
    }

    // RO1：seq 乱序到达（33 先于 32）→ 接收端按序投递（先发 1,2 建基线）
    #[tokio::test]
    async fn ro1_out_of_order_reordered() {
        let (ig, sink) = recording_ingress();
        let (tx, _rx) = tokio::sync::mpsc::channel::<Frame>(4);
        let back = FrameSender::anon(tx);
        ig.dispatch(seq_tell(1, 1), &back, "nA").await;
        ig.dispatch(seq_tell(2, 2), &back, "nA").await;
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert_eq!(sink.lock().unwrap().as_slice(), &[1u8, 2], "基线 1,2 先投");
        // 乱序：4 先到（缓冲），3 后到（触发 drain → 3,4 连投）
        ig.dispatch(seq_tell(4, 4), &back, "nA").await;
        ig.dispatch(seq_tell(3, 3), &back, "nA").await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            sink.lock().unwrap().as_slice(),
            &[1u8, 2, 3, 4],
            "乱序 4/3 应重排为 3,4"
        );
    }

    // RO2：缺口超时放行（seq=5 到、4 永不来）→ 250ms 后放行 5，不卡死
    #[tokio::test]
    async fn ro2_gap_timeout_flushes() {
        let (ig, sink) = recording_ingress();
        let (tx, _rx) = tokio::sync::mpsc::channel::<Frame>(4);
        let back = FrameSender::anon(tx);
        ig.dispatch(seq_tell(1, 1), &back, "nA").await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let flushed_before = REORDER_GAP_FLUSHED.load(Ordering::Relaxed);
        ig.dispatch(seq_tell(5, 5), &back, "nA").await; // 2..4 缺失
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        assert!(
            sink.lock().unwrap().is_empty() || sink.lock().unwrap().as_slice() == [1u8],
            "缺口期 5 不投（等 2..4）"
        );
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        assert_eq!(
            sink.lock().unwrap().as_slice(),
            &[1u8, 5],
            "超时后放行 5（跳过 2..4）"
        );
        assert!(
            REORDER_GAP_FLUSHED.load(Ordering::Relaxed) > flushed_before,
            "gap flush 计数递增"
        );
    }

    // RO2-K：配置切面——gap 旋钮实际生效（50ms vs 默认 250ms 对照时序）
    #[tokio::test]
    async fn ro2k_gap_knob_shortens_wait() {
        let (ig, sink) = recording_ingress();
        // 旋钮：50ms 缺口等待（远小于默认 250ms）
        ig.set_reorder_knobs(std::time::Duration::from_millis(50), 1024);
        let (tx, _rx) = tokio::sync::mpsc::channel::<Frame>(4);
        let back = FrameSender::anon(tx);
        ig.dispatch(seq_tell(1, 1), &back, "nK").await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        ig.dispatch(seq_tell(3, 3), &back, "nK").await; // 2 缺失
                                                        // 50ms 旋钮窗口后应放行（默认 250ms 此刻仍缓冲——时序即证明）
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert_eq!(
            sink.lock().unwrap().as_slice(),
            &[1u8, 3],
            "50ms 旋钮：~150ms 时已放行（默认 250ms 必仍缓冲）"
        );
    }

    // RO3：迟到帧丢弃（超时放行 5 后 4 才到）→ LATE_TELL_DROPPED + 不投递
    #[tokio::test]
    async fn ro3_late_frame_dropped() {
        let (ig, sink) = recording_ingress();
        let (tx, _rx) = tokio::sync::mpsc::channel::<Frame>(4);
        let back = FrameSender::anon(tx);
        ig.dispatch(seq_tell(1, 1), &back, "nA").await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        ig.dispatch(seq_tell(5, 5), &back, "nA").await;
        tokio::time::sleep(std::time::Duration::from_millis(400)).await; // 超时放行 5
        let late_before = LATE_TELL_DROPPED.load(Ordering::Relaxed);
        ig.dispatch(seq_tell(4, 4), &back, "nA").await; // 迟到
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert_eq!(sink.lock().unwrap().as_slice(), &[1u8, 5], "迟到 4 不投");
        assert!(
            LATE_TELL_DROPPED.load(Ordering::Relaxed) > late_before,
            "迟到计数递增"
        );
    }

    // RO4：冷启动缺口（首帧 seq=N>1——切换后新直连流）→ 250ms 放行
    #[tokio::test]
    async fn ro4_cold_start_gap_released() {
        let (ig, sink) = recording_ingress();
        let (tx, _rx) = tokio::sync::mpsc::channel::<Frame>(4);
        let back = FrameSender::anon(tx);
        ig.dispatch(seq_tell(7, 7), &back, "nA").await; // expected=1，7>1
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        assert!(sink.lock().unwrap().is_empty(), "冷启动缺口期不投");
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        assert_eq!(sink.lock().unwrap().as_slice(), &[7u8], "超时放行 7");
    }

    // RO5：中转帧 bypass 重排（目标非本节点 → 直转不缓冲）。
    // 场景：本节点是 spoke（self=me），帧终点 parrot://nB/...（我经
    // uplink 中转）——seq 再大也不进重排。
    #[tokio::test]
    async fn ro5_relayed_frames_bypass_reorder() {
        let (ig, sink) = recording_ingress();
        // 注入最小 relay：self_node="me"（终点判定启用）
        struct MeRouter;
        #[async_trait::async_trait]
        impl crate::ingress::RelayRouter for MeRouter {
            fn sender_of(&self, _node: &str) -> Option<FrameSender> {
                None
            }
            fn next_cid(&self) -> u64 {
                0
            }
            fn self_node(&self) -> &str {
                "me"
            }
            fn dial_addr_of(&self, _node: &str) -> Option<String> {
                None
            }
            fn on_hint(&self, _node: &str, _addr: &str) {}
        }
        *ig.relay_slot() = Some(std::sync::Arc::new(MeRouter));
        let (tx, _rx) = tokio::sync::mpsc::channel::<Frame>(4);
        let back = FrameSender::anon(tx);
        // 终点 nB ≠ me → bypass（本地 lookup miss → try_relay_tell →
        // sender None → 死信；关键断言：不缓冲——立即死信计数）
        ig.dispatch(seq_tell_to("nB", 9, 9), &back, "nA").await; // 终点 nB ≠ me
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(
            sink.lock().unwrap().is_empty(),
            "remote destination must never hit a local namesake"
        );
        assert!(
            !ig.reorder_tx.lock().unwrap().contains_key("nA"),
            "transit traffic bypasses local reordering"
        );
    }

    // RO6：seq=0 帧（旧实现/异构网关）bypass 直投
    #[tokio::test]
    async fn ro6_seq_none_bypasses() {
        let (ig, sink) = recording_ingress();
        let (tx, _rx) = tokio::sync::mpsc::channel::<Frame>(4);
        let back = FrameSender::anon(tx);
        ig.dispatch(seq_tell(1, 1), &back, "nA").await; // 建流 expected=2
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        ig.dispatch(seq_tell(2, 0), &back, "nA").await; // seq=0 旁路
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert_eq!(sink.lock().unwrap().as_slice(), &[1u8, 2], "seq=0 直投");
    }

    // RO7（RB2 回归）：Ingress drop → 重排任务退出无泄漏。
    // 历史缺陷：任务持 Arc<Ingress> 造成循环引用（map→sender / 任务→Arc），
    // 任务永不退出、Ingress 永不析构——长寿命系统每源节点泄漏一个任务。
    // 修复：任务持 Weak；本测试 drop Ingress 后断言 Weak upgrade 失败。
    #[tokio::test]
    async fn ro7_reorder_task_does_not_leak_ingress() {
        let (ig, _sink) = recording_ingress();
        let weak = Arc::downgrade(&ig);
        let (tx, _rx) = tokio::sync::mpsc::channel::<Frame>(4);
        let back = FrameSender::anon(tx);
        // 建流 + 产生缓冲任务
        ig.dispatch(seq_tell(1, 1), &back, "nA").await;
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(weak.upgrade().is_some());
        // drop Ingress（模拟系统关闭）——任务只剩 Weak，不阻止析构
        drop(ig);
        // 给任务一个调度周期处理 recv None
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            weak.upgrade().is_none(),
            "Ingress 必须可析构——重排任务不得持强引用（循环引用回归）"
        );
    }

    // RO8（RA5）：空闲 30s 重排任务自清回收（map 摘除 + 计数）。
    // 用 tokio 时间加速：真实等待 30s 不可接受——本测试验证的是
    // "idle_gc 分支存在且可达"，用 start_paused 让 sleep 立即推进。
    #[tokio::test(start_paused = true)]
    async fn ro8_idle_reorder_task_recycled() {
        let (ig, _sink) = recording_ingress();
        let (tx, _rx) = tokio::sync::mpsc::channel::<Frame>(4);
        let back = FrameSender::anon(tx);
        ig.dispatch(seq_tell(1, 1), &back, "nA").await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            ig.reorder_tx.lock().unwrap().contains_key("nA"),
            "任务存活期 map 有 sender"
        );
        let before = REORDER_TASK_RECYCLED.load(Ordering::Relaxed);
        // paused 模式：30s 立即到期
        tokio::time::sleep(std::time::Duration::from_secs(31)).await;
        assert!(
            !ig.reorder_tx.lock().unwrap().contains_key("nA"),
            "空闲 30s 后任务自清、map 摘除"
        );
        assert!(
            REORDER_TASK_RECYCLED.load(Ordering::Relaxed) > before,
            "回收计数递增"
        );
    }

    // RO9（回绕安全）：expected 接近 u32::MAX 时"迟到"判定不误杀新帧。
    // 场景：expected = MAX-1（长流），来帧 seq=2（新流回绕）——
    // wrapping_sub 判定 seq"大于"expected（距离 < MAX/2）→ 缓冲等待，
    // 不误判为迟到丢弃。
    #[tokio::test]
    async fn ro9_wraparound_distance_compare() {
        let a: u32 = u32::MAX - 1; // expected
        let b: u32 = 2; // 新帧（回绕后）
                        // b 相对 a 前进 3 步 → 不算迟到
        assert!(b.wrapping_sub(a) <= u32::MAX / 2, "回绕后短距前进不算迟到");
        // 真迟到：expected 已放行到 100，seq=99 到
        let e: u32 = 100;
        let late: u32 = 99;
        assert!(late.wrapping_sub(e) > u32::MAX / 2, "落后 1 步判迟到");
    }

    // RO10（RB1 回归）：帧头 reserved 高 16bit 非 0 拒帧（防未来扩展位
    // 被静默吞掉——协议演进哨兵）。低 32bit seq 合法通过。
    #[test]
    fn ro10_reserved_hi16_rejected() {
        let f = Frame::tell("/a", "k", Bytes::new());
        let mut b = bytes::BytesMut::new();
        f.encode(&mut b).unwrap();
        b[23] = 0x01; // 偏移 23 = body[23] → reserved 第 6 字节（最高字节）
        assert!(matches!(
            Frame::decode(&mut b),
            Err(crate::frame::FrameError::ReservedNotZero { .. })
        ));
        // 低 32bit（偏移 18..22）任意值合法——seq 通道
        let mut b2 = bytes::BytesMut::new();
        let mut f2 = f.clone();
        f2.header.seq = u32::MAX;
        f2.encode(&mut b2).unwrap();
        assert!(Frame::decode(&mut b2).unwrap().unwrap().header.seq == u32::MAX);
    }

    // RO11（防打爆）：缓冲超 1024 帧立即放行最小 seq（不等 250ms）。
    // 场景：对端 bug/恶意刷跳跃 seq——有界内存承诺。
    #[tokio::test]
    async fn ro11_buffer_cap_releases_min() {
        let (ig, sink) = recording_ingress();
        let (tx, _rx) = tokio::sync::mpsc::channel::<Frame>(2048);
        let back = FrameSender::anon(tx);
        // 灌 1025 帧：seq 2..1027（expected=1 缺口永不来）
        for s in 2u32..1027 {
            let f = seq_tell(s as u64, s);
            ig.dispatch(f, &back, "nA").await;
        }
        // 不等 250ms 立即查：缓冲超限 → seq=2 已放行（内存上限触发，
        // 与缺口超时无关）
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            sink.lock().unwrap().contains(&2u8),
            "缓冲超 1024 → 最小 seq=2 立即放行"
        );
    }

    // EG1（边界·观测）：SYSTEM_EVENT 无钩子 → 防御式吞帧（不 panic、有日志路径）
    #[tokio::test]
    async fn eg1_system_event_no_hook_swallowed() {
        let (ig, _cb) = ingress();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Frame>(4);
        let back = FrameSender::anon(tx);
        // admin::decode_sys_event 对空 payload 会 Err → warn 分支；
        // 合法 event 无钩子 → debug 分支。两条都不 panic 不回帧。
        ig.dispatch(
            Frame {
                header: crate::frame::FrameHeader {
                    frame_len: 0,
                    version: crate::frame::PROTOCOL_VERSION,
                    frame_type: frame_type::SYSTEM_EVENT,
                    flags: 0,
                    correlation_id: 0,
                    hop_count: 0,
                    hop_limit: 8,
                    seq: crate::frame::SEQ_NONE,
                },
                path: String::new(),
                type_key: String::new(),
                payload: bytes::Bytes::new(),
            },
            &back,
            "n1",
        )
        .await;
        assert!(rx.try_recv().is_err(), "无回帧");
    }

    // EG2（边界）：畸形 ROUTE_HINT payload → warn + 吞帧（不断连接）
    #[tokio::test]
    async fn eg2_malformed_route_hint_swallowed() {
        let (ig, _cb) = ingress();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Frame>(4);
        let back = FrameSender::anon(tx);
        ig.dispatch(
            Frame {
                header: crate::frame::FrameHeader {
                    frame_len: 0,
                    version: crate::frame::PROTOCOL_VERSION,
                    frame_type: frame_type::ROUTE_HINT,
                    flags: 0,
                    correlation_id: 0,
                    hop_count: 0,
                    hop_limit: 8,
                    seq: crate::frame::SEQ_NONE,
                },
                path: String::new(),
                type_key: String::new(),
                payload: bytes::Bytes::from_static(b"\x00\x01"), // 长度不自洽
            },
            &back,
            "n1",
        )
        .await;
        assert!(rx.try_recv().is_err(), "畸形 hint 不回帧不断连");
    }

    // EG3（边界）：未注册 type_key 的 TELL → 死信 + UnknownTypeKey 语义
    fn isolated_metric_contract(name: &str) -> bool {
        if std::env::var("PARROT_INGRESS_METRIC_CONTRACT").as_deref() == Ok(name) {
            return true;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--test-threads=1"])
            .env("PARROT_INGRESS_METRIC_CONTRACT", name)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "isolated metric contract failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout)
            .contains("test result: ok. 1 passed; 0 failed; 0 ignored;"));
        false
    }

    #[tokio::test]
    async fn eg3_unknown_typekey_dead_letter() {
        if !isolated_metric_contract("ingress::tests::eg3_unknown_typekey_dead_letter") {
            return;
        }
        let (ig, sink) = recording_ingress();
        let (tx, _rx) = tokio::sync::mpsc::channel::<Frame>(4);
        let back = FrameSender::anon(tx);
        let before = DEAD_TELL_DROPPED.load(Ordering::Relaxed);
        ig.dispatch(
            Frame::tell(
                "/user/echo",
                "bin:nonexistent::Ghost#v9",
                Bytes::from_static(b"x"),
            ),
            &back,
            "n1",
        )
        .await;
        assert_eq!(
            DEAD_TELL_DROPPED.load(Ordering::Relaxed),
            before + 1,
            "未知 type_key → 死信（部署版本不齐的观测点）"
        );
        assert!(sink.lock().unwrap().is_empty());
        assert!(!back.is_closed());
    }

    // EG4（边界）：无主 REPLY（无对应 cid）→ 迟到计数不 panic
    #[tokio::test]
    async fn eg4_orphan_reply_counted() {
        let (ig, _cb) = ingress();
        let (tx, _rx) = tokio::sync::mpsc::channel::<Frame>(4);
        let back = FrameSender::anon(tx);
        // 无主 REPLY 经 callbacks.complete → false（内部 LATE_REPLY_DROPPED
        // 计数）。断言不 panic + 无回调挂起泄漏即可。
        ig.dispatch(
            Frame::reply(777777, "", "bin:t::R", Bytes::from_static(b"late")),
            &back,
            "n1",
        )
        .await;
        // 二次同 cid 再来（重复 REPLY）同样安全
        ig.dispatch(
            Frame::reply(777777, "", "bin:t::R", Bytes::from_static(b"dup")),
            &back,
            "n1",
        )
        .await;
    }

    // EG5：RelayTable fail_target 精确失效（目标维度的挂起回收）
    #[test]
    fn eg5_relay_table_fail_target() {
        let table = RelayTable::new();
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let source = FrameSender::new(tx, "source");
        let (a, _a_rx) = tokio::sync::mpsc::channel(4);
        let (b, _b_rx) = tokio::sync::mpsc::channel(4);
        assert!(table.insert(1, 101, source.clone(), &FrameSender::new(a, "dest-a")));
        assert!(table.insert(2, 102, source, &FrameSender::new(b, "dest-b")));
        assert!(table.fail_target("source").is_empty());
        let failed = table.fail_target("dest-a");
        assert_eq!(failed.len(), 1);
        assert_eq!(
            (failed[0].0, failed[0].1, failed[0].2.node_id()),
            (1, 101, "source")
        );
        assert_eq!(table.take(2).unwrap().0, 102);
        assert!(table.is_empty());
    }

    #[test]
    fn relay_source_quota_survives_collisions_and_retires_on_every_exit() {
        let table = RelayTable {
            capacity: 3,
            per_source: 2,
            ..RelayTable::new()
        };
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let back = FrameSender::new(tx, "shared-relay");
        let (tx, _dest_rx) = tokio::sync::mpsc::channel(8);
        let dest = FrameSender::new(tx, "dest");
        let insert = |cid, source| table.insert_for(cid, cid + 100, &back, &dest, source);

        assert!(insert(1, "a"));
        assert!(!insert(1, "b"));
        assert!(insert(2, "a"));
        assert!(!insert(3, "a"));
        assert!(matches!(table.take_from(1, &back), RelayReply::WrongSource));
        assert!(!insert(3, "a"));
        assert!(insert(3, "b"));
        assert!(!insert(4, "c"));
        assert_eq!(table.take(1).unwrap().0, 101);
        assert!(insert(4, "a"));
        assert!(matches!(
            table.take_from(4, &dest),
            RelayReply::Matched {
                original_cid: 104,
                ..
            }
        ));
        assert!(insert(5, "a"));
        assert_eq!(table.fail_connection(&dest).len(), 3);
        assert!(table.slots.lock().unwrap().sources.is_empty());

        assert!(insert(6, "b"));
        assert!(table.fail_connection(&back).is_empty());
        assert!(insert(7, "b"));
        assert_eq!(table.fail_target("dest").len(), 1);
        assert!(table.slots.lock().unwrap().sources.is_empty());
        assert!(insert(8, "a"));
        table
            .slots
            .lock()
            .unwrap()
            .pending
            .get_mut(&8)
            .unwrap()
            .created -= table.ttl;
        assert_eq!(table.expire()[0].0, 108);
        assert!(table.slots.lock().unwrap().sources.is_empty());
        assert!(insert(9, "a"));
        table.close_admission();
        table.drain_closed();
        assert!(!insert(10, "b"));
        assert!(table.is_empty());
        assert!(table.slots.lock().unwrap().sources.is_empty());
    }

    #[test]
    fn relay_table_capacity_and_expiry() {
        let table = RelayTable {
            ttl: std::time::Duration::ZERO,
            capacity: 1,
            ..RelayTable::new()
        };
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let source = FrameSender::anon(tx);
        let (tx, _rx2) = tokio::sync::mpsc::channel(4);
        let destination = FrameSender::new(tx, "dest");
        assert!(table.insert(1, 101, source.clone(), &destination));
        assert!(!table.insert(2, 102, source.clone(), &destination));
        let expired = table.expire();
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].0, 101);
        assert!(table.is_empty());
        assert!(table.insert(2, 102, source, &destination));
    }

    #[test]
    fn expired_public_take_notifies_once_and_releases_source_quota() {
        let table = RelayTable {
            per_source: 1,
            ..RelayTable::new()
        };
        let (tx, mut replies) = tokio::sync::mpsc::channel(4);
        let source = FrameSender::new(tx, "source");
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let dest = FrameSender::new(tx, "dest");
        assert!(table.insert(1, 101, source.clone(), &dest));
        assert!(!table.insert(2, 102, source.clone(), &dest));
        table
            .slots
            .lock()
            .unwrap()
            .pending
            .get_mut(&1)
            .unwrap()
            .created -= table.ttl;
        assert!(table.take(1).is_none());
        let timeout = replies.try_recv().expect("missing relay timeout");
        assert_eq!(timeout.header.frame_type, frame_type::REPLY_ERR);
        assert_eq!(timeout.header.correlation_id, 101);
        assert_eq!(
            decode_err_payload(&timeout.payload).unwrap().0,
            ErrCode::Timeout
        );
        assert!(table.expire().is_empty());
        assert!(table.take(1).is_none());
        assert!(table.insert(2, 102, source, &dest));
        assert_eq!(table.take(2).unwrap().0, 102);
        assert!(replies.try_recv().is_err());
    }

    #[test]
    fn expired_relay_reply_reports_timeout_instead_of_consuming_silently() {
        let mut ingress = Ingress::new(Arc::new(TestLookup), Arc::new(CallbackRegistry::default()));
        ingress.relay_table = Arc::new(RelayTable {
            ttl: std::time::Duration::ZERO,
            capacity: 2,
            ..RelayTable::new()
        });
        let (tx, mut replies) = tokio::sync::mpsc::channel(4);
        let source = FrameSender::new(tx, "source");
        let (tx, _target_rx) = tokio::sync::mpsc::channel(4);
        let target = FrameSender::new(tx, "target");
        assert!(ingress.relay_table.insert(1, 101, source, &target));
        ingress.on_reply(Frame::reply(1, "", "bin:opaque#v1", Bytes::new()), &target);
        let reply = replies
            .try_recv()
            .expect("expired request must have a terminal response");
        assert_eq!(reply.header.correlation_id, 101);
        assert_eq!(reply.header.frame_type, frame_type::REPLY_ERR);
        assert_eq!(
            decode_err_payload(&reply.payload).unwrap().0,
            ErrCode::Timeout
        );
        assert!(ingress.relay_table.is_empty());
    }

    #[test]
    fn ordered_receipt_relay_keeps_v2_compatible_across_a_legacy_return_hop() {
        use crate::{handshake::caps, ordered::Receipt};
        for recovery in [false, true] {
            let ingress = Ingress::new(Arc::new(TestLookup), Arc::new(CallbackRegistry::default()));
            let (tx, mut replies) = tokio::sync::mpsc::channel(4);
            let source = FrameSender::capability_test_sender(
                tx,
                "source",
                caps::BIN | caps::ORDERED_TELL | if recovery { caps::ORDERED_RECOVERY } else { 0 },
            );
            let (tx, _rx) = tokio::sync::mpsc::channel(4);
            let target = FrameSender::new(tx, "target");
            let receipt = Receipt {
                active: false,
                receiver: [4; 16],
                ticket: [3; 16],
                generation: 7,
                lease_ms: crate::ordered::LEASE_MS,
                epoch: Some(2),
            };
            let frame = Frame::reply(1, "", crate::ordered::RECEIPT_KEY, receipt.encode());
            assert!(ingress.relay_table.insert(1, 101, source, &target));
            assert!(ingress.relay_reply(&frame, &target));
            let forwarded = replies.try_recv().unwrap();
            assert_eq!(forwarded.header.correlation_id, 101);
            assert_eq!(&forwarded.payload[..46], &frame.payload[..46]);
            assert_eq!(
                forwarded.payload.len(),
                if recovery { 54 } else { 46 },
                "unnegotiated receiver epoch leaked across a legacy relay hop"
            );
            assert_eq!(
                Receipt::decode(&forwarded.payload).unwrap().epoch,
                recovery.then_some(2)
            );
            assert_eq!(frame.payload.len(), 54);
            assert!(ingress.relay_table.is_empty());
        }
    }

    #[test]
    fn full_relay_reply_queue_closes_source_instead_of_silently_losing_reply() {
        let ingress = Ingress::new(Arc::new(TestLookup), Arc::new(CallbackRegistry::default()));
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let source = FrameSender::new(tx, "source");
        let (tx, _target_rx) = tokio::sync::mpsc::channel(1);
        let target = FrameSender::new(tx, "target");
        assert!(ingress.relay_table.insert(1, 101, source.clone(), &target));
        source.send_frame_sync(Frame::heartbeat()).unwrap();
        ingress.on_reply(Frame::reply(1, "", "bin:opaque#v1", Bytes::new()), &target);
        assert!(
            source.is_closed(),
            "a terminal response must not vanish on a full queue"
        );
        assert!(ingress.relay_table.is_empty());
    }

    // EG6：RelayMetrics 门面读数（不暴露 Atomic 原语的 API 契约）
    #[test]
    fn eg6_relay_metrics_facade() {
        let a = RelayMetrics::relayed_ask();
        let b = RelayMetrics::relayed_tell();
        // 只断言可读非 panic + 单调语义（不锁定绝对值——并行测试噪声）
        let _ = (a, b);
    }

    // ingress_dispatch_matrix：ASK 命中/ASK miss/REPLY 回调/REPLY_ERR/TELL miss 死信
    #[tokio::test]
    async fn ingress_dispatch_matrix() {
        if !isolated_metric_contract("ingress::tests::ingress_dispatch_matrix") {
            return;
        }
        let (ig, ch) = ingress();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Frame>(16);
        let back = FrameSender::anon(tx);

        // ① ASK miss → REPLY_ERR(ActorNotFound)（消息键已注册，decode 通过后 lookup miss）
        let ask_payload = {
            let (k, p) = crate::codec_registry::CodecRegistry::global()
                .encode_outgoing(&(Box::new(TestAsk(1)) as BoxedMessage))
                .unwrap();
            assert_eq!(k, "bin:parrot_remote::TestAsk#v1");
            Bytes::from(p)
        };
        ig.dispatch(
            Frame::ask(
                1,
                "/user/ghost",
                "bin:parrot_remote::TestAsk#v1",
                ask_payload.clone(),
                None,
            ),
            &back,
            "n1",
        )
        .await;
        let f = rx.recv().await.unwrap();
        assert_eq!(f.header.frame_type, frame_type::REPLY_ERR);
        let (code, detail) = decode_err_payload(&f.payload).unwrap();
        assert_eq!(code, ErrCode::ActorNotFound);
        assert_eq!(detail, "/user/ghost");

        // ② TELL miss → 死信计数
        let before = DEAD_TELL_DROPPED.load(std::sync::atomic::Ordering::Relaxed);
        ig.dispatch(
            Frame::tell("/user/ghost", "bin:parrot_remote::TestAsk#v1", ask_payload),
            &back,
            "n1",
        )
        .await;
        assert_eq!(
            DEAD_TELL_DROPPED.load(std::sync::atomic::Ordering::Relaxed),
            before + 1
        );

        // ③ REPLY → 回调表完成
        let (tx_cb, rx_cb) = tokio::sync::oneshot::channel();
        ch.insert_on(42, "n1", tx_cb, &back).unwrap();
        ig.dispatch(
            Frame::reply(42, "", "bin:t::R", Bytes::from_static(b"ok")),
            &back,
            "n1",
        )
        .await;
        let got = rx_cb.await.unwrap();
        assert!(matches!(got, ReplyPayload::Ok(_, _)));

        // ④ REPLY_ERR → 回调表 Err
        let (tx_cb2, rx_cb2) = tokio::sync::oneshot::channel();
        ch.insert_on(43, "n1", tx_cb2, &back).unwrap();
        ig.dispatch(
            Frame::reply_err(43, "", ErrCode::Stopped, "stopped"),
            &back,
            "n1",
        )
        .await;
        let got2 = rx_cb2.await.unwrap();
        assert!(matches!(got2, ReplyPayload::Err(ErrCode::Stopped, _)));
    }

    // make_on_disconnect：仅当前连接的 bound callbacks + 专属状态置 Disconnected
    #[tokio::test]
    async fn on_disconnect_hook_fails_bound_callbacks_and_flags_its_statuses() {
        let callbacks = Arc::new(CallbackRegistry::new(64));
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (writer, _reader) = tokio::sync::mpsc::channel(4);
        let connection = FrameSender::new(writer, "n1");
        callbacks.insert_on(9, "n1", tx, &connection).unwrap();
        let st = Arc::new(crate::node::NodeStatus::default());
        st.set(crate::node::NodeState::Connected);
        let hook = make_on_disconnect(callbacks.clone(), vec![st.clone()]);
        hook(&connection);
        let got = rx.await.unwrap();
        assert!(matches!(got, ReplyPayload::Err(ErrCode::ConnectionLost, _)));
        assert_eq!(st.get(), crate::node::NodeState::Disconnected);
    }

    // ERROR retires its connection without emitting a response.
    #[tokio::test]
    async fn ingress_error_frame_closes_connection_without_reply() {
        let (ig, _cb) = ingress();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Frame>(4);
        let back = FrameSender::anon(tx);
        ig.dispatch(Frame::error_frame(ErrCode::Overloaded, "busy"), &back, "n1")
            .await;
        // 无回帧
        assert!(rx.try_recv().is_err());
        assert!(
            back.is_closed(),
            "terminal ERROR left ingress connection active"
        );
    }

    // 握手帧直入 ingress（防御式吞掉——正常路径连接层拦截）
    #[tokio::test]
    async fn ingress_handshake_frame_swallowed() {
        let (ig, _cb) = ingress();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Frame>(4);
        let back = FrameSender::anon(tx);
        ig.dispatch(Frame::heartbeat(), &back, "n1").await;
        assert!(rx.try_recv().is_err());
    }

    // ASK payload 畸形（reply_to 前缀坏）→ REPLY_ERR(ProtocolViolation)
    #[tokio::test]
    async fn ingress_ask_malformed_prefix() {
        // 直接验证 split 失败分支（Frame::ask 总是合法前置——构造裸 payload）
        let mut f = Frame::ask(
            3,
            "/user/echo",
            "bin:parrot_remote::TestAsk#v1",
            Bytes::new(),
            None,
        );
        f.payload = Bytes::from_static(b"ab"); // < 4B → MalformedLengths
        assert!(f.split_reply_to().is_err());
        // dispatch 走同分支：回 REPLY_ERR(ProtocolViolation)
        let (ig, _cb) = ingress();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Frame>(4);
        let back = FrameSender::anon(tx);
        ig.dispatch(f, &back, "n1").await;
        let got = rx.recv().await.unwrap();
        assert_eq!(got.header.frame_type, frame_type::REPLY_ERR);
        let (code, _) = decode_err_payload(&got.payload).unwrap();
        assert_eq!(code, ErrCode::ProtocolViolation);
    }

    // local_path 边界：parrot:// 无斜杠尾 → 原样返回
    #[test]
    fn local_path_edge_cases() {
        assert_eq!(local_path("parrot://node-only"), "parrot://node-only");
        assert_eq!(local_path(""), "");
    }

    // ASK 解码失败（未知键）→ REPLY_ERR(UnknownTypeKey)
    #[tokio::test]
    async fn ingress_ask_unknown_key() {
        let (ig, _) = ingress();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Frame>(16);
        let back = FrameSender::anon(tx);
        ig.dispatch(
            Frame::ask(7, "/user/echo", "bin:nowhere::Z#v1", Bytes::new(), None),
            &back,
            "n1",
        )
        .await;
        let f = rx.recv().await.unwrap();
        let (code, _) = decode_err_payload(&f.payload).unwrap();
        assert_eq!(code, ErrCode::UnknownTypeKey);
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_reorder_registration_uses_one_queue() {
        let (ingress, _) = recording_ingress();
        let barrier = Arc::new(std::sync::Barrier::new(16));
        let handles: Vec<_> = (0..16)
            .map(|_| {
                let ingress = ingress.clone();
                let barrier = barrier.clone();
                let runtime = tokio::runtime::Handle::current();
                std::thread::spawn(move || {
                    let _runtime = runtime.enter();
                    barrier.wait();
                    ingress.reorder_tx_of("concurrent-source").unwrap()
                })
            })
            .collect();
        let senders: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        assert!(
            senders
                .iter()
                .all(|sender| sender.same_channel(&senders[0])),
            "concurrent dispatch created multiple FIFO streams for one source"
        );
        ingress.close();
        ingress.wait_closed().await;
    }

    #[tokio::test(start_paused = true)]
    async fn idle_reorder_keeps_queue_held_by_dispatcher() {
        let (ingress, sink) = recording_ingress();
        let tx = ingress.reorder_tx_of("idle-held").unwrap();
        tokio::task::yield_now().await;
        tokio::time::advance(std::time::Duration::from_secs(31)).await;
        tokio::task::yield_now().await;
        assert!(
            !tx.is_closed(),
            "idle GC invalidated a dispatcher-held sender"
        );
        tx.send(ingress.charge_reorder(seq_tell(1, 1)).unwrap())
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while sink.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(*sink.lock().unwrap(), vec![1]);
        drop(tx);
        ingress.close();
        ingress.wait_closed().await;
    }

    #[tokio::test]
    async fn retired_reorder_registration_cannot_remove_replacement() {
        let (ingress, _) = recording_ingress();
        let (old, _old_rx) = tokio::sync::mpsc::channel(1);
        let old_registration = ReorderRegistration {
            map: Arc::downgrade(&ingress.reorder_tx),
            source: "same-source".into(),
            sender: old.downgrade(),
            _stream: ingress.reorder_budget.stream().unwrap(),
        };
        let replacement = ingress.reorder_tx_of("same-source").unwrap();
        drop(old_registration);
        let current = ingress.reorder_tx_of("same-source").unwrap();
        assert!(current.same_channel(&replacement));
        ingress.close();
        ingress.wait_closed().await;
    }

    #[tokio::test]
    async fn node_reorder_duplicate_late_and_contiguous_charges_are_released() {
        let (ingress, sink) = recording_ingress_with_limits(2, 3, 4096);
        let (sender, _rx) = tokio::sync::mpsc::channel(4);
        let back = FrameSender::anon(sender);
        ingress.dispatch(seq_tell(2, 2), &back, "source").await;
        ingress.dispatch(seq_tell(9, 2), &back, "source").await;
        let tx = ingress.reorder_tx_of("source").unwrap();
        reorder_queue_consumed(&tx).await;
        let bytes = seq_tell(2, 2)
            .validate_size(crate::frame::MAX_FRAME_LEN)
            .unwrap() as usize
            + 4;
        assert_eq!(ingress.reorder_budget.usage(), (1, 1, bytes));
        ingress.dispatch(seq_tell(1, 1), &back, "source").await;
        reorder_queue_consumed(&tx).await;
        assert_eq!(*sink.lock().unwrap(), vec![1, 2]);
        assert_eq!(ingress.reorder_budget.usage(), (1, 0, 0));
        ingress.dispatch(seq_tell(9, 1), &back, "source").await;
        reorder_queue_consumed(&tx).await;
        assert_eq!(*sink.lock().unwrap(), vec![1, 2]);
        assert_eq!(ingress.reorder_budget.usage(), (1, 0, 0));
        ingress.close();
        ingress.wait_closed().await;
        assert_eq!(ingress.reorder_budget.usage(), (0, 0, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn node_reorder_gap_and_overflow_flush_return_encoded_charges() {
        let (ingress, sink) = recording_ingress_with_limits(2, 4, 4096);
        ingress.set_reorder_knobs(Duration::from_millis(100), 1);
        let (sender, _rx) = tokio::sync::mpsc::channel(4);
        let back = FrameSender::anon(sender);
        ingress.dispatch(seq_tell(3, 3), &back, "source").await;
        ingress.dispatch(seq_tell(4, 4), &back, "source").await;
        let tx = ingress.reorder_tx_of("source").unwrap();
        reorder_queue_consumed(&tx).await;
        assert_eq!(*sink.lock().unwrap(), vec![3, 4]);
        assert_eq!(ingress.reorder_budget.usage(), (1, 0, 0));
        ingress.dispatch(seq_tell(6, 6), &back, "source").await;
        reorder_queue_consumed(&tx).await;
        tokio::time::advance(Duration::from_millis(101)).await;
        tokio::task::yield_now().await;
        assert_eq!(*sink.lock().unwrap(), vec![3, 4, 6]);
        assert_eq!(ingress.reorder_budget.usage(), (1, 0, 0));
        ingress.close();
        ingress.wait_closed().await;
        assert_eq!(ingress.reorder_budget.usage(), (0, 0, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn node_reorder_idle_gc_returns_stream_capacity_to_valid_traffic() {
        let (ingress, sink) = recording_ingress_with_limits(1, 4, 4096);
        let (sender, _rx) = tokio::sync::mpsc::channel(4);
        let back = FrameSender::anon(sender);
        ingress.dispatch(seq_tell(1, 1), &back, "source").await;
        let tx = ingress.reorder_tx_of("source").unwrap();
        reorder_queue_consumed(&tx).await;
        drop(tx);
        let (sender, _rx2) = tokio::sync::mpsc::channel(4);
        let overflow = FrameSender::anon(sender);
        ingress
            .dispatch(seq_tell(2, 1), &overflow, "overflow")
            .await;
        assert!(overflow.is_closed());
        assert!(!back.is_closed());
        assert_eq!(ingress.reorder_budget.usage(), (1, 0, 0));
        tokio::time::advance(Duration::from_secs(31)).await;
        tokio::task::yield_now().await;
        assert_eq!(ingress.reorder_budget.usage(), (0, 0, 0));
        ingress.dispatch(seq_tell(3, 1), &back, "next-source").await;
        let tx = ingress.reorder_tx_of("next-source").unwrap();
        reorder_queue_consumed(&tx).await;
        assert_eq!(*sink.lock().unwrap(), vec![1, 3]);
        assert!(!back.is_closed());
        ingress.close();
        ingress.wait_closed().await;
    }

    #[tokio::test]
    async fn node_reorder_close_reclaims_all_queued_and_buffered_frames() {
        let (ingress, _) = recording_ingress_with_limits(2, 8, 4096);
        let (sender, _rx) = tokio::sync::mpsc::channel(4);
        let back = FrameSender::anon(sender);
        for source in ["one", "two"] {
            for seq in 2..5 {
                ingress
                    .dispatch(seq_tell(seq as u64, seq), &back, source)
                    .await;
            }
        }
        assert_eq!(ingress.reorder_budget.usage().0, 2);
        assert_eq!(ingress.reorder_budget.usage().1, 6);
        ingress.close();
        ingress.wait_closed().await;
        assert_eq!(ingress.reorder_budget.usage(), (0, 0, 0));
    }
}
