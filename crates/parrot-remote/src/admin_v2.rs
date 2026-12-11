//! admin-v2 部署协议（DEV_09 §3.2 B1）。
//!
//! 与 v1（`admin.rs`——单 actor spawn/stop）的差异：组件级生命周期。
//! 四命令（Deploy/Drain/Stop/Status）× 组件（多实例 + artifact + config），
//! 码点 0x03/0x04（Y1：老节点对未知 tag 的防御路径回 Unsupported——
//! `decode_sys_event` 未知 tag 报错，ingress 层 warn 丢帧）。
//!
//! BD-1（施工裁定）：`ComponentDeploy.artifact` 用本地镜像类型
//! `AdminArtifactRef`（serde 同形于 `parrot_app::ArtifactRef`）——
//! parrot-remote 不依赖 parrot-app（防循环依赖），由 parrot-app 侧
//! `From` 转换。
//!
//! 布局与 v1 同构：`[u8 tag][bincode(body)]`。

use bytes::BytesMut;

use crate::error::ErrCode;
use crate::frame::{frame_type, Frame};

// ─────────────────────────────────────────────────────────────
// 镜像类型（BD-1）——serde 形状与 parrot_app::manifest 逐一对应。
// 改动必须与 parrot-app 侧同步（From 转换 + roundtrip 测试互锁）。
// ─────────────────────────────────────────────────────────────

/// artifact 引用（`parrot_app::ArtifactRef` 的 serde 同形镜像）。
///
/// externally tagged（serde 默认 enum 形态）——与 parrot-app
/// `ArtifactRef` 的 TOML/bincode 形态一致（BD-1：serde 兼容同形，
/// bincode 不支持 internally tagged，两侧统一 externally tagged）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AdminArtifactRef {
    /// parrot 本地工厂名（inventory PropsFactory）。
    Props { factory: String },
    /// Erlang beam：模块目录 + 模块名。
    ///
    /// R3：`uri`（file:// 目录形态）= beam 构建产物目录（add_patha 首）。
    Beam {
        app: String,
        /// bincode 线上形态：与 runtime_env/coords 一致——Option 恒写
        /// 存在字节（0=None）。不可加 skip_serializing_if：四方言解码
        /// 器（erl/ray/jvm）按位置读存在字节，skip 会错位致崩溃。
        #[serde(default)]
        uri: Option<String>,
    },
    /// Python 模块：ray job working_dir（runtime_env 为 TOML 文本形态）。
    ///
    /// R3：`uri`（file:// 目录形态）= app 源码 working_dir。
    PyModule {
        module: String,
        runtime_env: Option<String>,
        /// 线上恒写存在字节（同 Beam.uri——见上）。
        #[serde(default)]
        uri: Option<String>,
    },
    /// JVM：main 类 + 可选坐标（child-first loader 数据源）。
    ///
    /// R3：`uri`（file:// jar 形态）指向 app 构建产物；与 coords 互补。
    Jvm {
        main_class: String,
        coords: Option<String>,
        /// 线上恒写存在字节（同 Beam.uri——见上）。
        #[serde(default)]
        uri: Option<String>,
    },
    /// wasm 组件（C 阶段）。
    Wasm { digest: String, uri: String },
    /// 动态库（D 阶段）。
    Dylib {
        digest: String,
        uri: String,
        abi: u32,
    },
}

/// 实例策略镜像（`parrot_app::InstancePolicy` 同形）。
///
/// serde 形状：`{"singleton":{}}` / `{"pool":{"count":N}}` /
/// `{"sharded":{"count":N}}`（externally tagged——与 parrot-app TOML
/// 形态一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AdminInstancePolicy {
    Singleton,
    Pool { count: usize },
    Sharded { count: usize },
}

impl AdminInstancePolicy {
    /// 实例数（路径规划用）。
    pub fn instance_count(&self) -> usize {
        match self {
            Self::Singleton => 1,
            Self::Pool { count } | Self::Sharded { count } => *count,
        }
    }
}

/// 组件部署载荷（DeployComponent 命令体）。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ComponentDeploy {
    pub name: String,
    pub version: String,
    pub artifact: AdminArtifactRef,
    pub instances: AdminInstancePolicy,
    /// toml 片段（组件级 config——目标节点方言各自解释；bincode/serde
    /// 原生支持 `Option<Vec<u8>>`——无须 bytes 适配层）。
    #[serde(default)]
    pub config: Option<Vec<u8>>,
}

// ─────────────────────────────────────────────────────────────
// 命令与回执
// ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum WiringPhase {
    Check,
    Hold,
    Publish,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ForwardingBarrier {
    Seal,
    Wait,
    /// After every source has drained forwarding, seal each root mailbox.
    SealRoots,
    /// Collect worker receipts for the sealed roots without stopping them.
    WaitRoots,
}

/// Directory acquisition epoch for one staged release. Renewals retain this epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WiringFence {
    pub attempt: [u8; 16],
    pub epoch: u64,
}

/// Single-use permit issued on a participant's monotonic clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WiringPermit {
    pub fence: WiringFence,
    pub ticket: [u8; 16],
}

pub const WIRING_PERMIT_LIFETIME: std::time::Duration = std::time::Duration::from_secs(2);
// Outlast a participant's two seconds even at the election's +/-1% drift bound.
pub const WIRING_MIN_REMAINING_LEASE: std::time::Duration = std::time::Duration::from_millis(2100);

