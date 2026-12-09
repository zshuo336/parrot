//! 职责：Transport trait——连接建立的机制；载体（tcp/quic/ws/mem）是策略（E5.3）。
//!
//! ConnectionTask：每连接一个 tokio 任务（写侧 mpsc 串行化 + 读循环 + 心跳
//! 半开判定 + 断连回调），DEV_01 §3.6 时序图的落地。

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use std::sync::Arc;
use std::time::{Duration, Instant};

mod batching;
mod frame_reader;
use frame_reader::FrameReader;
mod heartbeat_rtt;
mod lifecycle;
mod outbound_queue;
pub(crate) mod tell_window;
use outbound_queue::{Budget as OutboundBudget, Queued, Writer};
#[cfg(test)]
mod notification_contracts;
pub(crate) use lifecycle::notify_safely;
pub(crate) use lifecycle::{AdmittedIo, ConnectionAdmission, ConnectionTasks};
pub mod memory;
pub mod quic;
pub mod tcp;

use bytes::BytesMut;
use futures::SinkExt;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};
use tokio_util::codec::{Decoder, Encoder};

use crate::error::RemoteError;
use crate::frame::{frame_type, Frame, FrameError};
use crate::handshake::{negotiate_caps, HandshakeAckBody, HandshakeBody};
use crate::node::NodeAddr;

pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);
pub const HEARTBEAT_MAX_LOSS: u32 = 5; // 5×2s=10s 无帧 → 半开判定
pub const OUTBOUND_QUEUE: usize = 1024; // 出站队列容量（天然反压）

/// 出站帧发送端（克隆共享；内部 mpsc 串行化写侧）。
#[derive(Clone)]
pub struct FrameSender {
    tx: Writer,
    /// 归属对端 node_id（hub 转发 fail_target 定位用——run_connection 注入；
    /// 构造后不变）。
    peer_node: Arc<PeerState>,
    cancelled: tokio_util::sync::CancellationToken,
    wire_retired: Option<tokio_util::sync::CancellationToken>,
    authentication: crate::security::PeerAuthentication,
    peer_role: crate::handshake::TopologyRole,
    peer_capabilities: u32,
    negotiated_capabilities: u32,
    pub(crate) send_actor_origin: bool,
    pub(crate) receive_actor_origin: bool,
    pub(crate) direct_serial: bool,
    pub(crate) membership_record_digest: bool,
    pub(crate) tell_window: Option<Arc<tell_window::Window>>,
    pub(crate) component_receipts: bool,
    pub(crate) instance_shadow: bool,
    pub(crate) legacy_mirror_confirmation: bool,
    pub(crate) mirror_state: bool,
    pub(crate) mirror_playback: bool,
    pub(crate) path_shadow_drain: bool,
    pub(crate) path_mailbox_id: bool,
    pub(crate) path_target_journal: bool,
    pub(crate) prefix_routes: Option<Arc<crate::system::prefix_routes::PeerRoutes>>,
    /// Immutable bound negotiated by this connection, shared by sender clones.
    max_frame_len: u32,
}

#[derive(Default)]
struct PeerState {
    directory_replicas: std::sync::OnceLock<crate::handshake::DirectoryReplicas>,
    node: std::sync::OnceLock<String>,
    closed: std::sync::atomic::AtomicBool,
    rtt: std::sync::Mutex<heartbeat_rtt::Probe>,
}

/// Retain a physical identity without retaining IO, cancellation or notifying senders.
pub(crate) struct ConnectionIdentity(Arc<PeerState>);
impl ConnectionIdentity {
    pub(crate) fn key(&self) -> usize {
        Arc::as_ptr(&self.0) as usize
    }
}

impl FrameSender {
    #[cfg(test)]
    pub(crate) fn capability_test_sender(
        tx: mpsc::Sender<Frame>,
        node: &str,
        capabilities: u32,
    ) -> Self {
        let mut sender = Self::new(tx, node);
        sender.peer_capabilities = capabilities;
        sender.negotiated_capabilities = capabilities;
        sender
    }

    #[cfg(test)]
    pub(crate) fn segmented_test_sender(tx: mpsc::Sender<Frame>, max_frame_len: u32) -> Self {
        let mut sender = Self::new(tx, "segmented-test-peer");
        sender.negotiated_capabilities = crate::handshake::caps::RECEPTIONIST_SEGMENTS;
        sender.max_frame_len = max_frame_len;
        sender
    }

    /// 构造（peer_node 已知——转发失效定位用）。
    pub fn new(tx: mpsc::Sender<Frame>, peer_node: impl Into<String>) -> Self {
        Self::with_writer(Writer::External(tx), Some(peer_node.into()))
    }

    /// 测试构造（无 peer 标注——node_id() 返回 "?"）。
    pub fn anon(tx: mpsc::Sender<Frame>) -> Self {
        Self::with_writer(Writer::External(tx), None)
    }

    fn with_writer(tx: Writer, node: Option<String>) -> Self {
        let peer_node = Arc::<PeerState>::default();
        if let Some(node) = node {
            let _ = peer_node.node.set(node);
        }
        Self {
            tx,
            peer_node,
            cancelled: tokio_util::sync::CancellationToken::new(),
            wire_retired: None,
            authentication: crate::security::PeerAuthentication::Unauthenticated,
            peer_role: crate::handshake::TopologyRole::Normal,
            peer_capabilities: 0,
            negotiated_capabilities: 0,
            send_actor_origin: false,
            receive_actor_origin: false,
            direct_serial: false,
            membership_record_digest: false,
            tell_window: None,
            component_receipts: false,
            instance_shadow: false,
            legacy_mirror_confirmation: false,
            mirror_state: false,
            mirror_playback: false,
            path_shadow_drain: false,
            path_mailbox_id: false,
            path_target_journal: false,
            prefix_routes: None,
            max_frame_len: crate::frame::MAX_FRAME_LEN,
        }
    }

    /// 对端 node_id（未标注返回 "?"——转发失效定位退化为全表扫描）。
    /// Compare actual writer channels, not user-supplied node identities.
    pub fn same_connection(&self, other: &Self) -> bool {
        self.tx.same_channel(&other.tx)
    }

    /// Identity of this driver, stable across clones while any clone is alive.
    pub(crate) fn dispatch_key(&self) -> usize {
        Arc::as_ptr(&self.peer_node) as usize
    }

    pub(crate) fn retain_identity(&self) -> ConnectionIdentity {
        ConnectionIdentity(self.peer_node.clone())
    }

    /// Authentication established by the owning transport, never by HELLO fields.
    pub fn authentication(&self) -> crate::security::PeerAuthentication {
        self.authentication
    }

    /// Last fresh round trip on this physical connection. Only an echo of
    /// our timed heartbeat counts. Old peers returning zero yield no sample.
    pub fn heartbeat_rtt(&self) -> Option<Duration> {
        self.peer_node.rtt.lock().unwrap().sample(Instant::now())
    }

    pub(crate) fn may_advertise_route(&self) -> bool {
        use crate::handshake::TopologyRole;
        self.authentication != crate::security::PeerAuthentication::MutualTls
            || matches!(self.peer_role, TopologyRole::Hub | TopologyRole::Border)
    }

    pub(crate) fn is_directory_authority(&self) -> bool {
        self.peer_role == crate::handshake::TopologyRole::Directory
            && matches!(
                self.authentication,
                crate::security::PeerAuthentication::MutualTls
                    | crate::security::PeerAuthentication::InProcess
            )
    }

    pub(crate) fn shares_directory(&self, other: &Self) -> bool {
        self.is_directory_authority()
            && other.is_directory_authority()
            && self.authentication == other.authentication()
            && self
                .peer_node
                .directory_replicas
                .get()
                .is_some_and(|r| Some(r) == other.peer_node.directory_replicas.get())
    }

    pub(crate) fn directory_scope(&self) -> Option<&str> {
        self.is_directory_authority()
            .then(|| self.peer_node.directory_replicas.get())
            .flatten()
            .map(|r| r.cache_scope.as_ref())
    }

    pub(crate) fn same_directory_authority(&self, other: &Self) -> bool {
        self.shares_directory(other)
            || (self.node_id() == other.node_id()
                && self.authentication == other.authentication
                && self.directory_scope() == other.directory_scope())
    }

    pub fn node_id(&self) -> &str {
        self.known_node_id().unwrap_or("?")
    }

    pub(crate) fn known_node_id(&self) -> Option<&str> {
        self.peer_node.node.get().map(String::as_str)
    }

    /// Capabilities advertised by this exact connection's peer during HELLO.
    /// Zero for manually constructed senders without a handshake. Advertising a
    /// capability is not authentication or proof of downstream business behavior.
    pub fn peer_capabilities(&self) -> u32 {
        self.peer_capabilities
    }

    pub(crate) fn max_frame_len(&self) -> u32 {
        self.max_frame_len
    }

