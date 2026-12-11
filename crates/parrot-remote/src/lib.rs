// Checking that acknowledged delivery is Send traverses the transport and receipt futures.
#![recursion_limit = "256"]

//! # parrot-remote
//!
//! Parrot 远程层：Wire 1.0 帧 + 传输 + 编解码注册表 + 远程 ref（DEV_01）。
//!
//! Workspace dependencies are `parrot-api` and `parrot-config`; this crate has
//! no direct dependency on the `parrot` engine/facade. Applications inject
//! `RemoteGatewayImpl` through the API traits. See the protocol and capability
//! negotiation for the implemented Wire 1.0 layouts and extensions.

pub mod acl;
mod actor_path;
pub mod admin;
pub mod admin_pending;
pub mod admin_v2;
pub mod cache;
pub mod capture;
pub mod codec;
pub mod codec_registry;
pub mod component_instance;
mod direct_sequence;
pub mod durable;
pub mod envelope;
pub mod error;
pub mod frame;
mod frame_compression;
pub mod handshake;
pub mod ingress;
pub mod livekit;
pub mod metrics;
pub mod mirror;
pub mod mirror_control;
pub mod mqtt;
pub mod node;
pub mod ordered;
pub mod pb;
pub mod raft;
pub mod receptionist;
pub mod ref_;
pub mod registry;
pub mod resolve;
pub mod roles;
pub mod routed_wire;
pub mod security;
pub mod sexpr;
pub mod sharding;
pub mod singleton;
pub mod swim;
pub mod system;
pub mod tls;
pub mod wire_protection;
pub use security::{ControlPolicy, PeerAuthentication, RemoteSecurity};
pub mod topology;
mod trace_attachment;
pub use trace_attachment::{IncomingTracePolicy, TraceRecorderAttachment};
pub mod transport;

pub mod transport_mem {
    //! mem 载体始终可用（测试确定性；不设 feature 门）
    pub use crate::transport::memory::*;
}

pub use bytes;
pub use error::{ErrCode, RemoteError};
pub use frame::{golden_vectors, Frame, FrameError, FrameHeader, GoldenVector};
pub use handshake::{negotiate_caps, HandshakeAckBody, HandshakeBody, TopologyRole};
pub use ingress::{LocalLookup, RelayMetrics, DEAD_TELL_DROPPED};
pub use node::{NodeAddr, NodeEndpoint, NodeId, NodeState, NodeStatus, NodeTable};
pub use ref_::{RemoteActorRef, RemoteInner};
pub use registry::{CallbackRegistry, ReplyPayload};
pub use system::prefix_routes::MAX_ROUTE_PREFIXES;
pub use system::{RemoteActorSystem, RemoteConfig, RemoteGatewayImpl};
pub use transport::{
    FrameSender, Transport, HEARTBEAT_INTERVAL, HEARTBEAT_MAX_LOSS, LATE_REPLY_DROPPED,
};

/// Shared internal process ownership for workspace launchers.
#[doc(hidden)]
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod process_group;