/// admin-v2 四命令（DEV_09 §5.1）。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum AdminCommandV2 {
    /// 部署组件（多实例——目标节点按方言执行）。
    DeployComponent {
        req_id: u64,
        component: ComponentDeploy,
    },
    /// 排空组件（优雅：等在途消息处理完或超时中止）。
    DrainComponent {
        req_id: u64,
        path_prefix: String,
        timeout_ms: u64,
    },
    /// 停组件（立即——路径前缀下全部实例）。
    StopComponent {
        req_id: u64,
        path_prefix: String,
    },
    /// 查组件状态（路径前缀匹配全部实例）。
    ComponentStatus {
        req_id: u64,
        path_prefix: String,
    },
    /// 采集运行时指标（观测五件套 P1——探针拉取全量快照）。
    MetricsReport {
        req_id: u64,
    },
    /// Availability and counter-owner identity; appended wire discriminant 5.
    MetricsReportV2 {
        req_id: u64,
    },
    /// Negotiated mirror extension; appended wire discriminant 6.
    MirrorControl {
        req_id: u64,
        command: crate::mirror_control::MirrorControl,
    },
    /// Read-only comparison of the full deployment. Returns its current generation.
    InspectComponent {
        req_id: u64,
        expected: ComponentDeploy,
    },
    /// Drain only this exact deployment generation. Never interpret name as a selector.
    RetireComponent {
        req_id: u64,
        name: String,
        generation: [u8; 16],
        timeout_ms: u64,
    },
    ResolveComponentInstance {
        req_id: u64,
        expected: ComponentDeploy,
        path: String,
    },
    BindComponentWire {
        req_id: u64,
        wire: Box<crate::component_instance::ComponentWire>,
    },
    ReconcileComponentWiring {
        req_id: u64,
        wiring: Box<crate::component_instance::ComponentWiring>,
    },
    ResolveWireTarget {
        req_id: u64,
        expected: ComponentDeploy,
        path: String,
        source_node: String,
    },
    /// Create a fresh candidate and return its exact retirement identity.
    StageComponent {
        req_id: u64,
        component: ComponentDeploy,
    },
    StageAttempt {
        req_id: u64,
        component: ComponentDeploy,
        attempt: [u8; 16],
        inspect_only: bool,
    },
    /// Validate or publish all managed alias sets for this node together.
    ReconcileNodeWiring {
        req_id: u64,
        sources: Vec<crate::component_instance::ComponentWiring>,
        validate_only: bool,
    },
    ActivateNodeWiring {
        req_id: u64,
        sources: Vec<crate::component_instance::ComponentWiring>,
        /// Big-endian journal sequence followed by a per-decision nonce.
        decision: [u8; 16],
        phase: WiringPhase,
    },
    /// Appended wire variant; an elected controller must never fall back to unfenced writes.
    ActivateElectedNodeWiring {
        req_id: u64,
        sources: Vec<crate::component_instance::ComponentWiring>,
        decision: [u8; 16],
        phase: WiringPhase,
        fence: WiringFence,
    },
    RequestWiringPermit {
        req_id: u64,
        fence: WiringFence,
    },
    ActivatePermittedNodeWiring {
        req_id: u64,
        sources: Vec<crate::component_instance::ComponentWiring>,
        decision: [u8; 16],
        phase: WiringPhase,
        permit: WiringPermit,
    },
    PrepareComponentRetirement {
        req_id: u64,
        name: String,
        generation: [u8; 16],
        phase: ForwardingBarrier,
        timeout_ms: u64,
    },
    /// Ray extension (wire discriminant 21). Retire on loss of the deploying link.
    DeployConnectionComponent {
        req_id: u64,
        component: ComponentDeploy,
    },
}

impl AdminCommandV2 {
    pub fn req_id(&self) -> u64 {
        match self {
            Self::DeployComponent { req_id, .. }
            | Self::DeployConnectionComponent { req_id, .. }
            | Self::StageComponent { req_id, .. }
            | Self::StageAttempt { req_id, .. }
            | Self::DrainComponent { req_id, .. }
            | Self::StopComponent { req_id, .. }
            | Self::ComponentStatus { req_id, .. }
            | Self::MetricsReport { req_id }
            | Self::MetricsReportV2 { req_id }
            | Self::InspectComponent { req_id, .. }
            | Self::RetireComponent { req_id, .. }
            | Self::ResolveComponentInstance { req_id, .. }
            | Self::BindComponentWire { req_id, .. }
            | Self::ReconcileComponentWiring { req_id, .. }
            | Self::ReconcileNodeWiring { req_id, .. }
            | Self::ActivateNodeWiring { req_id, .. }
            | Self::ActivateElectedNodeWiring { req_id, .. }
            | Self::RequestWiringPermit { req_id, .. }
            | Self::ActivatePermittedNodeWiring { req_id, .. }
            | Self::PrepareComponentRetirement { req_id, .. }
            | Self::ResolveWireTarget { req_id, .. }
            | Self::MirrorControl { req_id, .. } => *req_id,
        }
    }

    pub fn set_req_id(&mut self, id: u64) {
        match self {
            Self::DeployComponent { req_id, .. }
            | Self::DeployConnectionComponent { req_id, .. }
            | Self::StageComponent { req_id, .. }
            | Self::StageAttempt { req_id, .. }
            | Self::DrainComponent { req_id, .. }
            | Self::StopComponent { req_id, .. }
            | Self::ComponentStatus { req_id, .. }
            | Self::MetricsReport { req_id }
            | Self::MetricsReportV2 { req_id }
            | Self::InspectComponent { req_id, .. }
            | Self::RetireComponent { req_id, .. }
            | Self::ResolveComponentInstance { req_id, .. }
            | Self::BindComponentWire { req_id, .. }
            | Self::ReconcileComponentWiring { req_id, .. }
            | Self::ReconcileNodeWiring { req_id, .. }
            | Self::ActivateNodeWiring { req_id, .. }
            | Self::ActivateElectedNodeWiring { req_id, .. }
            | Self::RequestWiringPermit { req_id, .. }
            | Self::ActivatePermittedNodeWiring { req_id, .. }
            | Self::PrepareComponentRetirement { req_id, .. }
            | Self::ResolveWireTarget { req_id, .. }
            | Self::MirrorControl { req_id, .. } => *req_id = id,
        }
    }
}

/// 单实例状态报告。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ComponentStateReport {
    pub path: String,
    /// 方言相关状态串（parrot: starting/running/stopping/stopped；
    /// erl/ray/jvm 网关各自映射）。
    pub state: String,
    pub version: String,
}

/// admin-v2 回执（全部经 0x04 码点）。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum AdminReplyV2 {
    Deployed {
        req_id: u64,
        /// 实例路径列表（数量 = instances.instance_count()）。
        instances: Vec<String>,
    },
    Drained {
        req_id: u64,
        drained: usize,
        aborted: usize,
    },
    Stopped {
        req_id: u64,
    },
    Status {
        req_id: u64,
        states: Vec<ComponentStateReport>,
    },
    Failed {
        req_id: u64,
        /// 0x0A00+ = v2 扩展段；低段复用 ErrCode。
        code: u16,
        detail: String,
    },
    /// 指标快照回执（MetricsReport 命令的应答——观测五件套）。
    Metrics {
        req_id: u64,
        snapshot: MetricsSnapshot,
    },
    /// Measured metrics extension, appended wire discriminant 6.
    MeasuredMetrics {
        req_id: u64,
        metrics: crate::metrics::MeasuredMetrics,
    },
    /// Negotiated mirror extension; appended wire discriminant 7.
    MirrorControl {
        req_id: u64,
        result: crate::mirror_control::MirrorControlReply,
    },
    ComponentGeneration {
        req_id: u64,
        generation: [u8; 16],
        remaining: u32,
    },
    InstanceResolved {
        req_id: u64,
        generation: [u8; 16],
    },
    WireBound {
        req_id: u64,
        address: crate::component_instance::ComponentAddress,
    },
    WiringReconciled {
        req_id: u64,
        addresses: std::collections::BTreeMap<String, crate::component_instance::ComponentAddress>,
    },
    WiringPermitIssued {
        req_id: u64,
        permit: WiringPermit,
    },
}