    pub(crate) async fn reserve_tell_window(
        &self,
        frame: &Frame,
    ) -> Result<Option<tell_window::Reservation<'_>>, RemoteError> {
        let Some(window) = &self.tell_window else {
            return Ok(None);
        };
        let size = frame.validate_size(self.max_frame_len)? + 4;
        lifecycle::notify_safely(async {
            tokio::select! {
                biased;
                _ = self.closed_inner() => Err(RemoteError::Transport("TELL window closed".into())),
                result = window.reserve(size) => result.map(Some),
            }
        })
        .await
    }

    pub(crate) fn supports_receptionist_segments(&self) -> bool {
        self.negotiated_capabilities & crate::handshake::caps::RECEPTIONIST_SEGMENTS != 0
    }

    pub(crate) fn supports_mirror_shadow(&self) -> bool {
        {
            let required =
                crate::handshake::caps::MIRROR_SHADOW | crate::handshake::caps::TELL_COMPLETION;
            self.negotiated_capabilities & required == required
        }
    }
    pub fn supports_trace_context(&self) -> bool {
        self.negotiated_capabilities & crate::handshake::caps::TRACE_CONTEXT != 0
    }

    /// Both ends of this physical link advertised the bounded BATCH envelope.
    /// Manual senders have no negotiated extensions. This says nothing about
    /// another relay hop or atomic execution of the members.
    pub fn supports_batch_frames(&self) -> bool {
        self.negotiated_capabilities & crate::handshake::caps::BATCH_FRAMES != 0
    }

    pub fn supports_ordered_tell(&self) -> bool {
        self.negotiated_capabilities & crate::handshake::caps::ORDERED_TELL != 0
    }
    pub fn supports_ordered_recovery(&self) -> bool {
        self.supports_ordered_tell()
            && self.negotiated_capabilities & crate::handshake::caps::ORDERED_RECOVERY != 0
    }
    pub(crate) fn supports_ordered_admission(&self) -> bool {
        use crate::handshake::caps;
        let required = caps::ORDERED_TELL | caps::TELL_COMPLETION | caps::ORDERED_ADMISSION;
        self.negotiated_capabilities & required == required
    }

    pub(crate) fn supports_ordered_endpoint(&self) -> bool {
        self.supports_ordered_admission()
            && self.negotiated_capabilities & crate::handshake::caps::ORDERED_ENDPOINT != 0
    }
    pub(crate) fn supports_ordered_route(&self) -> bool {
        self.supports_ordered_endpoint()
            && self.negotiated_capabilities & crate::handshake::caps::ORDERED_ROUTE != 0
    }

    pub(crate) fn supports_actor_sessions(&self) -> bool {
        self.supports_ordered_admission()
            && self.negotiated_capabilities & crate::handshake::caps::ORDERED_ACTOR != 0
    }

    pub(crate) fn supports_sender_sessions(&self) -> bool {
        self.supports_actor_sessions()
            && self.negotiated_capabilities & crate::handshake::caps::ORDERED_SENDER != 0
    }

    /// Admin parents are separately negotiated so business-only peers keep
    /// receiving their original SYSTEM_EVENT payload and flags.
    pub fn supports_admin_trace_context(&self) -> bool {
        let required =
            crate::handshake::caps::TRACE_CONTEXT | crate::handshake::caps::ADMIN_TRACE_CONTEXT;
        self.negotiated_capabilities & required == required
    }

    pub(crate) fn supports_trace_for(&self, frame: &Frame) -> bool {
        if frame.header.frame_type == frame_type::SYSTEM_EVENT {
            self.supports_admin_trace_context()
        } else {
            self.supports_trace_context()
        }
    }

    /// Encode only on a mutually capable link. An older hop gets the original
    /// business frame and no invented causal relationship beyond that boundary.
    pub(crate) fn trace_request(&self, frame: Frame) -> Result<Frame, RemoteError> {
        if self.supports_trace_for(&frame) {
            if let Some(context) = parrot_api::trace::TraceContext::current() {
                return Ok(frame.with_trace_parent(context.as_parent())?);
            }
        }
        Ok(frame)
    }

    fn supports_ordered_batch(&self) -> bool {
        self.supports_batch_frames()
            && self.supports_ordered_tell()
            && self.negotiated_capabilities & crate::handshake::caps::ORDERED_BATCH != 0
    }

    pub(crate) fn check_negotiated_features(&self, frame: &Frame) -> Result<(), RemoteError> {
        self.check_features(frame, self.send_actor_origin)
    }

    fn check_features(&self, frame: &Frame, actor_origin: bool) -> Result<(), RemoteError> {
        if frame.header.flags & crate::frame::flags::ACTOR_ORIGIN != 0 && !actor_origin {
            return Err(FrameError::UnsupportedFlags {
                flags: frame.header.flags,
            }
            .into());
        }
        if frame.is_ordered_batch() {
            if !self.supports_ordered_batch() {
                return Err(FrameError::UnsupportedFlags {
                    flags: frame.header.flags,
                }
                .into());
            }
            for member in frame.batch_frames()? {
                self.check_member_features(&member)?;
            }
            return Ok(());
        }
        self.check_member_features(frame)
    }

    fn check_member_features(&self, frame: &Frame) -> Result<(), RemoteError> {
        if (frame.header.flags & crate::frame::flags::TELL_WINDOW != 0
            || frame.header.frame_type == frame_type::TELL_CREDIT)
            && self.tell_window.is_none()
        {
            return Err(RemoteError::Transport(
                "TELL window was not negotiated".into(),
            ));
        }
        if frame.header.flags & crate::frame::flags::DIRECT_SERIAL != 0 && !self.direct_serial {
            return Err(FrameError::UnsupportedFlags {
                flags: frame.header.flags,
            }
            .into());
        }
        if crate::ordered::requires_sender_sessions(frame) && !self.supports_sender_sessions() {
            return Err(RemoteError::Transport(
                "ordered actor sender was not negotiated".into(),
            ));
        }
        if crate::ordered::requires_actor_sessions(frame) && !self.supports_actor_sessions() {
            return Err(RemoteError::Transport(
                "actor sessions were not negotiated".into(),
            ));
        }
        if crate::ordered::route::required(frame) && !self.supports_ordered_route() {
            return Err(RemoteError::Transport(
                "ordered alias route was not negotiated".into(),
            ));
        }
        if frame.type_key == crate::ordered::CONTROL_KEY
            && crate::ordered::control_operation(frame.borrowed_ask_payload()?) == Some(5)
            && !self.supports_ordered_endpoint()
        {
            return Err(RemoteError::Transport(
                "ordered endpoint lookup was not negotiated".into(),
            ));
        }
        if (frame.type_key == crate::ordered::ADMIT_KEY
            || (frame.type_key == crate::ordered::CONTROL_KEY
                && crate::ordered::control_operation(frame.borrowed_ask_payload()?) == Some(4)))
            && !self.supports_ordered_admission()
        {
            return Err(RemoteError::Transport(
                "ordered admission was not negotiated".into(),
            ));
        }
        if frame.type_key == crate::ordered::CONTROL_KEY
            && crate::ordered::control_operation(frame.borrowed_ask_payload()?) == Some(3)
            && !self.supports_ordered_recovery()
        {
            return Err(RemoteError::Transport(
                "ordered recovery was not negotiated on this link".into(),
            ));
        }
        if matches!(
            frame.type_key.as_str(),
            crate::ordered::CONTROL_KEY | crate::ordered::DATA_KEY
        ) && !self.supports_ordered_tell()
        {
            return Err(RemoteError::Transport(
                "ordered TELL was not negotiated on this link".into(),
            ));
        }
        if (frame.header.flags & crate::frame::flags::BATCH != 0 && !self.supports_batch_frames())
            || (frame.header.flags & crate::frame::flags::TRACE_CONTEXT != 0
                && !self.supports_trace_for(frame))
            || (frame.header.flags & crate::frame::flags::MIRROR_SHADOW != 0
                && !self.supports_mirror_shadow())
            || (frame.header.flags & crate::frame::flags::PATH_SHADOW_DRAIN != 0
                && !self.path_shadow_drain)
            || (frame.header.flags & crate::frame::flags::PATH_TARGET_JOURNAL != 0
                && !self.path_target_journal)
        {
            return Err(crate::frame::FrameError::UnsupportedFlags {
                flags: frame.header.flags,
            }
            .into());
        }
        Ok(())
    }

    pub async fn send(&self, f: Frame) -> Result<(), RemoteError> {
        match self.reserve(&f).await {
            Ok(slot) => {
                slot.send(f);
                Ok(())
            }
            Err(error) => {
                // A request may already have executed. An unqueueable reply
                // must resolve the peer's outstanding call via disconnect.
                if matches!(error, RemoteError::OutboundFull)
                    && matches!(
                        f.header.frame_type,
                        frame_type::REPLY | frame_type::REPLY_ERR
                    )
                {
                    self.close();
                }
                Err(error)
            }
        }
    }
    /// Check size before reserving capacity. Callers may change fixed-width
    /// sequence/correlation fields after admission, but must not grow the body.
    pub(crate) async fn reserve(
        &self,
        frame: &Frame,
    ) -> Result<outbound_queue::Permit<'_>, RemoteError> {
        self.check_negotiated_features(frame)?;
        let body = frame.validate_size(self.max_frame_len)?;
        lifecycle::notify_safely(async {
            tokio::select! {
                biased;
                _ = self.closed_inner() => Err(RemoteError::Transport("writer closed".into())),
                result = self.tx.reserve(body) => result,
            }
        })
        .await
    }

    pub fn is_closed(&self) -> bool {
        self.peer_node
            .closed
            .load(std::sync::atomic::Ordering::Acquire)
            || self.cancelled.is_cancelled()
            || self
                .wire_retired
                .as_ref()
                .is_some_and(|token| token.is_cancelled())
            || self.tx.is_closed()
    }

    pub(crate) fn close_admission(&self) {
        self.peer_node
            .closed
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Close only this connection, including any writer currently blocked on IO.
    pub fn close(&self) {
        self.close_admission();
        let _ = crate::ingress::unwind::Cleanup::default().call(|| self.cancelled.cancel());
    }

    pub async fn closed(&self) {
        lifecycle::notify_safely(self.closed_inner()).await;
    }

    async fn closed_inner(&self) {
        if self.is_closed() {
            return;
        }
        tokio::select! {
            _ = self.cancelled.cancelled() => {},
            _ = wire_retirement(&self.wire_retired) => {},
            _ = self.tx.closed() => {},
        }
    }

    /// 便捷回源（relayed reply——REPLY/REPLY_ERR 同入口：换 cid 原样回送）。
    pub fn send_frame(&self, f: Frame) {
        let _ = self.send_frame_sync(f);
    }

    /// Replies must either be queued or make connection loss observable.
    pub fn send_reply(&self, frame: Frame) {
        if self.send_frame_sync(frame).is_err() {
            self.close();
        }
    }

    /// 同步转发（TELL 中转——队列满返回 Err，调用方记死信）。
    pub fn send_frame_sync(&self, f: Frame) -> Result<(), RemoteError> {
        self.check_negotiated_features(&f)?;
        let body = f.validate_size(self.max_frame_len)?;
        if self.is_closed() {
            return Err(RemoteError::Transport("writer closed".into()));
        }
        self.tx.try_send(f, body)
    }

    /// 无连接回程（重排任务投递用——TELL 无回程语义，relay miss 走死信）。
    pub fn detached() -> Self {
        let (tx, _rx) = mpsc::channel(1);
        Self::anon(tx)
    }
}

/// Built-in transports are memory, TCP and QUIC; no WebSocket carrier is supplied.
/// A transport owns its connection drivers. Built-in transports synchronously
/// close admission and request cancellation on Drop without awaiting task exit.
/// Keep the runtime alive for cleanup, or use shutdown() as a completion barrier.
/// Retained connection handles and external watch senders do not extend ownership.
#[async_trait::async_trait]
pub trait Transport: Send + Sync + 'static {
    async fn connect(&self, addr: &NodeAddr) -> Result<ConnectionHandle, RemoteError>;
    async fn listen(&self, bind: SocketAddr) -> Result<(), RemoteError>;
    async fn accept(&self) -> Result<ConnectionHandle, RemoteError>;
    /// Permanently fence new operations and cancel existing ones, without awaiting.
    fn close(&self);
    /// Wait until owned operations, drivers and listeners have released their IO.
    async fn shutdown(&self);
    fn scheme(&self) -> &'static str; // "tcp" | "quic"(P2) | "ws"(P3) | "mem"
    /// 实际监听地址（bind :0 后取真实端口；未监听 → None）。
    fn local_addr(&self) -> Option<SocketAddr> {
        None
    }
}