/// 单节点指标快照（四方言网关同构产出——观测五件套 P1）。
///
/// 计数器全为「进程启动以来累计」；速率由探针侧两次采样差分计算。
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MetricsSnapshot {
    /// 采集时刻（unix 毫秒——网关侧时钟）。
    pub ts_ms: u64,
    /// 网关自报运行时（如 "erl/OTP-27"、"python/3.11.4+ray/2.9"、"jvm/21.0.3"）。
    pub runtime: String,
    // ── 连接 ──
    /// 当前活跃 TCP 连接数（已握手）。
    pub connections: u64,
    /// 累计握手成功次数。
    pub handshakes_ok: u64,
    /// 累计握手失败/断连次数。
    pub handshakes_failed: u64,
    // ── 消息 ──
    /// 累计接收 ASK 数。
    pub asks_rx: u64,
    /// 累计接收 TELL 数。
    pub tells_rx: u64,
    /// 累计发送 REPLY 数（含 REPLY_ERR）。
    pub replies_tx: u64,
    /// 累计 REPLY_ERR 数（业务错误）。
    pub reply_errs: u64,
    /// 累计接收字节数（帧体不含 TCP/IP 头）。
    pub bytes_rx: u64,
    /// 累计发送字节数。
    pub bytes_tx: u64,
    /// 累计接收 HEARTBEAT 数。
    pub heartbeats_rx: u64,
    // ── 组件（admin-v2 部署的业务组件）──
    /// 在位组件数（Deployed 未 Stop）。
    pub components: u64,
    /// 组件实例明细（path + state + version）。
    pub component_states: Vec<ComponentStateReport>,
    // ── 资源（方言相关——尽力而为）──
    /// 进程/线程/actor 数（erl=processes、jvm=actors、python=threads+ray actors）。
    pub processes: u64,
    /// 常驻内存字节（RSS——0=方言不支持）。
    pub memory_rss: u64,
    /// 网关启动时刻（unix 毫秒——0=未知）。
    pub uptime_start_ms: u64,
}

impl MetricsSnapshot {
    /// 运行时长（秒）——以采集时刻与启动时刻差分。
    pub fn uptime_secs(&self) -> u64 {
        if self.uptime_start_ms == 0 {
            0
        } else {
            self.ts_ms.saturating_sub(self.uptime_start_ms) / 1000
        }
    }
}

impl AdminReplyV2 {
    pub fn req_id(&self) -> u64 {
        match self {
            Self::Deployed { req_id, .. }
            | Self::Drained { req_id, .. }
            | Self::Stopped { req_id }
            | Self::Status { req_id, .. }
            | Self::Metrics { req_id, .. }
            | Self::MeasuredMetrics { req_id, .. }
            | Self::MirrorControl { req_id, .. }
            | Self::ComponentGeneration { req_id, .. }
            | Self::InstanceResolved { req_id, .. }
            | Self::WireBound { req_id, .. }
            | Self::WiringReconciled { req_id, .. }
            | Self::WiringPermitIssued { req_id, .. }
            | Self::Failed { req_id, .. } => *req_id,
        }
    }
}

/// v2 错误码扩展段（ErrCode 13 之后起 0x0A00——与 v1 空间隔离）。
pub mod v2_err {
    /// artifact 获取失败（uri 不可达 / sha256 不符）。
    pub const ARTIFACT_FETCH: u16 = 0x0A00;
    /// artifact 校验失败（digest 不匹配）。
    pub const ARTIFACT_DIGEST: u16 = 0x0A01;
    /// 方言不支持该 artifact 形态（如 ray 收到 Beam）。
    pub const DIALECT_MISMATCH: u16 = 0x0A02;
    /// 组件未部署（Stop/Status/Drain 找不到实例）。
    pub const COMPONENT_NOT_FOUND: u16 = 0x0A03;
    /// drain 超时中止。
    pub const DRAIN_TIMEOUT: u16 = 0x0A04;
    /// B2：Props 工厂名未注册（find_factory 未命中）。
    pub const FACTORY_NOT_FOUND: u16 = 0x0A05;
    /// B2：实例 spawn 失败（路径冲突 / 调度器拒绝等）。
    pub const SPAWN_FAILED: u16 = 0x0A06;
    pub const MIRROR_CONTROL: u16 = 0x0A07;
    pub const COMPONENT_CHANGED: u16 = 0x0A08;
}

// ─────────────────────────────────────────────────────────────
// 编解码（[u8 tag][bincode(body)]）
// ─────────────────────────────────────────────────────────────

pub use crate::admin::sys_event_tag;

/// 编码 v2 命令（tag 0x03）。
pub fn encode_admin_cmd_v2(cmd: &AdminCommandV2) -> bytes::Bytes {
    let mut b = BytesMut::new();
    b.extend_from_slice(&[sys_event_tag::ADMIN_CMD_V2]);
    b.extend_from_slice(&bincode::serde::encode_to_vec(cmd, bincode::config::standard()).unwrap());
    b.freeze()
}

/// 编码 v2 回执（tag 0x04）。
pub fn encode_admin_reply_v2(r: &AdminReplyV2) -> bytes::Bytes {
    let mut b = BytesMut::new();
    b.extend_from_slice(&[sys_event_tag::ADMIN_REPLY_V2]);
    b.extend_from_slice(&bincode::serde::encode_to_vec(r, bincode::config::standard()).unwrap());
    b.freeze()
}

/// v2 回执帧构造（目标节点 → 发起方；cid = req_id）。
pub fn reply_frame_v2(req_id: u64, reply_to: &str, reply: &AdminReplyV2) -> Frame {
    Frame {
        header: crate::frame::FrameHeader {
            frame_len: 0,
            version: crate::frame::PROTOCOL_VERSION,
            frame_type: frame_type::SYSTEM_EVENT,
            flags: 0,
            correlation_id: req_id,
            hop_count: 0,
            hop_limit: 8,
            seq: crate::frame::SEQ_NONE,
        },
        path: reply_to.to_string(),
        type_key: String::new(),
        payload: encode_admin_reply_v2(reply),
    }
}

/// v2 Failed 回执便捷构造。
pub fn failed_v2(req_id: u64, code: u16, detail: impl Into<String>) -> AdminReplyV2 {
    AdminReplyV2::Failed {
        req_id,
        code,
        detail: detail.into(),
    }
}

/// ErrCode → v2 回执码（低段直接透传数值）。
pub fn from_errcode(c: ErrCode) -> u16 {
    c as u16
}

// ─────────────────────────────────────────────────────────────
// 目标节点侧执行器 trait（方言挂接点）
// ─────────────────────────────────────────────────────────────

/// 组件生命周期执行器（目标节点方言实现：parrot Executor / ray / erl / jvm 网关）。
///
/// `handle_admin_command_v2` 按 req_id 匹配回执；本 trait 的四个方法
/// 返回 `AdminReplyV2`（req_id 已由调用方回填）。
#[async_trait::async_trait]
pub trait ComponentExecutor: Send + Sync {
    async fn prepare_component_retirement(
        &self,
        req_id: u64,
        _name: &str,
        _generation: [u8; 16],
        _phase: ForwardingBarrier,
        _timeout_ms: u64,
    ) -> AdminReplyV2 {
        failed_v2(
            req_id,
            v2_err::DIALECT_MISMATCH,
            "component forwarding retirement barrier is unsupported",
        )
    }
    async fn request_wiring_permit(&self, req_id: u64, _fence: WiringFence) -> AdminReplyV2 {
        failed_v2(
            req_id,
            v2_err::DIALECT_MISMATCH,
            "release wiring permits are unsupported",
        )
    }
    async fn activate_permitted_node_wiring(
        &self,
        req_id: u64,
        _sources: &[crate::component_instance::ComponentWiring],
        _decision: [u8; 16],
        _phase: WiringPhase,
        _permit: WiringPermit,
    ) -> AdminReplyV2 {
        failed_v2(
            req_id,
            v2_err::DIALECT_MISMATCH,
            "release wiring permits are unsupported",
        )
    }
    async fn activate_elected_node_wiring(
        &self,
        req_id: u64,
        _sources: &[crate::component_instance::ComponentWiring],
        _decision: [u8; 16],
        _phase: WiringPhase,
        _fence: WiringFence,
    ) -> AdminReplyV2 {
        failed_v2(
            req_id,
            v2_err::DIALECT_MISMATCH,
            "elected wiring barriers are unsupported",
        )
    }
    async fn activate_node_wiring(
        &self,
        req_id: u64,
        _sources: &[crate::component_instance::ComponentWiring],
        _decision: [u8; 16],
        _phase: WiringPhase,
    ) -> AdminReplyV2 {
        failed_v2(
            req_id,
            v2_err::DIALECT_MISMATCH,
            "wiring activation barriers are unsupported",
        )
    }
    async fn reconcile_node_wiring(
        &self,
        req_id: u64,
        _sources: &[crate::component_instance::ComponentWiring],
        _validate_only: bool,
    ) -> AdminReplyV2 {
        failed_v2(
            req_id,
            v2_err::DIALECT_MISMATCH,
            "node wiring groups are unsupported",
        )
    }
    async fn resolve_wire_target(
        &self,
        req_id: u64,
        _expected: &ComponentDeploy,
        _path: &str,
        _source_node: &str,
    ) -> AdminReplyV2 {
        failed_v2(
            req_id,
            v2_err::DIALECT_MISMATCH,
            "wire target authorization is unsupported",
        )
    }
    async fn reconcile_wiring(
        &self,
        req_id: u64,
        _wiring: &crate::component_instance::ComponentWiring,
    ) -> AdminReplyV2 {
        failed_v2(
            req_id,
            v2_err::DIALECT_MISMATCH,
            "manifest wiring is unsupported",
        )
    }
    async fn bind_wire(
        &self,
        req_id: u64,
        _wire: &crate::component_instance::ComponentWire,
    ) -> AdminReplyV2 {
        failed_v2(
            req_id,
            v2_err::DIALECT_MISMATCH,
            "component wiring is unsupported",
        )
    }
    async fn deploy(&self, req_id: u64, c: &ComponentDeploy) -> AdminReplyV2;
    async fn stage(&self, req_id: u64, _component: &ComponentDeploy) -> AdminReplyV2 {
        failed_v2(
            req_id,
            v2_err::DIALECT_MISMATCH,
            "candidate staging unsupported",
        )
    }
    async fn stage_attempt(
        &self,
        req_id: u64,
        _component: &ComponentDeploy,
        _attempt: [u8; 16],
        _inspect_only: bool,
    ) -> AdminReplyV2 {
        failed_v2(
            req_id,
            v2_err::DIALECT_MISMATCH,
            "recoverable staging unsupported",
        )
    }
    async fn drain(&self, req_id: u64, prefix: &str, timeout_ms: u64) -> AdminReplyV2;
    async fn stop(&self, req_id: u64, prefix: &str) -> AdminReplyV2;
    async fn status(&self, req_id: u64, prefix: &str) -> AdminReplyV2;
    async fn inspect(&self, req_id: u64, _expected: &ComponentDeploy) -> AdminReplyV2 {
        failed_v2(
            req_id,
            v2_err::DIALECT_MISMATCH,
            "component generations are unsupported",
        )
    }
    async fn resolve_instance(
        &self,
        req_id: u64,
        _expected: &ComponentDeploy,
        _path: &str,
    ) -> AdminReplyV2 {
        failed_v2(
            req_id,
            v2_err::DIALECT_MISMATCH,
            "component instance delivery is unsupported",
        )
    }
    async fn retire(
        &self,
        req_id: u64,
        _name: &str,
        _generation: [u8; 16],
        _timeout_ms: u64,
    ) -> AdminReplyV2 {
        failed_v2(
            req_id,
            v2_err::DIALECT_MISMATCH,
            "generation-bound retirement is unsupported",
        )
    }
    /// Legacy snapshot. An unimplemented producer must not invent zero values.
    async fn metrics(&self, req_id: u64) -> AdminReplyV2 {
        failed_v2(
            req_id,
            v2_err::DIALECT_MISMATCH,
            "executor does not provide legacy metrics",
        )
    }
    /// Runtime fields owned by this executor; remote transport metrics are
    /// supplied independently by RemoteActorSystem. Unset bits are unavailable.
    async fn measured_metrics(&self) -> crate::metrics::MeasuredMetrics {
        crate::metrics::MeasuredMetrics::default()
    }
}

/// 目标节点侧：处理入站 AdminCommandV2（无执行器 → Failed DIALECT_MISMATCH）。
pub async fn handle_admin_command_v2(
    cmd: AdminCommandV2,
    executor: Option<&dyn ComponentExecutor>,
    back: &crate::transport::FrameSender,
    reply_to: &str,
) {
    let cleanup = crate::ingress::unwind::Cleanup::default();
    let mut close = cleanup.close_on_failure(back);
    let req_id = cmd.req_id();
    let reply = execute_admin_command_v2(cmd, executor, &cleanup).await;
    close.disarm();
    back.send_reply(reply_frame_v2(req_id, reply_to, &reply));
}