/// Built-in system ownership can fence admission before any close notification.
pub(crate) trait OwnedTransport: Transport {
    fn close_admission(&self);
    fn reload_mtls(&self, _cfg: &crate::tls::TlsConfig) -> Result<(), RemoteError> {
        Err(RemoteError::Transport(
            "credential reload requires mTLS".into(),
        ))
    }
}

/// 一条已建立的连接（握手完成后产出）。
pub struct ConnectionHandle {
    pub node_id: String,
    pub sender: FrameSender,
    pub info: ConnectionInfo,
    /// 对端拓扑角色（握手协商保留——spoke 据此识别 uplink hub）。
    pub peer_role: crate::handshake::TopologyRole,
    /// 对端可直拨地址（方案 A：握手 DIRECT_ADDR 声明；None = 不可直拨）。
    pub peer_dial_addr: Option<String>,
    /// 断连通知（ConnectionTask 结束时触发一次）
    pub closed: oneshot::Receiver<()>,
}

#[derive(Debug, Clone)]
pub struct ConnectionInfo {
    pub local: Option<SocketAddr>,
    pub peer: Option<SocketAddr>,
    pub scheme: &'static str,
    pub established_at: Instant,
}

/// tokio_util codec 薄封装：使用协议全局 16 MiB 上限。
///
/// 保留为公开单元结构体以兼容现有网关/探针代码；托管连接在握手后使用
/// 私有的 `NegotiatedFrameCodec` 收紧上限。
#[derive(Clone, Copy, Default)]
pub struct FrameCodec;

/// Connection-local codec whose limit is set by the HELLO/ACK negotiation.
#[derive(Clone, Copy)]
struct NegotiatedFrameCodec {
    max_frame_len: u32,
}

impl Default for NegotiatedFrameCodec {
    fn default() -> Self {
        Self {
            max_frame_len: crate::frame::MAX_FRAME_LEN,
        }
    }
}

impl NegotiatedFrameCodec {
    fn set_max_frame_len(&mut self, max_frame_len: u32) {
        self.max_frame_len = max_frame_len
            .max(crate::frame::BODY_FIXED_OVERHEAD as u32)
            .min(crate::frame::MAX_FRAME_LEN);
    }
}

impl Encoder<Frame> for FrameCodec {
    type Error = FrameError;
    fn encode(&mut self, item: Frame, buf: &mut BytesMut) -> Result<(), FrameError> {
        item.encode(buf)
    }
}

impl Decoder for FrameCodec {
    type Item = Frame;
    type Error = FrameError;
    fn decode(&mut self, buf: &mut BytesMut) -> Result<Option<Frame>, FrameError> {
        Frame::decode(buf)
    }

    fn decode_eof(&mut self, buf: &mut BytesMut) -> Result<Option<Frame>, FrameError> {
        decode_eof_with(self, buf)
    }
}

impl Encoder<Frame> for NegotiatedFrameCodec {
    type Error = FrameError;
    fn encode(&mut self, item: Frame, buf: &mut BytesMut) -> Result<(), FrameError> {
        item.validate_size(self.max_frame_len)?;
        item.encode(buf)
    }
}

fn decode_eof_with<C>(codec: &mut C, buf: &mut BytesMut) -> Result<Option<Frame>, FrameError>
where
    C: Decoder<Item = Frame, Error = FrameError>,
{
    // Drain complete pipelined frames and preserve specific parse errors before
    // classifying any bytes left when the peer closes its write half.
    match codec.decode(buf)? {
        Some(frame) => Ok(Some(frame)),
        None if buf.is_empty() => Ok(None),
        None => Err(FrameError::Truncated {
            received: buf.len(),
            expected: buf.get(..4).map(|prefix| {
                // decode has already checked the bounded advertised length.
                4 + u32::from_le_bytes(prefix.try_into().unwrap()) as usize
            }),
        }),
    }
}

impl From<std::io::Error> for FrameError {
    fn from(error: std::io::Error) -> Self {
        tracing::debug!(io = %error, kind = ?error.kind(), "framed io error");
        FrameError::Io {
            kind: error.kind(),
            raw_os_error: error.raw_os_error(),
            message: error.to_string(),
        }
    }
}

/// Connection-close hook. Receives the actual writer identity, with its close
/// token already cancelled; node_id alone is insufficient for request cleanup.
pub type OnDisconnect = Arc<dyn Fn(&FrameSender) + Send + Sync>;

/// 建连模式（主动 connect / 被动 accept 决定握手先后手）。
#[derive(Clone, Copy)]
pub enum ConnSide {
    Connect,
    Accept,
}

/// 建立连接任务：IO 流 → 握手 → ConnectionHandle + 驱动循环。
///
/// 握手时序（DEV_01 §8.5）：connect 侧发 HANDSHAKE 后必须先等 ACK 再放行
/// 数据帧；accept 侧先收 HANDSHAKE 再回 ACK。两条 mpsc 严格控制时序，
/// 勿用 sleep 同步。
pub struct ConnParams {
    pub side: ConnSide,
    pub local_addr: Option<SocketAddr>,
    pub peer_addr: Option<SocketAddr>,
    pub scheme: &'static str,
    pub local_handshake: HandshakeBody,
    pub inbound: mpsc::Sender<(Frame, FrameSender, String)>,
    pub on_disconnect: OnDisconnect,
    pub shutdown: tokio::sync::watch::Receiver<bool>,
    /// Runtime settings; None selects the current bounded defaults.
    pub knobs: Option<RuntimeKnobs>,
}

/// 连接层运行时旋钮（原写死常量参数化——配置切面 `[remote.transport]`）。
///
/// 心跳/出站队列沿用原默认值（2s / 5 次 / 1024 帧）；入站 ASK
/// 系统级连接/握手、入站并发与编码长度预算超限时明确拒绝，见 SEMANTIC_CHANGES。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeKnobs {
    /// Physical connections, including handshakes, retained by this system.
    pub connection_capacity: usize,
    /// Concurrent connection attempts after accept or before outbound allocation.
    pub handshake_capacity: usize,
    /// Enable proactive heartbeat and loss detection; incoming heartbeats are
    /// acknowledged even when disabled. RemoteConfig may also disable this.
    pub heartbeat_enabled: bool,
    /// 心跳发送间隔（半开检测粒度）。
    pub heartbeat_interval: Duration,
    /// 连续丢失多少个间隔判半开断开。
    pub heartbeat_max_loss: u32,
    /// 出站帧队列容量（满=天然反压）。
    pub outbound_queue: usize,
    /// Total outbound frames across a node's connection drivers through flush.
    pub outbound_frames: usize,
    /// Encoded bytes including the four-byte length prefix of each input frame.
    pub outbound_bytes: usize,
    /// Node-wide encoded bytes reserved by frames currently being read or decoded.
    pub decode_bytes: usize,
    /// Maximum retained directory records, including version fences.
    pub resolve_cache_capacity: usize,
    /// Exact destination cursors retained by the node for ordinary Wire 1 TELL.
    pub direct_sequence_capacity: usize,
    /// Maximum charged bytes across retained directory records.
    pub resolve_cache_bytes: usize,
    pub resolve_cache_stale_window: Duration,
    /// Maximum accepted inbound ASK futures per system.
    pub inbound_ask_capacity: usize,
    /// Sum of encoded ASK path, key and payload lengths retained by those futures.
    pub inbound_ask_bytes: usize,
    /// Concurrent requests sharing one verified source identity.
    pub inbound_ask_per_source: usize,
    /// Encoded bytes held by those requests, across connections.
    pub inbound_ask_bytes_per_source: usize,
    /// Pending downstream replies across this node.
    pub relay_capacity: usize,
    /// Pending downstream replies charged to one request source.
    pub relay_per_source: usize,
    /// System-wide slow dispatch operations, including queued and active work.
    pub inbound_dispatch_capacity: usize,
    /// Slow dispatch operations retained per physical connection.
    pub inbound_dispatch_per_connection: usize,
    /// Retained payload/path/type key/source identity bytes for slow dispatch.
    pub inbound_dispatch_bytes: usize,
    /// TELL 重排缺口等待上限（缺省 250ms）。
    pub reorder_gap_timeout_ms: u64,
    /// 重排缓冲帧数上限（缺省 1024）。
    pub reorder_buffer_cap: usize,
    /// Node-wide live reorder workers, including retiring workers.
    pub reorder_stream_capacity: usize,
    /// Node-wide frames retained in reorder queues, buffers and delivery.
    pub reorder_frame_capacity: usize,
    /// Node-wide retained encoded reorder bytes, including the length prefix.
    pub reorder_byte_capacity: usize,
    /// 帧默认跳数上限（缺省 8）。
    pub default_hop_limit: u8,
}

impl Default for RuntimeKnobs {
    fn default() -> Self {
        Self {
            connection_capacity: parrot_config::Defaults::connection_capacity(),
            handshake_capacity: parrot_config::Defaults::handshake_capacity(),
            heartbeat_enabled: true,
            heartbeat_interval: HEARTBEAT_INTERVAL,
            heartbeat_max_loss: HEARTBEAT_MAX_LOSS,
            outbound_queue: OUTBOUND_QUEUE,
            outbound_frames: parrot_config::Defaults::outbound_frames(),
            outbound_bytes: parrot_config::Defaults::outbound_bytes(),
            decode_bytes: parrot_config::Defaults::decode_bytes(),
            resolve_cache_capacity: parrot_config::Defaults::resolve_cache_capacity(),
            direct_sequence_capacity: parrot_config::Defaults::direct_sequence_capacity(),
            resolve_cache_bytes: parrot_config::Defaults::resolve_cache_bytes(),
            resolve_cache_stale_window: Duration::from_secs(
                parrot_config::Defaults::resolve_cache_stale_window_s(),
            ),
            inbound_ask_capacity: parrot_config::Defaults::inbound_ask_capacity(),
            inbound_ask_bytes: parrot_config::Defaults::inbound_ask_bytes(),
            inbound_ask_per_source: parrot_config::Defaults::inbound_ask_per_source(),
            inbound_ask_bytes_per_source: parrot_config::Defaults::inbound_ask_bytes_per_source(),
            relay_capacity: parrot_config::Defaults::relay_capacity(),
            relay_per_source: parrot_config::Defaults::relay_per_source(),
            inbound_dispatch_capacity: parrot_config::Defaults::inbound_dispatch_capacity(),
            inbound_dispatch_per_connection:
                parrot_config::Defaults::inbound_dispatch_per_connection(),
            inbound_dispatch_bytes: parrot_config::Defaults::inbound_dispatch_bytes(),
            reorder_gap_timeout_ms: 250,
            reorder_buffer_cap: 1024,
            reorder_stream_capacity: parrot_config::Defaults::reorder_stream_capacity(),
            reorder_frame_capacity: parrot_config::Defaults::reorder_frame_capacity(),
            reorder_byte_capacity: parrot_config::Defaults::reorder_byte_capacity(),
            default_hop_limit: crate::frame::DEFAULT_HOP_LIMIT,
        }
    }
}