/// Produce a reply before the caller retires its owned executor and publishes it.
pub(crate) async fn execute_admin_command_v2(
    cmd: AdminCommandV2,
    executor: Option<&dyn ComponentExecutor>,
    cleanup: &crate::ingress::unwind::Cleanup,
) -> AdminReplyV2 {
    use crate::ingress::unwind;
    let req_id = cmd.req_id();
    let result = match (executor, cmd) {
        (
            Some(ex),
            AdminCommandV2::StageAttempt {
                req_id,
                component,
                attempt,
                inspect_only,
            },
        ) => {
            unwind::run(cleanup, || {
                ex.stage_attempt(req_id, &component, attempt, inspect_only)
            })
            .await
        }
        (Some(ex), AdminCommandV2::StageComponent { req_id, component }) => {
            unwind::run(cleanup, || ex.stage(req_id, &component)).await
        }
        (Some(ex), AdminCommandV2::DeployComponent { req_id, component }) => {
            unwind::run(cleanup, || ex.deploy(req_id, &component)).await
        }
        (
            Some(ex),
            AdminCommandV2::DrainComponent {
                req_id,
                path_prefix,
                timeout_ms,
            },
        ) => unwind::run(cleanup, || ex.drain(req_id, &path_prefix, timeout_ms)).await,
        (
            Some(ex),
            AdminCommandV2::StopComponent {
                req_id,
                path_prefix,
            },
        ) => unwind::run(cleanup, || ex.stop(req_id, &path_prefix)).await,
        (
            Some(ex),
            AdminCommandV2::ComponentStatus {
                req_id,
                path_prefix,
            },
        ) => unwind::run(cleanup, || ex.status(req_id, &path_prefix)).await,
        (Some(ex), AdminCommandV2::InspectComponent { req_id, expected }) => {
            unwind::run(cleanup, || ex.inspect(req_id, &expected)).await
        }
        (
            Some(ex),
            AdminCommandV2::RetireComponent {
                req_id,
                name,
                generation,
                timeout_ms,
            },
        ) => unwind::run(cleanup, || ex.retire(req_id, &name, generation, timeout_ms)).await,
        (
            Some(ex),
            AdminCommandV2::ResolveComponentInstance {
                req_id,
                expected,
                path,
            },
        ) => unwind::run(cleanup, || ex.resolve_instance(req_id, &expected, &path)).await,
        (Some(ex), AdminCommandV2::BindComponentWire { req_id, wire }) => {
            unwind::run(cleanup, || ex.bind_wire(req_id, &wire)).await
        }
        (
            Some(ex),
            AdminCommandV2::ActivateNodeWiring {
                req_id,
                sources,
                decision,
                phase,
            },
        ) => {
            unwind::run(cleanup, || {
                ex.activate_node_wiring(req_id, &sources, decision, phase)
            })
            .await
        }
        (
            Some(ex),
            AdminCommandV2::ActivateElectedNodeWiring {
                req_id,
                sources,
                decision,
                phase,
                fence,
            },
        ) => {
            unwind::run(cleanup, || {
                ex.activate_elected_node_wiring(req_id, &sources, decision, phase, fence)
            })
            .await
        }
        (Some(ex), AdminCommandV2::RequestWiringPermit { req_id, fence }) => {
            unwind::run(cleanup, || ex.request_wiring_permit(req_id, fence)).await
        }
        (
            Some(ex),
            AdminCommandV2::ActivatePermittedNodeWiring {
                req_id,
                sources,
                decision,
                phase,
                permit,
            },
        ) => {
            unwind::run(cleanup, || {
                ex.activate_permitted_node_wiring(req_id, &sources, decision, phase, permit)
            })
            .await
        }
        (
            Some(ex),
            AdminCommandV2::PrepareComponentRetirement {
                req_id,
                name,
                generation,
                phase,
                timeout_ms,
            },
        ) => {
            unwind::run(cleanup, || {
                ex.prepare_component_retirement(req_id, &name, generation, phase, timeout_ms)
            })
            .await
        }
        (Some(ex), AdminCommandV2::ReconcileComponentWiring { req_id, wiring }) => {
            unwind::run(cleanup, || ex.reconcile_wiring(req_id, &wiring)).await
        }
        (
            Some(ex),
            AdminCommandV2::ReconcileNodeWiring {
                req_id,
                sources,
                validate_only,
            },
        ) => {
            unwind::run(cleanup, || {
                ex.reconcile_node_wiring(req_id, &sources, validate_only)
            })
            .await
        }
        (
            Some(ex),
            AdminCommandV2::ResolveWireTarget {
                req_id,
                expected,
                path,
                source_node,
            },
        ) => {
            unwind::run(cleanup, || {
                ex.resolve_wire_target(req_id, &expected, &path, &source_node)
            })
            .await
        }
        (Some(ex), AdminCommandV2::MetricsReport { req_id }) => {
            unwind::run(cleanup, || ex.metrics(req_id)).await
        }
        (Some(ex), AdminCommandV2::MetricsReportV2 { req_id }) => {
            unwind::run(cleanup, || ex.measured_metrics())
                .await
                .map(|metrics| AdminReplyV2::MeasuredMetrics { req_id, metrics })
        }
        (Some(_), AdminCommandV2::DeployConnectionComponent { .. }) => Ok(failed_v2(
            req_id,
            v2_err::DIALECT_MISMATCH,
            "connection-owned deployments require a supporting gateway",
        )),
        (Some(_), AdminCommandV2::MirrorControl { .. }) => Ok(failed_v2(
            req_id,
            v2_err::DIALECT_MISMATCH,
            "mirror commands require the owning remote system",
        )),
        (None, _) => Ok(failed_v2(
            req_id,
            v2_err::DIALECT_MISMATCH,
            "no ComponentExecutor installed on this node",
        )),
    };
    let reply = result.unwrap_or_else(|()| {
        failed_v2(
            req_id,
            ErrCode::ProtocolViolation as u16,
            "component executor panicked",
        )
    });
    finish_admin_reply_v2(req_id, reply, cleanup.failed())
}

pub(crate) fn finish_admin_reply_v2(
    req_id: u64,
    reply: AdminReplyV2,
    cleanup_failed: bool,
) -> AdminReplyV2 {
    if reply.req_id() != req_id {
        failed_v2(
            req_id,
            ErrCode::ProtocolViolation as u16,
            "executor returned a different request id",
        )
    } else if cleanup_failed && !matches!(reply, AdminReplyV2::Failed { .. }) {
        failed_v2(
            req_id,
            ErrCode::ProtocolViolation as u16,
            "component executor cleanup panicked",
        )
    } else {
        reply
    }
}

/// Bounded administrative callbacks with optional physical connection binding.
pub type AdminPendingV2 = crate::admin_pending::Pending<AdminReplyV2>;

// ─────────────────────────────────────────────────────────────
// golden vectors（B1 冻结件——只增不改；修改 = 协议 break）
// ─────────────────────────────────────────────────────────────

/// admin-v2 golden vector：固定命令/回执 → 固定 payload 字节。
/// 四语言（rust/erl/ray/jvm）共享的 admin-v2 wire 事实源。
pub struct AdminV2Vector {
    pub name: &'static str,
    /// 编码后完整 payload（含首字节 tag）。
    pub bytes: Vec<u8>,
}