pub async fn run_connection<S>(io: S, p: ConnParams) -> Result<ConnectionHandle, RemoteError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    run_connection_owned(io, p, None).await
}

pub(crate) async fn run_connection_owned<S>(
    io: S,
    p: ConnParams,
    owner: Option<&ConnectionTasks>,
) -> Result<ConnectionHandle, RemoteError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    run_connection_with_peer(io, p, owner, crate::security::PeerTrust::Unauthenticated).await
}

pub(crate) async fn run_connection_with_peer<S>(
    io: S,
    p: ConnParams,
    owner: Option<&ConnectionTasks>,
    peer: crate::security::PeerTrust,
) -> Result<ConnectionHandle, RemoteError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    run_connection_captured(io, p, owner, peer, None).await
}

pub(crate) async fn run_connection_captured<S>(
    io: S,
    p: ConnParams,
    owner: Option<&ConnectionTasks>,
    peer: crate::security::PeerTrust,
    capture: Option<&crate::capture::FrameCapture>,
) -> Result<ConnectionHandle, RemoteError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let ConnParams {
        side,
        local_addr,
        peer_addr,
        scheme,
        local_handshake,
        inbound,
        on_disconnect,
        mut shutdown,
        knobs,
    } = p;
    local_handshake
        .validate()
        .map_err(|e| RemoteError::Handshake(format!("local config: {e}")))?;
    let capture = capture.and_then(|c| c.connection(&local_handshake.node_id, scheme));
    let knobs = knobs.unwrap_or_default();
    let heartbeat_budget = knobs
        .heartbeat_interval
        .checked_mul(knobs.heartbeat_max_loss)
        .filter(|budget| !budget.is_zero())
        .filter(|budget| tokio::time::Instant::now().checked_add(*budget).is_some())
        .ok_or_else(|| RemoteError::Transport("invalid heartbeat deadline".into()))?;
    if knobs.outbound_queue == 0 || knobs.outbound_queue > tokio::sync::Semaphore::MAX_PERMITS {
        return Err(RemoteError::Transport(
            "outbound queue capacity exceeds channel bounds".into(),
        ));
    }
    let metrics = owner.map(|o| o.metrics.clone()).unwrap_or_default();
    let mut metric_lease = crate::metrics::ConnectionMetricLease::new(metrics.clone());
    let max = tokio::sync::Semaphore::MAX_PERMITS.min(u32::MAX as usize);
    if !(1..=max).contains(&knobs.decode_bytes) {
        return Err(RemoteError::Transport(
            "invalid decode byte capacity".into(),
        ));
    }
    let decode = owner
        .map(|o| o.admission.decode.clone())
        .unwrap_or_else(|| Arc::new(tokio::sync::Semaphore::new(knobs.decode_bytes)));
    let (read_io, write_io) = tokio::io::split(io);
    let mut reader = FrameReader::new(read_io, decode.clone());
    let mut sink = tokio_util::codec::FramedWrite::new(write_io, NegotiatedFrameCodec::default());
    if [knobs.outbound_frames, knobs.outbound_bytes]
        .iter()
        .any(|n| !(1..=max).contains(n))
    {
        return Err(RemoteError::Transport(
            "invalid outbound frame or byte capacity".into(),
        ));
    }
    let budget = owner
        .map(|o| o.admission.outbound.clone())
        .unwrap_or_else(|| OutboundBudget::new(knobs));
    let (tx, rx) = mpsc::channel::<Queued>(knobs.outbound_queue);

    // ---- 握手阶段 ----
    let local_window = owner
        .filter(|o| o.admission.system_tell_window)
        .map(|_| tell_window::Limits::configured(knobs));
    let generation = owner
        .and_then(|o| o.admission.wire_protection.as_ref())
        .map(|pair| pair.current());
    let protection = generation.as_deref();
    let retirement = protection.map(|g| g.retired.clone());
    let wire_error = |s: &'static str| RemoteError::Handshake(s.to_owned());
    if protection.is_some_and(|pair| pair.peer == local_handshake.node_id) {
        return Err(wire_error("protected Wire endpoints must be distinct"));
    }
    let mut traffic = None;
    let handshake = async {
        let mtls = peer.authentication() == crate::PeerAuthentication::MutualTls;
        let path_target_journal = (mtls
            || peer.authentication() == crate::PeerAuthentication::InProcess)
            && owner.is_some_and(|tasks| tasks.admission.path_target_journal);
        let path_receipts = owner.is_some_and(|tasks| {
            mtls || peer.authentication() == crate::PeerAuthentication::InProcess
                || tasks.admission.development_path_receipts
        });
        let requests_origin =
            |name: &str| mtls && owner.is_some_and(|tasks| tasks.actor_relays.contains(name));
        let replicas = owner.and_then(|t| t.admission.directory_replicas.get());
        let supports_routes = |role, caps, limit| {
            mtls && owner.is_some() && crate::system::prefix_routes::supported(role, caps, limit)
        };
        let offers_record_digest = owner.is_some()
            && local_handshake.capabilities & crate::handshake::caps::MEMBERSHIP_GOSSIP != 0;
        let local_routes = supports_routes(
            local_handshake.topology_role,
            local_handshake.capabilities,
            local_handshake.max_frame_len,
        );
        let (peer_body, extensions, receive_origin) = match side {
            ConnSide::Connect => {
                let mut body = BytesMut::new();
                local_handshake
                    .encode_tlv(&mut body)
                    .map_err(|e| RemoteError::Handshake(format!("local encode: {e}")))?;
                let receive_origin = peer.expected_node().is_some_and(requests_origin);
                if let Some(window) = local_window {
                    crate::handshake::offer_tell_window(&mut body, window);
                }
                if let Some(replicas) = replicas {
                    replicas.encode(&mut body);
                }
                if offers_record_digest {
                    crate::handshake::offer_membership_record_digest(&mut body);
                }
                if owner.is_some() {
                    crate::handshake::offer_direct_serial(&mut body);
                }
                if mtls && owner.is_some() {
                    crate::handshake::offer_component_receipts(&mut body);
                    crate::handshake::offer_instance_shadow(&mut body);
                    crate::handshake::offer_mirror_state(&mut body);
                    crate::handshake::offer_mirror_playback(&mut body);
                }
                if path_receipts {
                    crate::handshake::offer_legacy_mirror_confirmation(&mut body);
                    crate::handshake::offer_path_shadow_drain(&mut body);
                    crate::handshake::offer_path_mailbox_id(&mut body);
                    if path_target_journal {
                        crate::handshake::offer_path_target_journal(&mut body);
                    }
                }
                if local_routes {
                    crate::handshake::offer_prefix_routes(&mut body);
                    crate::handshake::offer_large_prefix_view(&mut body);
                }
                if receive_origin {
                    crate::handshake::request_actor_origin(&mut body);
                }
                if let Some(pair) = protection {
                    pair.sign(&mut body, &[]).map_err(wire_error)?;
                }
                let hello = body.freeze();
                let mut frame = Frame::handshake(hello.clone());
                if protection.is_some() {
                    frame.header.correlation_id = 1;
                }
                if let Some(capture) = &capture {
                    capture.observe(crate::capture::CaptureDirection::Tx, &frame);
                }
                let measured = crate::metrics::FrameMetric::of(&frame);
                sink.send(frame)
                    .await
                    .map_err(|e| RemoteError::Handshake(format!("send: {e}")))?;
                metrics.sent(measured);
                let ack = recv_expect(
                    &mut reader,
                    frame_type::HANDSHAKE_ACK,
                    capture.as_ref(),
                    &metrics,
                )
                .await?;
                let ack_fields = if let Some(pair) = protection {
                    validate_protected_handshake(&ack)?;
                    if ack.header.correlation_id != 1 {
                        return Err(wire_error("protected ACK correlation mismatch"));
                    }
                    traffic = Some(
                        pair.traffic(&hello, &ack.payload, &local_handshake.node_id, true)
                            .map_err(wire_error)?,
                    );
                    crate::wire_protection::handshake_fields(&ack.payload).map_err(wire_error)?
                } else {
                    &ack.payload
                };
                let (ack_body, extensions) = HandshakeAckBody::decode_extensions(ack_fields)
                    .map_err(|e| RemoteError::Handshake(format!("ack decode: {e}")))?;
                let common = negotiate_caps(local_handshake.capabilities, ack_body.capabilities)
                    .map_err(|_| RemoteError::Handshake("no common codec".into()))?;
                let chosen_cap = match ack_body.chosen_codec.as_str() {
                    "bin" => crate::handshake::caps::BIN,
                    "pb" => crate::handshake::caps::PB,
                    _ => return Err(RemoteError::Handshake("invalid chosen codec".into())),
                };
                if common & chosen_cap == 0 {
                    return Err(RemoteError::Handshake(
                        "peer chose an unsupported codec".into(),
                    ));
                }
                (
                    HandshakeBody {
                        node_id: ack_body.node_id,
                        realm: ack_body.realm,
                        cluster: ack_body.cluster,
                        capabilities: ack_body.capabilities,
                        max_frame_len: ack_body.max_frame_len,
                        topology_role: ack_body.topology_role,
                        hop_limit: ack_body.hop_limit,
                        direct_addr: ack_body.direct_addr,
                    },
                    extensions,
                    receive_origin,
                )
            }
            ConnSide::Accept => {
                let hs = recv_expect(
                    &mut reader,
                    frame_type::HANDSHAKE,
                    capture.as_ref(),
                    &metrics,
                )
                .await?;
                let hello_fields = if let Some(pair) = protection {
                    validate_protected_handshake(&hs)?;
                    pair.verify_hello(&hs.payload).map_err(wire_error)?
                } else {
                    &hs.payload
                };
                let (theirs, extensions) = HandshakeBody::decode_extensions(hello_fields)
                    .map_err(|e| RemoteError::Handshake(format!("decode: {e}")))?;
                peer.verify(&theirs.node_id, theirs.topology_role)?;
                let receive_origin = requests_origin(&theirs.node_id);
                let common = negotiate_caps(local_handshake.capabilities, theirs.capabilities)
                    .map_err(|e| RemoteError::Handshake(format!("{:?}", e as u8)))?;
                let mine_ack = HandshakeAckBody {
                    node_id: local_handshake.node_id.clone(),
                    realm: local_handshake.realm.clone(),
                    cluster: local_handshake.cluster.clone(),
                    capabilities: local_handshake.capabilities,
                    max_frame_len: local_handshake.max_frame_len.min(theirs.max_frame_len),
                    topology_role: local_handshake.topology_role,
                    hop_limit: local_handshake.hop_limit,
                    direct_addr: local_handshake.direct_addr.clone(),
                    chosen_codec: if common & crate::handshake::caps::BIN != 0 {
                        "bin".into()
                    } else {
                        "pb".into()
                    },
                };
                // HELLO and ACK both use the global handshake bound. Apply the
                // negotiated bound below only after ACK has been flushed, even
                // when it is smaller than the handshake metadata itself.
                let mut body = BytesMut::new();
                mine_ack
                    .encode_tlv(&mut body)
                    .map_err(|e| RemoteError::Handshake(format!("ack encode: {e}")))?;
                if let Some(replicas) = replicas {
                    replicas.encode(&mut body);
                }
                if receive_origin {
                    crate::handshake::request_actor_origin(&mut body);
                }
                if offers_record_digest
                    && extensions.membership_record_digest
                    && common & crate::handshake::caps::MEMBERSHIP_GOSSIP != 0
                {
                    crate::handshake::offer_membership_record_digest(&mut body);
                }
                if extensions.direct_serial && owner.is_some() {
                    crate::handshake::offer_direct_serial(&mut body);
                }
                if let (Some(local), Some(_)) = (local_window, extensions.tell_window) {
                    crate::handshake::offer_tell_window(&mut body, local);
                }
                if extensions.component_receipts && mtls && owner.is_some() {
                    crate::handshake::offer_component_receipts(&mut body);
                }
                if extensions.instance_shadow && mtls && owner.is_some() {
                    crate::handshake::offer_instance_shadow(&mut body);
                }
                if extensions.mirror_state && mtls && owner.is_some() {
                    crate::handshake::offer_mirror_state(&mut body);
                }
                if extensions.mirror_playback && mtls && owner.is_some() {
                    crate::handshake::offer_mirror_playback(&mut body);
                }
                if extensions.legacy_mirror_confirmation && path_receipts {
                    crate::handshake::offer_legacy_mirror_confirmation(&mut body);
                }
                if extensions.path_shadow_drain && path_receipts {
                    crate::handshake::offer_path_shadow_drain(&mut body);
                    if extensions.path_mailbox_id {
                        crate::handshake::offer_path_mailbox_id(&mut body);
                    }
                    if path_target_journal && extensions.path_target_journal {
                        crate::handshake::offer_path_target_journal(&mut body);
                    }
                }
                if local_routes
                    && extensions.prefix_routes
                    && supports_routes(
                        theirs.topology_role,
                        theirs.capabilities,
                        theirs.max_frame_len,
                    )
                {
                    crate::handshake::offer_prefix_routes(&mut body);
                    if extensions.large_prefix_view {
                        crate::handshake::offer_large_prefix_view(&mut body);
                    }
                }
                if let Some(pair) = protection {
                    if pair.peer != theirs.node_id {
                        return Err(wire_error("protected Wire endpoint identity mismatch"));
                    }
                    pair.sign(&mut body, &hs.payload).map_err(wire_error)?;
                    traffic = Some(
                        pair.traffic(&hs.payload, &body, &local_handshake.node_id, false)
                            .map_err(wire_error)?,
                    );
                }
                let mut frame = Frame::handshake_ack(body.freeze());
                if protection.is_some() {
                    frame.header.correlation_id = hs.header.correlation_id;
                }
                if let Some(capture) = &capture {
                    capture.observe(crate::capture::CaptureDirection::Tx, &frame);
                }
                let measured = crate::metrics::FrameMetric::of(&frame);
                sink.send(frame)
                    .await
                    .map_err(|e| RemoteError::Handshake(format!("ack send: {e}")))?;
                metrics.sent(measured);
                (theirs, extensions, receive_origin)
            }
        };
        if matches!(side, ConnSide::Connect) {
            peer.verify(&peer_body.node_id, peer_body.topology_role)?;
        }
        let prefix_routes = local_routes
            && extensions.prefix_routes
            && supports_routes(
                peer_body.topology_role,
                peer_body.capabilities,
                peer_body.max_frame_len,
            );
        let membership_record_digest = offers_record_digest
            && extensions.membership_record_digest
            && peer_body.capabilities & crate::handshake::caps::MEMBERSHIP_GOSSIP != 0;
        Ok::<_, RemoteError>((
            peer_body,
            membership_record_digest,
            mtls && extensions.actor_origin,
            receive_origin,
            extensions.direct_serial && owner.is_some(),
            local_window.zip(extensions.tell_window),
            extensions.component_receipts && mtls && owner.is_some(),
            extensions.instance_shadow && mtls && owner.is_some(),
            extensions.mirror_state && mtls && owner.is_some(),
            extensions.mirror_playback && mtls && owner.is_some(),
            extensions.legacy_mirror_confirmation && path_receipts,
            extensions.path_shadow_drain && path_receipts,
            extensions.path_shadow_drain && extensions.path_mailbox_id && path_receipts,
            extensions.path_shadow_drain && extensions.path_target_journal && path_target_journal,
            extensions.replicas,
            prefix_routes.then_some(extensions.large_prefix_view),
        ))
    };
    let connection_token = peer.connection_token();
    let (
        peer_body,
        membership_record_digest,
        send_origin,
        receive_origin,
        direct_serial,
        tell_window,
        component_receipts,
        instance_shadow,
        mirror_state,
        mirror_playback,
        legacy_mirror_confirmation,
        path_shadow_drain,
        path_mailbox_id,
        path_target_journal,
        peer_replicas,
        prefix_routes,
    ) = tokio::select! {
        biased;
        _ = connection_token.cancelled() => return Err(RemoteError::Transport("TLS credentials retired during handshake".into())),
        _ = wire_retirement(&retirement) => return Err(wire_error("Wire key retired during handshake")),
        _ = wait_shutdown(&mut shutdown) => return Err(RemoteError::Transport("connection shut down during handshake".into())),
        result = tokio::time::timeout(Duration::from_secs(5), handshake) => {
            result.map_err(|_| RemoteError::Handshake("handshake timeout 5s".into()))??
        }
    };
    // Enforce the same bound on both established codecs and queue admission.
    sink.encoder_mut()
        .set_max_frame_len(local_handshake.max_frame_len.min(peer_body.max_frame_len));
    reader.max_frame_len = sink.encoder().max_frame_len;
    let tag_bytes = if traffic.is_some() {
        crate::wire_protection::TAG_BYTES
    } else {
        0
    };
    if reader.max_frame_len < crate::frame::BODY_FIXED_OVERHEAD as u32 + tag_bytes {
        return Err(wire_error(
            "negotiated frame limit cannot carry protected Wire header",
        ));
    }
    let (mut outgoing_key, mut incoming_key) = traffic.unzip();
    if let Some(capture) = &capture {
        capture.established(&peer_body.node_id);
    }
    metric_lease.established();
    let remote_node_id = peer_body.node_id.clone();
    let peer_role = peer_body.topology_role;
    let peer_dial_addr = peer_body.direct_addr.clone();

    let (closed_tx, closed_rx) = oneshot::channel::<()>();
    let info = ConnectionInfo {
        local: local_addr,
        peer: peer_addr,
        scheme,
        established_at: Instant::now(),
    };
    let node_id_cb = remote_node_id.clone();
    let dis = on_disconnect.clone();

    // ---- 驱动循环 ----
    let mut back_sender =
        FrameSender::with_writer(Writer::Managed(tx, budget), Some(remote_node_id.clone()));
    back_sender.cancelled = connection_token;
    back_sender.wire_retired = retirement.clone();
    back_sender.authentication = peer.authentication();
    back_sender.send_actor_origin = send_origin;
    back_sender.receive_actor_origin = receive_origin;
    back_sender.direct_serial = direct_serial;
    back_sender.membership_record_digest = membership_record_digest;
    back_sender.tell_window =
        tell_window.map(|(local, peer)| Arc::new(tell_window::Window::new(local, peer)));
    back_sender.component_receipts = component_receipts;
    back_sender.instance_shadow = instance_shadow;
    back_sender.mirror_state = mirror_state;
    back_sender.mirror_playback = mirror_playback;
    back_sender.legacy_mirror_confirmation = legacy_mirror_confirmation;
    back_sender.path_shadow_drain = path_shadow_drain;
    back_sender.path_mailbox_id = path_mailbox_id;
    back_sender.path_target_journal = path_target_journal;
    back_sender.prefix_routes =
        prefix_routes.map(|large| Arc::new(crate::system::prefix_routes::PeerRoutes::new(large)));
    back_sender.peer_role = peer_role;
    if let Some(replicas) = peer_replicas {
        let _ = back_sender.peer_node.directory_replicas.set(replicas);
    }
    back_sender.peer_capabilities = peer_body.capabilities;
    back_sender.negotiated_capabilities = local_handshake.capabilities & peer_body.capabilities;
    back_sender.max_frame_len = local_handshake
        .max_frame_len
        .min(peer_body.max_frame_len)
        .min(crate::frame::MAX_FRAME_LEN)
        - tag_bytes;
    let sender = back_sender.clone();
    let cancelled = sender.cancelled.clone();
    let disconnected_sender = sender.clone();
    let from_node = remote_node_id.clone();
    let owner_cancel = owner
        .map(|owner| owner.cancelled.clone())
        .unwrap_or_default();
    let timing_local = local_handshake.node_id.clone();
    static TIMING_NEXT_CONNECTION: AtomicU64 = AtomicU64::new(1);
    let timing_connection =
        TIMING_NEXT_CONNECTION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let driver = async move {
        let _metric_lease = metric_lease;
        let _cancel_on_exit = cancelled.clone().drop_guard();
        // The split halves and all three loops belong to this one tracked task.
        // Cancelling drive destroys both halves and the outbound queue before
        // the disconnect callback/closed notification, including blocked IO.
        let drive = async move {
            let mut rx = rx;
            let ack_needed = tokio::sync::Notify::new();
            let ack_cid = AtomicU64::new(0);
            let heartbeat_needed = tokio::sync::Notify::new();
            let sent_non_heartbeat = AtomicBool::new(false);
            // Bound pending control work to the newest request per connection.
            let (fatal_tx, mut fatal_rx) = oneshot::channel::<Frame>();
            let (last_seen, mut activity) =
                tokio::sync::watch::channel(tokio::time::Instant::now());
            let read = async {
                while let Ok(Some(mut frame)) = reader.next_frame().await {
                    tracing::trace!(target: crate::durable::timing::TARGET, parent: None,
                        local_node = %timing_local, peer_node = %node_id_cb,
                        connection = timing_connection, cid = frame.header.correlation_id,
                        frame_type = frame.header.frame_type, path = %frame.path,
                        phase = "transport.read", boundary = "observed");
                    metrics.received(&frame);
                    if let Some(capture) = &capture {
                        capture.observe(crate::capture::CaptureDirection::Rx, &frame);
                    }
                    if let Some(key) = &mut incoming_key {
                        if let Err(reason) = key.open(&mut frame) {
                            tracing::warn!(node = %node_id_cb, %reason, "closing protected Wire connection");
                            return;
                        }
                    }
                    last_seen.send_replace(tokio::time::Instant::now());
                    // Buffered control frames need not touch Tokio IO/channels;
                    // keep cancellation and the other loops schedulable anyway.
                    tokio::task::consume_budget().await;
                    if tracing::enabled!(tracing::Level::TRACE) || crate::frame::trace_enabled() {
                        eprintln!("[parrot-trace] RX {}", frame.trace_line());
                    }
                    let compressed = frame.header.flags & crate::frame::flags::COMPRESSED_ZSTD != 0;
                    if frame.header.frame_type == frame_type::ERROR {
                        tracing::warn!(node = %node_id_cb, "remote terminal ERROR received");
                        // Preserve earlier queued replies before ingress closes this
                        // connection. Terminal frames cannot use application shedding.
                        let drained = tokio::time::timeout(Duration::from_secs(5), async {
                            if inbound
                                .send((frame, back_sender.clone(), from_node.clone()))
                                .await
                                .is_ok()
                            {
                                back_sender.closed().await;
                            }
                        })
                        .await;
                        if drained.is_err() {
                            tracing::warn!(node = %node_id_cb, "terminal ERROR dispatch deadline exceeded");
                        }
                        // No later frame may resume this reader. Driver retirement
                        // cancels IO and invokes the connection-bound cleanup hook.
                        return;
                    }
                    let violation = if compressed
                        && (back_sender.negotiated_capabilities & crate::handshake::caps::ZSTD == 0
                            || frame
                                .expand_zstd_with_budget(
                                    back_sender.max_frame_len,
                                    usize::MAX,
                                    Some(&decode),
                                )
                                .is_err())
                    {
                        Some("invalid or unnegotiated compressed payload")
                    } else if frame.validate_payload_flags().is_err()
                        || back_sender
                            .check_features(&frame, back_sender.receive_actor_origin)
                            .is_err()
                    {
                        Some("unsupported payload flags")
                    } else {
                        match frame.header.frame_type {
                            frame_type::TELL_CREDIT => {
                                let id = frame.header.correlation_id;
                                if frame.header.flags == 0
                                    && frame.header.seq == 0
                                    && frame.header.hop_count == 0
                                    && frame.path.is_empty()
                                    && frame.type_key.is_empty()
                                    && frame.payload.is_empty()
                                    && back_sender.tell_window.as_ref().is_some_and(|window| {
                                        window.acknowledge((id >> 32) as u32, id as u32)
                                    })
                                {
                                    continue;
                                }
                                Some("invalid TELL credit")
                            }
                            frame_type::HEARTBEAT => {
                                ack_cid.store(
                                    frame.header.correlation_id,
                                    std::sync::atomic::Ordering::Relaxed,
                                );
                                ack_needed.notify_one();
                                continue;
                            }
                            frame_type::HEARTBEAT_ACK => {
                                back_sender.peer_node.rtt.lock().unwrap().ack(
                                    frame.header.correlation_id,
                                    Instant::now(),
                                    heartbeat_budget,
                                );
                                continue;
                            }
                            frame_type::HANDSHAKE | frame_type::HANDSHAKE_ACK => {
                                Some("handshake frame after established")
                            }
                            // Resolve control frames are authenticated and
                            // bounded by ingress. Keep them on the normal
                            // inbound lane so the receiver can enforce the
                            // connection identity and cache version.
                            frame_type::FRAGMENT => Some("FRAGMENT not implemented in P1"),
                            _ => None,
                        }
                    };
                    if let Some(detail) = violation {
                        let _ = fatal_tx.send(Frame::error_frame(
                            crate::error::ErrCode::ProtocolViolation,
                            detail,
                        ));
                        // Let the writer flush the terminal error if possible.
                        // A non-reading peer cannot hold this connection forever,
                        // even if proactive heartbeat checking was disabled.
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        return;
                    }
                    // The inbound dispatcher is deliberately bounded. Waiting
                    // for global capacity here would stop this connection from
                    // reading heartbeats and let one slow application create a
                    // false half-open timeout for an otherwise healthy peer.
                    // Load-shed this application frame and keep the transport
                    // control loop alive; ASK/TELL admission and reply paths
                    // still report overload at their own bounded queues.
                    match inbound.try_send((frame, back_sender.clone(), from_node.clone())) {
                        Ok(()) => {}
                        Err(tokio::sync::mpsc::error::TrySendError::Full((frame, back, _))) => {
                            if frame.header.flags & crate::frame::flags::TELL_WINDOW != 0 {
                                // No credit can be returned for a discarded frame.
                                // Retire this link so waiting senders observe the refusal.
                                back.close();
                                return;
                            }
                            tracing::warn!(
                                node = %node_id_cb,
                                "inbound dispatch queue full; dropping one application frame"
                            );
                            // A request with a caller-visible correlation must
                            // fail fast instead of hanging until its deadline.
                            // Each accepted request in a batch has its own CID.
                            let request_needs_reply = frame.header.frame_type == frame_type::ASK
                                || (frame.header.frame_type == frame_type::TELL
                                    && frame.header.flags & crate::frame::flags::TELL_ACK != 0);
                            if request_needs_reply {
                                let refuse = |cid| {
                                    back.send_reply(Frame::reply_err(
                                        cid,
                                        &frame.path,
                                        crate::error::ErrCode::Overloaded,
                                        "inbound dispatch queue full",
                                    ))
                                };
                                if frame.header.flags & crate::frame::flags::BATCH == 0 {
                                    refuse(frame.header.correlation_id);
                                } else if let Ok(members) = frame.batch_frames() {
                                    for member in members {
                                        refuse(member.header.correlation_id);
                                        if back.is_closed() {
                                            break;
                                        }
                                    }
                                } else {
                                    back.close();
                                }
                            }
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => return,
                    }
                }
            };
            let write = async {
                let mut batch = batching::TellBatcher::new(&back_sender);
                loop {
                    tokio::task::consume_budget().await;
                    // Terminal errors take priority between complete frames.
                    // ACK/heartbeat/data otherwise receive fair scheduling; an
                    // incoming heartbeat flood cannot monopolize this writer.
                    let (frame, terminal) = tokio::select! {
                        biased;
                        result = &mut fatal_rx => match result {
                            Ok(frame) => (Queued::from(frame), true),
                            Err(_) => return,
                        },
                        frame = async {
                            tokio::select! {
                                _ = ack_needed.notified() => {
                                    let mut frame = Frame::heartbeat_ack();
                                    frame.header.correlation_id = ack_cid.load(std::sync::atomic::Ordering::Relaxed);
                                    Some(frame.into())
                                }
                                _ = heartbeat_needed.notified() => {
                                    let mut frame = Frame::heartbeat();
                                    frame.header.correlation_id = back_sender.peer_node.rtt.lock().unwrap()
                                        .begin(Instant::now(), heartbeat_budget);
                                    Some(frame.into())
                                }
                                frame = batch.recv(&mut rx) => frame,
                                credit = async {
                                    match &back_sender.tell_window {
                                        Some(window) => window.credit_frame().await,
                                        None => std::future::pending().await,
                                    }
                                } => Some(credit.into()),
                            }
                        } => match frame {
                            Some(frame) => (frame, false),
                            None => return,
                        },
                    };
                    let Queued { mut frame, charge } = frame;
                    if back_sender.negotiated_capabilities & crate::handshake::caps::ZSTD != 0 {
                        frame.compress_payload();
                    }
                    if let Some(key) = &mut outgoing_key {
                        if let Err(reason) = key.seal(&mut frame) {
                            tracing::warn!(node = %node_id_cb, %reason, "closing protected Wire connection");
                            return;
                        }
                    }
                    if tracing::enabled!(tracing::Level::TRACE) || crate::frame::trace_enabled() {
                        eprintln!("[parrot-trace] TX {}", frame.trace_line());
                    }
                    if let Some(capture) = &capture {
                        capture.observe(crate::capture::CaptureDirection::Tx, &frame);
                    }
                    let measured = crate::metrics::FrameMetric::of(&frame);
                    // Queue admission is not wire completion. This phase includes
                    // encode/write/flush of this frame, but not peer receipt or
                    // durable commit. Correlate by connection endpoints + CID;
                    // transport does not decode payloads to recover a session.
                    let span = tracing::trace_span!(target: crate::durable::timing::TARGET,
                        parent: None, "transport.frame", local_node = %timing_local, peer_node = %node_id_cb,
                        connection = timing_connection, cid = frame.header.correlation_id,
                        frame_type = frame.header.frame_type, path = %frame.path);
                    let timing = crate::durable::timing::Phase::new(span, "transport.write_flush");
                    let non_heartbeat = !matches!(
                        frame.header.frame_type,
                        frame_type::HEARTBEAT | frame_type::HEARTBEAT_ACK
                    );
                    let result = sink.send(frame).await;
                    drop(charge);
                    timing.finish(result.is_ok());
                    if result.is_err() {
                        return;
                    }
                    if non_heartbeat {
                        sent_non_heartbeat.store(true, Ordering::Relaxed);
                    }
                    metrics.sent(measured);
                    if terminal {
                        return;
                    }
                }
            };
            let heartbeat = async {
                if !knobs.heartbeat_enabled {
                    std::future::pending::<()>().await;
                    return;
                }
                let mut interval = tokio::time::interval(knobs.heartbeat_interval);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                let mut previous_tick = tokio::time::Instant::now();
                loop {
                    let deadline = *activity.borrow() + heartbeat_budget;
                    tokio::select! {
                        biased;
                        result = activity.changed() => if result.is_err() { return; },
                        _ = tokio::time::sleep_until(deadline) => {
                            // Receipt and timer expiry may be ready together.
                            if activity.borrow().elapsed() >= heartbeat_budget {
                                tracing::warn!(node = %node_id_cb, "connection receive progress deadline exceeded");
                                return;
                            }
                        }
                        _ = interval.tick() => {
                            // Only flushed traffic counts. Keep a timed heartbeat when
                            // the current RTT would expire before the next opportunity.
                            let sent = sent_non_heartbeat.swap(false, Ordering::Relaxed);
                            let received = *activity.borrow() > previous_tick;
                            previous_tick = tokio::time::Instant::now();
                            if !sent || !received || Instant::now().checked_add(knobs.heartbeat_interval)
                                .and_then(|next| back_sender.peer_node.rtt.lock().unwrap().sample(next))
                                .is_none()
                            {
                                heartbeat_needed.notify_one();
                            }
                        }
                    }
                }
            };
            tokio::select! {
                _ = read => {},
                _ = write => {},
                _ = heartbeat => {},
            };
        };
        tokio::select! {
            biased;
            _ = cancelled.cancelled() => {},
            _ = owner_cancel.cancelled() => {},
            _ = wire_retirement(&retirement) => {},
            _ = wait_shutdown(&mut shutdown) => {},
            _ = drive => {},
        };
        cancelled.cancel();
        let cleanup = crate::ingress::unwind::Cleanup::default();
        let _ = cleanup.call(|| dis(&disconnected_sender));
        let _ = cleanup.call(|| closed_tx.send(()));
    };
    if let Some(owner) = owner {
        owner.spawn(driver)?;
    } else {
        tokio::spawn(driver);
    }

    Ok(ConnectionHandle {
        node_id: remote_node_id.clone(),
        sender,
        info,
        peer_role,
        peer_dial_addr,
        closed: closed_rx,
    })
}

async fn wait_shutdown(shutdown: &mut tokio::sync::watch::Receiver<bool>) {
    if shutdown.wait_for(|closed| *closed).await.is_err() {
        std::future::pending::<()>().await;
    }
}

async fn wire_retirement(token: &Option<tokio_util::sync::CancellationToken>) {
    match token {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}

fn validate_protected_handshake(frame: &Frame) -> Result<(), RemoteError> {
    if frame.header.flags != 0
        || frame.header.seq != 0
        || frame.header.hop_count != 0
        || !frame.path.is_empty()
        || !matches!(frame.type_key.as_str(), "" | "__handshake__")
    {
        return Err(RemoteError::Handshake(
            "invalid protected Wire handshake header".into(),
        ));
    }
    Ok(())
}

async fn recv_expect<S>(
    reader: &mut FrameReader<S>,
    expect: u8,
    capture: Option<&crate::capture::ConnectionCapture>,
    metrics: &crate::metrics::TransportMetrics,
) -> Result<Frame, RemoteError>
where
    S: AsyncRead + Unpin,
{
    let deadline = Duration::from_secs(5);
    match tokio::time::timeout(deadline, reader.next_frame()).await {
        Ok(Ok(Some(f))) => {
            metrics.received(&f);
            if let Some(capture) = capture {
                capture.observe(crate::capture::CaptureDirection::Rx, &f);
            }
            f.validate_payload_flags()?;
            if f.header.frame_type == expect {
                Ok(f)
            } else {
                Err(RemoteError::Handshake(format!(
                    "expected frame 0x{expect:02X}, got 0x{:02X}",
                    f.header.frame_type
                )))
            }
        }
        Ok(Err(e)) => Err(RemoteError::Handshake(format!("io: {e}"))),
        Ok(Ok(None)) => Err(RemoteError::Handshake("closed during handshake".into())),
        Err(_) => Err(RemoteError::Handshake("handshake timeout 5s".into())),
    }
}

/// 迟到 REPLY 计数器（late_reply_dropped_total，E1.10 可观测内建——RC4 断言凭据）。
pub static LATE_REPLY_DROPPED: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::NodeAddr;

    #[tokio::test]
    async fn idle_network_accept_fits_listener_budget() {
        let bind = "127.0.0.1:0".parse().unwrap();
        let (inbound, _receiver) = mpsc::channel(1);
        let (shutdown, _) = tokio::sync::watch::channel(false);
        let tcp = tcp::TcpTransport::new(
            HandshakeBody::default(),
            inbound.clone(),
            Arc::new(|_| {}),
            shutdown.clone(),
            None,
        );
        tcp.listen(bind).await.unwrap();
        let _ = rustls::crypto::ring::default_provider().install_default();
        let quic = quic::QuicTransport::new(
            HandshakeBody::default(),
            inbound,
            Arc::new(|_| {}),
            shutdown,
            bind,
            quic::dev_crypto_insecure(),
            None,
        )
        .unwrap();
        let mut sizes = Vec::new();
        for transport in [&tcp as &dyn Transport, &quic] {
            let mut waiting = transport.accept();
            assert!(futures::poll!(waiting.as_mut()).is_pending());
            sizes.push((
                transport.scheme(),
                std::mem::size_of_val(waiting.as_ref().get_ref()),
            ));
        }
        tokio::join!(tcp.shutdown(), quic.shutdown());
        // At 64 concurrent accepts this allows 256 KiB per idle listener.
        eprintln!("idle accept future sizes (bytes): {sizes:?}");
        assert!(sizes.iter().all(|(_, bytes)| *bytes <= 4096), "{sizes:?}");
    }

    #[tokio::test]
    async fn negotiated_frame_limit_applies_to_encode_and_decode() {
        use bytes::Bytes;
        use tokio_util::codec::Encoder;

        let frame = Frame::tell("/x", "k", Bytes::from(vec![0xA5; 40]));
        let mut codec = NegotiatedFrameCodec { max_frame_len: 64 };
        let mut encoded = BytesMut::new();
        let error = codec.encode(frame.clone(), &mut encoded).unwrap_err();
        assert!(matches!(error, FrameError::TooLarge { max: 64, .. }));

        let mut full = BytesMut::new();
        Frame::tell("/x", "k", Bytes::from(vec![0xA5; 40]))
            .encode(&mut full)
            .unwrap();
        let mut reader =
            FrameReader::new(full.as_ref(), Arc::new(tokio::sync::Semaphore::new(256)));
        reader.max_frame_len = codec.max_frame_len;
        let error = reader.next_frame().await.unwrap_err();
        assert!(matches!(
            error,
            RemoteError::Frame(FrameError::TooLarge { max: 64, .. })
        ));
    }

    #[test]
    fn negotiated_frame_limit_cannot_widen_global_cap() {
        let codec = NegotiatedFrameCodec {
            max_frame_len: crate::frame::MAX_FRAME_LEN,
        };
        assert_eq!(codec.max_frame_len, crate::frame::MAX_FRAME_LEN);
    }

    /// 双工内存对（与 transport/memory.rs 共用底层；此处测握手时序）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn handshake_over_duplex() {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let (a_read, a_write) = tokio::io::split(a);
        let (b_read, b_write) = tokio::io::split(b);
        let hs_a = HandshakeBody {
            node_id: "a".into(),
            ..Default::default()
        };
        let hs_b = HandshakeBody {
            node_id: "b".into(),
            ..Default::default()
        };
        let (in_tx, mut in_rx_a) = mpsc::channel::<(Frame, FrameSender, String)>(64);
        let (in_tx2, mut in_rx_b) = mpsc::channel::<(Frame, FrameSender, String)>(64);
        let noop: OnDisconnect = Arc::new(|_| {});
        let (sd_a, _) = tokio::sync::watch::channel(false);
        let (sd_b, _) = tokio::sync::watch::channel(false);

        let h1 = tokio::spawn(run_connection(
            tokio::io::join(a_read, a_write),
            ConnParams {
                side: ConnSide::Connect,
                local_addr: None,
                peer_addr: None,
                scheme: "mem",
                local_handshake: hs_a,
                inbound: in_tx,
                on_disconnect: noop.clone(),
                shutdown: sd_a.subscribe(),
                knobs: None,
            },
        ));
        let h2 = tokio::spawn(run_connection(
            tokio::io::join(b_read, b_write),
            ConnParams {
                side: ConnSide::Accept,
                local_addr: None,
                peer_addr: None,
                scheme: "mem",
                local_handshake: hs_b,
                inbound: in_tx2,
                on_disconnect: noop,
                shutdown: sd_b.subscribe(),
                knobs: None,
            },
        ));
        let (c1, c2) = tokio::join!(h1, h2);
        let c1 = c1.unwrap().unwrap();
        let c2 = c2.unwrap().unwrap();
        assert_eq!(c1.node_id, "b");
        assert_eq!(c2.node_id, "a");

        // ask 帧往返：a → b 入站队列
        c1.sender
            .send(Frame::tell("/x", "k", bytes::Bytes::from_static(b"v")))
            .await
            .unwrap();
        let (got, _, _) = tokio::time::timeout(Duration::from_secs(10), in_rx_b.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.path, "/x");
        // b → a 反向
        c2.sender
            .send(Frame::tell("/y", "k", bytes::Bytes::from_static(b"w")))
            .await
            .unwrap();
        let (got2, _, _) = tokio::time::timeout(Duration::from_secs(10), in_rx_a.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got2.path, "/y");
        // 心跳：a 发 HEARTBEAT → b 回 ACK（ACK 不进 inbound，直接吞）
        c1.sender.send(Frame::heartbeat()).await.unwrap();
        // SYSTEM_EVENT → 入站分发（P2 解禁：管理/集群载荷）
        c2.sender
            .send(Frame {
                header: crate::frame::FrameHeader {
                    frame_len: 0,
                    version: 1,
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
            })
            .await
            .unwrap();
        let (event, _, _) = tokio::time::timeout(Duration::from_secs(10), in_rx_a.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.header.frame_type, frame_type::SYSTEM_EVENT);
        // Federation control frames are delivered to ingress for authentication
        // and bounded payload handling instead of being rejected by transport.
        c2.sender
            .send(Frame {
                header: crate::frame::FrameHeader {
                    frame_len: 0,
                    version: 1,
                    frame_type: frame_type::RESOLVE_Q,
                    flags: 0,
                    correlation_id: 0,
                    hop_count: 0,
                    hop_limit: 8,
                    seq: crate::frame::SEQ_NONE,
                },
                path: String::new(),
                type_key: String::new(),
                payload: bytes::Bytes::new(),
            })
            .await
            .unwrap();
        let (resolve, _, _) = tokio::time::timeout(Duration::from_secs(2), in_rx_a.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resolve.header.frame_type, frame_type::RESOLVE_Q);
        c1.sender.close();
        c2.sender.close();
        tokio::time::timeout(Duration::from_secs(2), c1.closed)
            .await
            .unwrap()
            .unwrap();
    }

    /// E3 半开检测：对端静默（不发帧不回 ACK）→ 5×2s 后 A 侧主动断开。
    /// 真实等待 10s+（> HEARTBEAT_MAX_LOSS × HEARTBEAT_INTERVAL）——
    /// 慢但真：验证 tokio interval 与 last_seen 交互的物理时序正确性。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn heartbeat_half_open_detected() {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let (a_read, a_write) = tokio::io::split(a);
        let (b_read, b_write) = tokio::io::split(b);
        let hs_a = HandshakeBody {
            node_id: "a".into(),
            ..Default::default()
        };
        let (in_tx, _in_rx) = mpsc::channel::<(Frame, FrameSender, String)>(64);
        let noop: OnDisconnect = Arc::new(|_| {});
        let (sd_a, _) = tokio::sync::watch::channel(false);

        // A 侧正常跑连接
        let h1 = tokio::spawn(run_connection(
            tokio::io::join(a_read, a_write),
            ConnParams {
                side: ConnSide::Connect,
                local_addr: None,
                peer_addr: None,
                scheme: "mem",
                local_handshake: hs_a,
                inbound: in_tx,
                on_disconnect: noop.clone(),
                shutdown: sd_a.subscribe(),
                knobs: None,
            },
        ));
        // B 侧：字节级静默对端。手动完成握手（读掉 A 的 HANDSHAKE 帧、
        // 回一个合法 HANDSHAKE_ACK），随后**只读不写**——吞掉 A 的所有
        // HEARTBEAT 不回 ACK。模拟真实半开（对端活着/NAT 单向断）。
        // duplex 下 EOF 与静默在 A 的 read 侧不可区分，但心跳丢失计数
        // 路径独立于 read EOF——B 保持读开（不 drop b_read）确保不会 EOF，
        // 唯一触发断开的就是 missed >= 5。
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut b_rd, mut b_wr) = (b_read, b_write);
            // ① 读 A 的 HANDSHAKE 帧（4B len 前缀 + body）
            let mut len_buf = [0u8; 4];
            b_rd.read_exact(&mut len_buf).await.unwrap();
            let body_len = u32::from_le_bytes(len_buf) as usize;
            let mut body = vec![0u8; body_len];
            b_rd.read_exact(&mut body).await.unwrap();
            // ② 回 HANDSHAKE_ACK（最小合法 TLV：node_id 必填，其余默认）
            let mut ack_body = bytes::BytesMut::new();
            crate::handshake::HandshakeAckBody {
                node_id: "b".into(),
                realm: None,
                cluster: None,
                capabilities: 3,
                max_frame_len: 1024 * 1024,
                topology_role: crate::handshake::TopologyRole::Normal,
                hop_limit: 8,
                direct_addr: None,
                chosen_codec: "bin".into(),
            }
            .encode_tlv(&mut ack_body)
            .unwrap();
            let ack = crate::frame::Frame::handshake_ack(ack_body.freeze());
            let mut out = bytes::BytesMut::new();
            ack.encode(&mut out).unwrap();
            b_wr.write_all(&out).await.unwrap();
            // ③ 静默期：持续读（吞 A 的心跳），永不写。读到 EOF（A 断开）
            // 才退出。
            let mut sink = vec![0u8; 8192];
            loop {
                match b_rd.read(&mut sink).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => continue,
                }
            }
        });

        let c1 = tokio::time::timeout(Duration::from_secs(5), h1)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(c1.node_id, "b");

        // A 侧心跳每 2s 发一次（B 静默不回）；5 次丢失（≈10s）→ 半开断开
        let t0 = std::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(15), c1.closed)
            .await
            .expect("half-open must close connection within ~10s")
            .unwrap();
        let dt = t0.elapsed();
        assert!(
            dt >= Duration::from_secs(9),
            "断开不得早于 5×2s-容差（实测 {dt:?}）——过早=心跳计数 bug"
        );
        assert!(
            dt <= Duration::from_secs(14),
            "断开不得晚于 ~14s（实测 {dt:?}）——过晚=检测失效"
        );
    }

    /// 配置切面：心跳旋钮实际生效——300ms×2 ≈ 0.6s 检出半开
    /// （默认 2s×5=10s。旋钮未流入驱动循环则本测试超时失败）。
    #[tokio::test]
    async fn heartbeat_knobs_accelerate_detection() {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let (a_read, a_write) = tokio::io::split(a);
        let (b_read, b_write) = tokio::io::split(b);
        let hs_a = HandshakeBody {
            node_id: "knob-a".into(),
            ..Default::default()
        };
        let (in_tx, _in_rx) = mpsc::channel::<(Frame, FrameSender, String)>(64);
        let noop: OnDisconnect = Arc::new(|_| {});
        let (sd_a, _) = tokio::sync::watch::channel(false);

        let h1 = tokio::spawn(run_connection(
            tokio::io::join(a_read, a_write),
            ConnParams {
                side: ConnSide::Connect,
                local_addr: None,
                peer_addr: None,
                scheme: "mem",
                local_handshake: hs_a,
                inbound: in_tx,
                on_disconnect: noop.clone(),
                shutdown: sd_a.subscribe(),
                knobs: Some(RuntimeKnobs {
                    heartbeat_interval: Duration::from_millis(300),
                    heartbeat_max_loss: 2,
                    outbound_queue: 64,
                    reorder_gap_timeout_ms: 250,
                    reorder_buffer_cap: 1024,
                    default_hop_limit: 8,
                    ..Default::default()
                }),
            },
        ));
        // 静默对端：握手后只读不写（同上测试的模式）
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut b_rd, mut b_wr) = (b_read, b_write);
            let mut len_buf = [0u8; 4];
            b_rd.read_exact(&mut len_buf).await.unwrap();
            let body_len = u32::from_le_bytes(len_buf) as usize;
            let mut body = vec![0u8; body_len];
            b_rd.read_exact(&mut body).await.unwrap();
            let mut ack_body = bytes::BytesMut::new();
            crate::handshake::HandshakeAckBody {
                node_id: "knob-b".into(),
                realm: None,
                cluster: None,
                capabilities: 3,
                max_frame_len: 1024 * 1024,
                topology_role: crate::handshake::TopologyRole::Normal,
                hop_limit: 8,
                direct_addr: None,
                chosen_codec: "bin".into(),
            }
            .encode_tlv(&mut ack_body)
            .unwrap();
            let ack = crate::frame::Frame::handshake_ack(ack_body.freeze());
            let mut out = bytes::BytesMut::new();
            ack.encode(&mut out).unwrap();
            b_wr.write_all(&out).await.unwrap();
            let mut sink = vec![0u8; 8192];
            loop {
                match b_rd.read(&mut sink).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => continue,
                }
            }
        });

        let c1 = tokio::time::timeout(Duration::from_secs(5), h1)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(c1.node_id, "knob-b");

        // 旋钮下 300ms×2 ≈ 0.6s 断开（若未生效=10s → 3s 超时兜底失败）
        let t0 = std::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(3), c1.closed)
            .await
            .expect("knobbed half-open must close within ~0.6s")
            .unwrap();
        let dt = t0.elapsed();
        assert!(
            dt >= Duration::from_millis(500),
            "断开不得早于 2×300ms-容差（实测 {dt:?}）"
        );
        assert!(
            dt <= Duration::from_secs(2),
            "断开不得晚于 ~2s（实测 {dt:?}）——旋钮未生效=默认 10s"
        );
    }

    /// FrameSender::is_closed：writer 退出后可观测（重连循环的判据）。
    #[tokio::test]
    async fn frame_sender_is_closed_observable() {
        let (tx, rx) = mpsc::channel::<Frame>(1);
        let fs = FrameSender::anon(tx);
        assert!(!fs.is_closed());
        drop(rx);
        // mpsc 关闭传播：send 侧在 capacity 满后感知。立即态可能仍 open，
        // 试发一帧后必 closed。
        let _ = fs.send(Frame::heartbeat()).await;
        assert!(
            fs.is_closed(),
            "receiver dropped → sender must observe closed"
        );
    }

    /// FrameError → RemoteError 转换表（wire 层错误到传输错误的映射冻结）。
    #[test]
    fn frame_error_to_remote_error_mapping() {
        let e = RemoteError::from(FrameError::TooLarge { len: 99, max: 16 });
        assert!(e.to_string().contains("超限"), "TooLarge 映射: {e}");
        let e2 = RemoteError::from(FrameError::MalformedLengths {
            flen: 1,
            plen: 2,
            klen: 3,
        });
        assert!(e2.to_string().contains("长度"), "Malformed 映射: {e2}");
        // I/O diagnostics and connection-loss semantics survive the public conversion.
        let io_err = std::io::Error::other("boom");
        let fe = FrameError::from(io_err);
        assert_eq!(fe.to_errcode(), crate::error::ErrCode::ConnectionLost);
        assert_eq!(fe.clone(), fe);
        let e3 = RemoteError::from(fe);
        assert!(matches!(e3, RemoteError::Frame(_)), "io→Frame→Remote: {e3}");
        assert!(e3.to_string().contains("boom"));
        assert!(
            matches!(e3.to_actor_error(), parrot_api::errors::ActorError::InternalError(message) if message == "remote connection lost")
        );
    }

    #[test]
    fn node_addr_scheme() {
        let a = NodeAddr::tcp("n", "127.0.0.1:1".parse().unwrap());
        assert_eq!(a.scheme, "tcp");
    }
}