/// 冻结向量集（OnceLock——内容确定性；dump-vectors 二进制从此导出）。
pub fn admin_v2_vectors() -> &'static [AdminV2Vector] {
    static V: std::sync::OnceLock<Vec<AdminV2Vector>> = std::sync::OnceLock::new();
    V.get_or_init(|| {
        vec![
            AdminV2Vector {
                name: "v2-deploy-props-singleton",
                bytes: encode_admin_cmd_v2(&AdminCommandV2::DeployComponent {
                    req_id: 1,
                    component: ComponentDeploy {
                        name: "echo".into(),
                        version: "1.0.0".into(),
                        artifact: AdminArtifactRef::Props {
                            factory: "app.echo".into(),
                        },
                        instances: AdminInstancePolicy::Singleton,
                        config: None,
                    },
                })
                .to_vec(),
            },
            AdminV2Vector {
                name: "v2-drain",
                bytes: encode_admin_cmd_v2(&AdminCommandV2::DrainComponent {
                    req_id: 2,
                    path_prefix: "/user/idx".into(),
                    timeout_ms: 5000,
                })
                .to_vec(),
            },
            AdminV2Vector {
                name: "v2-stop",
                bytes: encode_admin_cmd_v2(&AdminCommandV2::StopComponent {
                    req_id: 3,
                    path_prefix: "/user/idx".into(),
                })
                .to_vec(),
            },
            AdminV2Vector {
                name: "v2-status",
                bytes: encode_admin_cmd_v2(&AdminCommandV2::ComponentStatus {
                    req_id: 4,
                    path_prefix: "/user/".into(),
                })
                .to_vec(),
            },
            AdminV2Vector {
                name: "v2-reply-deployed",
                bytes: encode_admin_reply_v2(&AdminReplyV2::Deployed {
                    req_id: 1,
                    instances: vec!["/user/echo".into()],
                })
                .to_vec(),
            },
            AdminV2Vector {
                name: "v2-reply-failed",
                bytes: encode_admin_reply_v2(&AdminReplyV2::Failed {
                    req_id: 9,
                    code: v2_err::DIALECT_MISMATCH,
                    detail: "no executor".into(),
                })
                .to_vec(),
            },
        ]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── 码点常量（2）──────────────────────────────────────
    #[test]
    fn tag_constants() {
        assert_eq!(sys_event_tag::ADMIN_CMD_V2, 0x03);
        assert_eq!(sys_event_tag::ADMIN_REPLY_V2, 0x04);
        // v1 码点不变（Y1）
        assert_eq!(sys_event_tag::ADMIN_CMD, 0x01);
        assert_eq!(sys_event_tag::ADMIN_REPLY, 0x02);
    }

    // ── 四命令 roundtrip（4）─────────────────────────────
    #[test]
    fn roundtrip_deploy() {
        let cmd = AdminCommandV2::DeployComponent {
            req_id: 1,
            component: ComponentDeploy {
                name: "crawler".into(),
                version: "1.2.0".into(),
                artifact: AdminArtifactRef::Props {
                    factory: "crawler.v2".into(),
                },
                instances: AdminInstancePolicy::Sharded { count: 3 },
                config: Some(b"[worker]\nconcurrency = 4\n".to_vec()),
            },
        };
        let p = encode_admin_cmd_v2(&cmd);
        assert_eq!(p[0], 0x03);
        let (got, _): (AdminCommandV2, usize) =
            bincode::serde::decode_from_slice(&p[1..], bincode::config::standard()).unwrap();
        assert_eq!(got, cmd);
    }

    #[test]
    fn roundtrip_drain_stop_status() {
        let cmds = [
            AdminCommandV2::DrainComponent {
                req_id: 2,
                path_prefix: "/user/idx".into(),
                timeout_ms: 5000,
            },
            AdminCommandV2::StopComponent {
                req_id: 3,
                path_prefix: "/user/idx".into(),
            },
            AdminCommandV2::ComponentStatus {
                req_id: 4,
                path_prefix: "/user/".into(),
            },
        ];
        for c in cmds {
            let p = encode_admin_cmd_v2(&c);
            assert_eq!(p[0], 0x03);
            let (got, _): (AdminCommandV2, usize) =
                bincode::serde::decode_from_slice(&p[1..], bincode::config::standard()).unwrap();
            assert_eq!(got, c);
        }
    }

    // ── 回执 roundtrip（3）────────────────────────────────
    #[test]
    fn roundtrip_replies() {
        let rs = [
            AdminReplyV2::Deployed {
                req_id: 1,
                instances: vec!["/user/c-0".into(), "/user/c-1".into()],
            },
            AdminReplyV2::Drained {
                req_id: 2,
                drained: 3,
                aborted: 1,
            },
            AdminReplyV2::Status {
                req_id: 4,
                states: vec![ComponentStateReport {
                    path: "/user/c-0".into(),
                    state: "running".into(),
                    version: "1.2.0".into(),
                }],
            },
        ];
        for r in rs {
            let p = encode_admin_reply_v2(&r);
            assert_eq!(p[0], 0x04);
            let (got, _): (AdminReplyV2, usize) =
                bincode::serde::decode_from_slice(&p[1..], bincode::config::standard()).unwrap();
            assert_eq!(got, r);
        }
    }

    #[test]
    fn roundtrip_failed_with_v2_code() {
        let r = failed_v2(9, v2_err::ARTIFACT_DIGEST, "sha256 mismatch");
        let p = encode_admin_reply_v2(&r);
        let (got, _): (AdminReplyV2, usize) =
            bincode::serde::decode_from_slice(&p[1..], bincode::config::standard()).unwrap();
        assert_eq!(got, r);
        assert_eq!(got.req_id(), 9);
    }

    // ── decode_sys_event 集成（v1 入口认识 0x03/0x04）（3）
    #[test]
    fn sys_event_dispatches_v2_cmd() {
        let cmd = AdminCommandV2::StopComponent {
            req_id: 5,
            path_prefix: "/user/x".into(),
        };
        let p = encode_admin_cmd_v2(&cmd);
        match crate::admin::decode_sys_event(&p).unwrap() {
            crate::admin::SysEvent::AdminCommandV2(got) => assert_eq!(got, cmd),
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn sys_event_dispatches_v2_reply() {
        let r = AdminReplyV2::Stopped { req_id: 6 };
        let p = encode_admin_reply_v2(&r);
        match crate::admin::decode_sys_event(&p).unwrap() {
            crate::admin::SysEvent::AdminReplyV2(got) => assert_eq!(got, r),
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn unknown_tag_still_rejected() {
        let err = crate::admin::decode_sys_event(&[0x99, 0, 0]).unwrap_err();
        assert!(err.to_string().contains("unknown SYSTEM_EVENT tag"));
    }

    // ── req_id 读写（2）───────────────────────────────────
    #[test]
    fn req_id_accessors() {
        let mut c = AdminCommandV2::ComponentStatus {
            req_id: 0,
            path_prefix: "/".into(),
        };
        assert_eq!(c.req_id(), 0);
        c.set_req_id(42);
        assert_eq!(c.req_id(), 42);
    }

    #[test]
    fn reply_req_id_all_variants() {
        let rs = [
            AdminReplyV2::Deployed {
                req_id: 1,
                instances: vec![],
            },
            AdminReplyV2::Drained {
                req_id: 2,
                drained: 0,
                aborted: 0,
            },
            AdminReplyV2::Stopped { req_id: 3 },
            AdminReplyV2::Status {
                req_id: 4,
                states: vec![],
            },
            AdminReplyV2::Failed {
                req_id: 5,
                code: 0x0A00,
                detail: String::new(),
            },
        ];
        for (i, r) in rs.iter().enumerate() {
            assert_eq!(r.req_id(), (i + 1) as u64);
        }
    }

    // ── artifact 形态全覆盖（6）──────────────────────────
    #[test]
    fn artifact_all_kinds_roundtrip() {
        let arts = [
            AdminArtifactRef::Props {
                factory: "f".into(),
            },
            AdminArtifactRef::Beam {
                app: "frontier".into(),
                uri: None,
            },
            AdminArtifactRef::PyModule {
                module: "crawler_jobs".into(),
                runtime_env: None,
                uri: None,
            },
            AdminArtifactRef::Jvm {
                main_class: "parrot.Crawler".into(),
                coords: Some("file:///tmp/a.jar".into()),
                uri: None,
            },
            AdminArtifactRef::Wasm {
                digest: "sha256:aa".into(),
                uri: "file:///tmp/a.wasm".into(),
            },
            AdminArtifactRef::Dylib {
                digest: "sha256:bb".into(),
                uri: "file:///tmp/liba.so".into(),
                abi: 1,
            },
        ];
        for a in arts {
            let d = ComponentDeploy {
                name: "x".into(),
                version: "0.0.1".into(),
                artifact: a.clone(),
                instances: AdminInstancePolicy::Singleton,
                config: None,
            };
            let bytes = bincode::serde::encode_to_vec(&d, bincode::config::standard())
                .unwrap_or_else(|e| panic!("encode {:#?}: {e}", d.artifact));
            let (got, _): (ComponentDeploy, usize) =
                bincode::serde::decode_from_slice(&bytes, bincode::config::standard())
                    .unwrap_or_else(|e| panic!("decode {:#?}: {e}", d.artifact));
            assert_eq!(got, d);
        }
    }

    // ── 实例策略（3）─────────────────────────────────────
    #[test]
    fn instance_policy_counts() {
        assert_eq!(AdminInstancePolicy::Singleton.instance_count(), 1);
        assert_eq!(AdminInstancePolicy::Pool { count: 4 }.instance_count(), 4);
        assert_eq!(
            AdminInstancePolicy::Sharded { count: 8 }.instance_count(),
            8
        );
    }

    #[test]
    fn instance_policy_serde_shape() {
        // externally tagged——与 parrot-app InstancePolicy TOML 形态一致
        let s = serde_json::to_string(&AdminInstancePolicy::Pool { count: 3 }).unwrap();
        assert_eq!(s, r#"{"Pool":{"count":3}}"#);
    }

    #[test]
    fn config_none_default() {
        // config 字段缺省（serde default）——旧载荷兼容
        let bytes = bincode::serde::encode_to_vec(
            &ComponentDeploy {
                name: "n".into(),
                version: "1".into(),
                artifact: AdminArtifactRef::Props {
                    factory: "f".into(),
                },
                instances: AdminInstancePolicy::Singleton,
                config: None,
            },
            bincode::config::standard(),
        )
        .unwrap();
        let (got, _): (ComponentDeploy, usize) =
            bincode::serde::decode_from_slice(&bytes, bincode::config::standard()).unwrap();
        assert!(got.config.is_none());
    }

    // ── pending 表（3）────────────────────────────────────
    #[tokio::test]
    async fn pending_v2_complete_routing() {
        let p = AdminPendingV2::default();
        let (tx, rx) = tokio::sync::oneshot::channel();
        p.insert(7, tx).unwrap();
        assert!(p.complete(AdminReplyV2::Stopped { req_id: 7 }));
        assert!(matches!(rx.await, Ok(AdminReplyV2::Stopped { req_id: 7 })));
        assert!(!p.complete(AdminReplyV2::Stopped { req_id: 7 }), "迟到回执");
    }

    #[tokio::test]
    async fn pending_v2_fail_all() {
        let p = AdminPendingV2::default();
        let (tx, rx) = tokio::sync::oneshot::channel();
        p.insert(8, tx).unwrap();
        p.fail_all("system shutdown");
        match rx.await {
            Ok(AdminReplyV2::Failed { code, detail, .. }) => {
                assert_eq!(code, ErrCode::ConnectionLost as u16);
                assert_eq!(detail, "system shutdown");
            }
            other => panic!("wrong: {other:?}"),
        }
    }

    #[test]
    fn v2_err_codes_in_extension_range() {
        const _: () = assert!(v2_err::ARTIFACT_FETCH >= 0x0A00);
        const _: () = assert!(v2_err::ARTIFACT_DIGEST >= 0x0A00);
        const _: () = assert!(v2_err::DIALECT_MISMATCH >= 0x0A00);
        const _: () = assert!(v2_err::COMPONENT_NOT_FOUND >= 0x0A00);
        const _: () = assert!(v2_err::DRAIN_TIMEOUT >= 0x0A00);
        const _: () = assert!(v2_err::FACTORY_NOT_FOUND >= 0x0A00);
        const _: () = assert!(v2_err::SPAWN_FAILED >= 0x0A00);
        // 与 v1 段隔离（运行时值断言——依赖 ErrCode 数值）
        assert!(v2_err::ARTIFACT_FETCH > ErrCode::Forbidden as u16);
    }

    // ── 执行器分发（3）────────────────────────────────────
    struct CountingExecutor {
        hits: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ComponentExecutor for CountingExecutor {
        async fn deploy(&self, req_id: u64, _c: &ComponentDeploy) -> AdminReplyV2 {
            self.hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            AdminReplyV2::Deployed {
                req_id,
                instances: vec!["/user/x".into()],
            }
        }
        async fn drain(&self, _req_id: u64, _p: &str, _t: u64) -> AdminReplyV2 {
            unreachable!()
        }
        async fn stop(&self, _req_id: u64, _p: &str) -> AdminReplyV2 {
            unreachable!()
        }
        async fn status(&self, _req_id: u64, _p: &str) -> AdminReplyV2 {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn executor_dispatch_deploy() {
        let ex = CountingExecutor {
            hits: std::sync::atomic::AtomicUsize::new(0),
        };
        let cmd = AdminCommandV2::DeployComponent {
            req_id: 11,
            component: ComponentDeploy {
                name: "x".into(),
                version: "1".into(),
                artifact: AdminArtifactRef::Props {
                    factory: "f".into(),
                },
                instances: AdminInstancePolicy::Singleton,
                config: None,
            },
        };
        // 直接调执行器（不经网络——handle 的分发逻辑另有帧级测试）
        let r = ex
            .deploy(
                cmd.req_id(),
                match &cmd {
                    AdminCommandV2::DeployComponent { component, .. } => component,
                    _ => unreachable!(),
                },
            )
            .await;
        assert!(matches!(r, AdminReplyV2::Deployed { .. }));
        assert_eq!(ex.hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    // ── 帧构造（2）───────────────────────────────────────
    #[test]
    fn reply_frame_shape() {
        let f = reply_frame_v2(
            9,
            "parrot://n1/_admin",
            &AdminReplyV2::Stopped { req_id: 9 },
        );
        assert_eq!(f.header.frame_type, frame_type::SYSTEM_EVENT);
        assert_eq!(f.header.correlation_id, 9);
        assert_eq!(f.path, "parrot://n1/_admin");
        assert_eq!(f.payload[0], 0x04);
    }

    #[test]
    fn from_errcode_passthrough() {
        assert_eq!(from_errcode(ErrCode::ActorNotFound), 1);
        assert_eq!(from_errcode(ErrCode::Forbidden), 13);
    }

    // ── golden vectors 冻结断言（3）───────────────────────
    #[test]
    fn golden_vectors_deterministic() {
        let v1 = admin_v2_vectors();
        let v2 = admin_v2_vectors();
        assert!(std::ptr::eq(v1, v2), "OnceLock 单例");
        for (i, v) in v1.iter().enumerate() {
            assert!(!v.bytes.is_empty());
            let expect_tag = if i < 4 {
                sys_event_tag::ADMIN_CMD_V2
            } else {
                sys_event_tag::ADMIN_REPLY_V2
            };
            assert_eq!(v.bytes[0], expect_tag, "{} tag", v.name);
        }
    }

    #[test]
    fn golden_vectors_decode_back() {
        for v in admin_v2_vectors() {
            let ev = crate::admin::decode_sys_event(&v.bytes)
                .unwrap_or_else(|e| panic!("{}: {e}", v.name));
            match &ev {
                crate::admin::SysEvent::AdminCommandV2(_)
                | crate::admin::SysEvent::AdminReplyV2(_) => {}
                other => panic!("{}: wrong variant {other:?}", v.name),
            }
        }
    }

    #[test]
    fn golden_deploy_cmd_stable_bytes() {
        // 首字节 tag + bincode 变体索引 + varint req_id（standard config：
        // 变长整数——req_id=1 单字节 0x01）确定性。
        let v = &admin_v2_vectors()[0];
        assert_eq!(v.name, "v2-deploy-props-singleton");
        assert_eq!(v.bytes[0], 0x03);
        assert_eq!(v.bytes[1], 0x00); // variant index: DeployComponent = 0
        assert_eq!(v.bytes[2], 0x01); // req_id = 1（varint）
        assert_eq!(v.bytes[3], 0x04); // name 长度 varint = 4
        assert_eq!(&v.bytes[4..8], b"echo");
    }

    #[test]
    fn golden_failed_reply_code_in_v2_range() {
        let v = &admin_v2_vectors()[5];
        assert_eq!(v.name, "v2-reply-failed");
        assert_eq!(v.bytes[0], 0x04);
        // Failed 变体 = 4：编码确定性（外部帧只验证可解性——具体字段偏移
        // 由 decode 断言）
        match crate::admin::decode_sys_event(&v.bytes).unwrap() {
            crate::admin::SysEvent::AdminReplyV2(AdminReplyV2::Failed { code, detail, .. }) => {
                assert_eq!(code, v2_err::DIALECT_MISMATCH);
                assert_eq!(detail, "no executor");
            }
            other => panic!("wrong: {other:?}"),
        }
    }

    // ── 观测五件套：MetricsReport 命令 + Metrics 回执往返 ──────────

    #[test]
    fn metrics_cmd_roundtrip() {
        let cmd = AdminCommandV2::MetricsReport { req_id: 42 };
        let bytes = encode_admin_cmd_v2(&cmd);
        assert_eq!(bytes[0], sys_event_tag::ADMIN_CMD_V2);
        assert_eq!(bytes[1], 0x04); // 变体索引 4（第五命令）
        match crate::admin::decode_sys_event(&bytes).unwrap() {
            crate::admin::SysEvent::AdminCommandV2(AdminCommandV2::MetricsReport { req_id }) => {
                assert_eq!(req_id, 42)
            }
            other => panic!("wrong: {other:?}"),
        }
    }

    #[test]
    fn metrics_reply_roundtrip_full_snapshot() {
        let snap = MetricsSnapshot {
            ts_ms: 1_760_000_000_000,
            runtime: "erl/OTP-27".into(),
            connections: 3,
            handshakes_ok: 5,
            handshakes_failed: 1,
            asks_rx: 100,
            tells_rx: 7,
            replies_tx: 98,
            reply_errs: 2,
            bytes_rx: 123_456,
            bytes_tx: 234_567,
            heartbeats_rx: 89,
            components: 2,
            component_states: vec![ComponentStateReport {
                path: "/user/frontier".into(),
                state: "running".into(),
                version: "1.0.0".into(),
            }],
            processes: 42,
            memory_rss: 68_000_000,
            uptime_start_ms: 1_759_999_000_000,
        };
        let r = AdminReplyV2::Metrics {
            req_id: 7,
            snapshot: snap.clone(),
        };
        let bytes = encode_admin_reply_v2(&r);
        assert_eq!(bytes[0], sys_event_tag::ADMIN_REPLY_V2);
        assert_eq!(bytes[1], 0x05); // Metrics 变体（Failed 之后）
        match crate::admin::decode_sys_event(&bytes).unwrap() {
            crate::admin::SysEvent::AdminReplyV2(AdminReplyV2::Metrics { req_id, snapshot }) => {
                assert_eq!(req_id, 7);
                assert_eq!(snapshot, snap);
                assert_eq!(snapshot.uptime_secs(), 1000);
            }
            other => panic!("wrong: {other:?}"),
        }
    }

    #[test]
    fn metrics_default_snapshot_is_all_zero() {
        let s = MetricsSnapshot::default();
        assert_eq!(s.uptime_secs(), 0); // uptime_start_ms=0 → 未知
        assert_eq!((s.connections, s.asks_rx, s.bytes_rx), (0, 0, 0));
    }
}
