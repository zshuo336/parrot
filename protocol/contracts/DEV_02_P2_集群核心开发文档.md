# DEV_02 · P2 集群核心开发文档（SWIM / Receptionist / QUIC / mTLS / akka 网关 / pb 栈）

> 状态：**开发文档（实施合同）** · 2026-10-04 · 基准 commit `9e35fc0` + DEV_01 交付后
> 设计依据：[06 P2-P4 详细设计](./TECH_DESIGN_06_P2-P4集群与联邦详细设计.md) 第一部分（P2.0-P2.5）+ [07 §4](./TECH_DESIGN_07_异构联邦协议设计.md)（传输/帧以 07 为准）
> 前置：DEV_01 全部 DoD 通过（parrot-remote crate 存在且 RC1-RC8 绿）
> 上位约束：[07 §14.6 E5](./TECH_DESIGN_07_异构联邦协议设计.md)；依赖白名单（quinn/rumqttc 不在本阶段——本阶段新增仅 quinn + prost + tokio-rustls，均已在决策档）

---

## 0. 范围与红线

**做**：SWIM membership（K1）+ Receptionist（K2）+ QuicTransport（K3）+ mTLS（K4）+ akka JVM 网关（K5）+ pb 编码栈（随 K5）+ **K0 远程 spawn 管理协议（admin.rs）** + 集成语义复跑（K6）。

**不做（红线）**：
- RouteGossip / Directory / RESOLVE 帧（P5——SYSTEM_EVENT 只承载 MembershipGossip 与 ReceptionistSync 与 AdminCommand）
- digest/push-pull 全量同步（n≤200 全量 gossip；06 I6 ⚠ 转 P6）
- **跨节点自动选址 spawn**（K0 只做"指定节点按名 spawn"；"任意节点自动选址"是 P4 sharding 实体激活语义，依赖 D1 哈希环——勿提前实现）
- sharding/singleton（P4）
- 网关多连接 accept（mesh 模式网关是 P5 项；P2 网关挂 hub/单连接形态——07 §8.2）

**交付物**：parrot-remote 内新模块（swim.rs / receptionist.rs / transport/quic.rs / tls.rs / **admin.rs**）+ `parrot-protocol-jvm/`（独立 Maven 项目）+ parrot-api 的 Receptionist context API + pb 栈（codec.rs 的 Pb 分支实现）+ 集成测试。

---

## 0. K0 · 远程 spawn 管理协议（admin.rs）——DEV_01 红线的承接落点

> 承接关系：DEV_01 §0 红线"远程 spawn → P2 管理协议"与 TECH_DESIGN_05 §7.2"P1 无远程 spawn，P2 经 SYSTEM_EVENT/管理协议提供"——**本节即该 P2 管理协议**（此前 DEV_02 红线误写"P4+"，已修正）。

### 0.1 语义模型

远程 spawn 的本质：**运维/编排动作**（谁在哪个节点放什么 actor），不是消息语义。因此不进 ASK/TELL 数据面帧，走 SYSTEM_EVENT 管理子通道（第三载荷形态）：

```rust
//! 职责：远程 spawn/stop 管理协议——SYSTEM_EVENT 管理载荷 + 目标节点 AdminService。
//! 权限域：运维面（已认证节点 admin_nodes 白名单校验），与 receptionist ACL（数据面）不同轨。

// SYSTEM_EVENT (0x20) payload 第三形态（前两形态：MembershipGossip / ReceptionistSync）
pub enum AdminCommand {
    /// 目标节点收到后在本节点执行 spawn（target_node=自己；非自己则拒绝）
    SpawnLocal { req_id: u64, props: PropsRef, path: String, reply_to: String },
    /// 管理性远程 stop（比数据面 STOP 帧多回执；日常停 actor 用 STOP 即可）
    AdminStop  { req_id: u64, target_path: String, reply_to: String },
}
pub enum AdminReply {
    Spawned { req_id: u64, path: String },
    Failed  { req_id: u64, code: ErrCode, detail: String },
    Stopped { req_id: u64 },
}
```

### 0.2 关键设计：PropsRef——"props 不跨线"

actor 本体（闭包/结构体）不可序列化，跨线传的是**构造器注册名**：

```rust
/// 节点启动时注册本地可远程 spawn 的工厂（inventory 自注册——与 RemoteMessage 宏同族机制）
pub struct PropsFactory {
    pub name: &'static str,   // 如 "crawler.v2"
    pub spawn: fn(&mut ContextSeed) -> BoxedFuture<'static, ActorResult<BoxedActorRef>>,
    pub engine: EngineKind,   // 工厂内部指定 thread/actix——发起方无权选引擎
}
inventory::collect!(PropsFactory);

// 发起方：remote.spawn_named(node: "edge-7", path: "/user/crawler-1", props: "crawler.v2").await
// 目标节点：SpawnLocal → inventory 查名 → 本地 spawn → AdminReply::Spawned(path) 回 reply_to
```

**理由**：与 04 §8.1 网关"协议不是指针"同族原理——跨线传"如何构造"的引用而非对象本体。JVM/Erlang 网关同理（props 名映射对端语言构造注册表）。未注册名 → `Failed(NotRemotable, "props '{name}' not registered")` 快速失败。

### 0.3 API（RemoteActorSystem 增量）

```rust
impl RemoteActorSystem {
    /// 按名在指定节点 spawn（集群内指定节点形态；P4 sharding 后自动选址只是路由层加哈希环，本 API 签名不变）
    pub async fn spawn_named(self: &Arc<Self>, node: &str, path: &str, props: &str) -> Result<RemoteActorRef, RemoteError>;
    /// 管理性 stop（带回执）
    pub async fn admin_stop(self: &Arc<Self>, node: &str, path: &str) -> Result<(), RemoteError>;
}
```

当前实现（2026-10-10）：v1/v2 管理请求分别使用受容量限制的 pending 表，选择最新存活直连后绑定实际 writer；网络回复同时校验物理连接与 envelope/payload 请求编号。v1 10秒、v2 30秒均包括出站排队；取消、超时、断连、shutdown 回收 pending，shutdown 在首次等待前封锁新登记。普通 ASK 与 admin 共用唯一 correlation ID 分配器。终态回复无法入队时关闭连接；此处没有隐含的业务回滚/重试。`admin_allowed` 现使用连接验证身份和 `admin_nodes` 精确白名单；原文证书 role 扩展未实现，不能与当前节点白名单混称。详见 REMOTE_SECURITY.md。四种 admin payload 统一经过有界 bincode 解码并拒绝尾随字节；不将这一局部预算当作全节点内存上限。API 兼容变化见 SEMANTIC_CHANGES。 执行器槽为共享槽：start 后安装/替换/移除对后续命令生效，在途命令保留开始执行时的快照，槽锁不跨 await。最后一个系统拥有者丢弃会同步取消受管工作；需要 socket/任务销毁完成保证时仍须 await shutdown()。

### 0.4 K0 测试义务

- `spawn_named_e2e`（目标节点注册工厂 → 发起方 spawn_named → 返回 RemoteActorRef → ask 即达）
- `spawn_named_unknown_props`（未注册名 → Failed(NotRemotable) 快速失败，零副作用）
- `admin_stop_with_receipt_closes_the_actual_actor_mailbox`（真实 Thread actor 在管理停止回执后不能再执行消息）
- `concurrent_spawn_path_conflict_preserves_one_live_actor`（并发同路径创建恰好一次成功，唯一 actor 仍响应）
- `control_authentication`（TCP/QUIC 真实 mTLS：普通证书不能管理，admin_nodes 中的证书身份可管理；自报节点名不授予权限）

---

## 1. 任务分解

```
K0 管理协议（远程 spawn）── 依赖 DEV_01（SYSTEM_EVENT 帧已定义）；最小实现可与 K1 并行
K1 SWIM ── 无依赖（SYSTEM_EVENT 帧已在 DEV_01 定义）
K2 Receptionist ── 依赖 K1（事件搭 gossip 车传播）
K3 QUIC ── 无依赖（Transport trait 已就位）
K4 mTLS ── 依赖 K3（quinn rustls 集成）+ DEV_01 TCP 路径
K5 akka 网关 + pb 栈 ── 依赖 K3/K4（网关用 QUIC/TCP + TLS 接入）——可与 K1/K2 并行
K6 集成复跑 ── 依赖全部
```

估算（06 P2.0 + K0 增补）：K0=2d K1=5d K2=3d K3=3d K4=2d K5=8d(JVM) K6=3d 缓冲 3d。

---

## 2. K1 · SWIM Membership（swim.rs）

以下包含目标设计。当前生产驱动已有具有关联 ID 的直接/间接探活，并将有效成员快照同步到 NodeTable；首次业务或管理调用可按需拨号。间接探活只使用已有获授权直连，成员发现本身不建立全网格，也不证明固定收敛 SLO。当前契约与验证入口见 [SWIM_RUNTIME](SWIM_RUNTIME.md)，不能把本节目标图当作全部已经完成的能力。

### 2.1 数据结构

```rust
//! 职责：集群成员表（成员表即路由表——06 §2.1.4 的同体设计）。

pub enum MemberStatus { Alive, Suspect, Dead }

pub struct Member {
    pub node_id: String,
    pub addr: NodeAddr,
    pub status: MemberStatus,
    pub incarnation: u64,      // refute 计数
    pub status_until_ms: u64,  // Suspect 截止 / Dead 清理时间
    pub metadata: Bytes,       // capabilities 位（握手 §2.4 tag4 同源）
}

pub struct SwimConfig {
    pub probe_interval: Duration,   // 500ms
    pub probe_timeout: Duration,    // 500ms
    pub indirect_probes: usize,     // 3
    pub suspect_timeout: Duration,  // 3s
    pub gossip_interval: Duration,  // 200ms
    pub gossip_fanout: usize,       // 3
    pub dead_retention: Duration,   // 24h
}
```

### 2.2 状态机（06 §2.1.2 原样）

```
Alive ──(直接+间接探活均失败×probe_multiplier)──▶ Suspect ──(suspect_timeout 未 refute)──▶ Dead
  ▲                                                │
  └──────(refute：本人收到 Suspect 自己 → incarnation+1 广播 Alive)──┘   Dead 保留 TTL 后移出
```

**SwimActor 不是 actor**——它是 parrot-remote 内的 tokio 任务集（probe 循环 + gossip 循环 + 合并器），原因：membership 是**基础设施**（早于任何 actor 系统可用），不能依赖引擎调度（自举悖论规避——07 §6.4 同理）。与 actor 系统的交互仅经 `NodeTable`（成员变更 → NodeTable 增删 → facade 路由自动生效）。

### 2.3 wire（SYSTEM_EVENT payload，bincode）

```rust
// SYSTEM_EVENT (0x20) payload = bincode(MembershipGossip)
pub struct MembershipGossip {
    pub events: Vec<MemberEvent>,
    pub seen_from: String,           // 发送者 node_id
    pub digest: u64,                 // 全表 xor 指纹（对账用）
    pub full_sync: Option<Vec<Member>>, // 指纹不匹配时对端回全量（定向，非广播）
}
pub enum MemberEvent { Upsert(Member), Remove(String) }
```

合并规则（偏序）：收到 Upsert 时 `(incarnation, status 优先级 Dead>Suspect>Alive)` 比较——新事件仅在偏序更大时覆盖并继续传播；否则丢弃（防旧事件回环）。

### 2.4 K1 测试义务

- `swim_state_machine`：Alive→Suspect→Dead→TTL 清理全路径 + refute 回 Alive（注入时钟）
- `swim_suspicion_deadline_state_machine`：注入逻辑时钟验证 Suspect→Dead 的期限，不代表真实 kill‑9 或 3.5s 收敛。`parrot-remote/tests/swim_network.rs` 另有实际SIGKILL子进程、观察Dead、换端口重启并手动重连后的双端收敛；该场景也不能外推成通用SLO。真实断连与内存三节点传播见 `swim_runtime.rs`。
- `swim_refute_merge_state_machine`：纯合并／自身反驳契约；真实跨进程分区及 30s 愈合预算尚未取得验收证据。
- `swim_gossip_merge`：乱序/重复/旧 incarnation 事件合并幂等
- `swim_refute_storm`：双向 Suspect 不产生无限 refute（incarnation 上限 + 退避）

---

## 3. K2 · Receptionist（receptionist.rs + parrot-api 增量）

当前实现范围（2026-11-06）：本地注册表、有界订阅流和独立快照合并已实现；
托管Thread/Actix动态、typed和非Send Local context的注册、注销和订阅均经网关注入转发；先注册引擎和
先注入网关两种顺序均支持。调用 future 构造时捕获网关；替换不迁移既有订阅。
系统拥有的网关已接通获授权直连的周期快照、物理身份校验与 membership Dead/移除
撤销；原生Actix地址通过独立能力位协商。内置网关按actor代际自动撤回，旧future
不能发布或删除替代者，Resume保留同代。Thread宿主with_remote已注入服务及消息
网关，最终部署配置可声明ACL；真实manifest/TCP业务有专项证据。bit19支持16MiB
以内快照按协商帧长分段和反压续发。网关订阅按接收端寿命限制数量与声明队列字节，
部署字段与宿主核对接通；关闭或排空不提前退额度。节点注册另有默认65536条/256MiB
声明预算，全部key及本地/远端条目共用，快照抵扣旧视图后原子准入，容量拒绝保留
旧视图与合法业务连接；代际/节点/系统清理精确归还。任意稀疏传播、guest接线、
更大快照和同车带宽目标仍开放；不能用本地双表合并核销网络验收要求。

### 3.1 API（parrot-api context 增量）

```rust
// ActorContext 当前方法签名；默认实现返回未启用错误。
fn receptionist_register(&mut self, key: ReceptionistKey)
    -> BoxedFuture<'static, ActorResult<()>>;
fn receptionist_deregister(&mut self, key: &ReceptionistKey)
    -> BoxedFuture<'static, ActorResult<()>>;
fn receptionist_subscribe<'a>(&'a mut self, key: ReceptionistKey)
    -> BoxedFuture<'a, ActorResult<ReceptionistStream>>;

pub struct ReceptionistKey(String);   // 命名空间规范 "{scope}/{name}"，scope∈{edge,cloud,jvm,ray,media}
pub enum ReceptionistEvent {
    Registered   { key: ReceptionistKey, remote_path: String },
    Unregistered { key: ReceptionistKey, remote_path: String },
}
```

### 3.2 实现要点

- 当前本地表与订阅者表由 facade 的 Mutex 串行化。底层 register/deregister 返回事件，由调用方广播；facade 已完成这一步。
- 订阅先完整回放快照再续流，容量为快照条数加实时事件预算，预算为零时按一处理。慢订阅队列满后关闭，已排队前缀仍可读；消费者须重新订阅并按新快照重建状态，路径去重由消费者负责。
- 新订阅前清理已关闭发送端及空 key 桶，保留所有活跃订阅；不创建后台回收任务。
- 全部系统网关/key共用默认1024保留接收端及256MiB声明预留，完整快照加64实时槽一起准入；每槽16KiB事件包络加256字节余量。零数量/字节禁用新订阅，拒绝不截断快照；保留的关闭/EOF流直到drop仍计费。发布和完整入站快照提交前检查包络，超大入站整体拒绝；低层subscribe仍是无总准入的旧接口，直接调用方可用try_subscribe。详见[寿命与计费边界](RECEPTIONIST_RUNTIME.md#订阅与生命周期)，不等同服务表或RSS上限。
- merge_sync 仅替换指定节点自己的完整快照，返回含精确撤销路径的差量；通过消费身份集合实现平均线性匹配，避免逐项扫描同 key 列表。混入其他节点的快照整体拒绝。归属校验不等于网络身份认证。
- 网络入口为 `RemoteActorSystem::receptionist_gateway()`，共享系统拥有的注册表；独立 `ReceptionistFacade::new` 仍仅本地。网络网关规范化本机路径，使用默认拒绝的 `RemoteConfig::receptionist_acl`。ThreadPropsSpawner::with_remote同时注入服务与远程消息网关；独立引擎仍可显式装配。部署配置remote.receptionist声明本地和对端授权，宿主核对最终ACL一致性。
- 已有获授权直连按 `swim.gossip_interval` 周期交换所属节点的完整快照（独立任务/帧，能力 bit17），校验物理身份、归属、key ACL、当前连接和 membership 后整体合并。bit18 另行协商原生 Actix 地址；只有 bit17 的旧节点继续收发规范路径快照及空撤销，不接收原生地址。Dead/移除节点自动产生准确撤销。满队列依靠后续全量重发恢复。
- 双方bit19对超出协商帧长的快照有界分段；单快照16MiB、双向各64MiB待处理预留和1024接收身份均有限额。有进展的发送游标保留；10秒无队列准入进展后下一同步周期回收并用新ID发送最新视图，失败重试不续期。完整接收才原子合并；关闭同步归还组装缓冲与身份，不等待后台期限。
- [RECEPTIONIST_RUNTIME](RECEPTIONIST_RUNTIME.md)记录准确的网络/代际/Thread宿主接线、注册及订阅预算和实际测试范围。任意稀疏传播、guest生命周期、超过16MiB快照继续开放；独立循环尚未兑现同车多事件及带宽预算目标，不从功能通过推导规模SLO。

现行入口见 [ActorContext](../crates/parrot-api/src/context.rs)、
[注册表与 facade](../crates/parrot-remote/src/receptionist.rs)。

### 3.3 K2 测试义务

- 已有 `receptionist_register_subscribe_flow` 验证本地完整事件；`receptionist_cross_node` 实际只在两个内存表之间合并快照，不启动网络，也不执行远端 ASK。
- 已有 `receptionist_dead_node_cleanup` 直接调用 remove_node，验证精确差量和其他节点保留；它不证明 membership 死亡回调已经接通。
- [receptionist_contract](../crates/parrot-remote/tests/receptionist_contract.rs) 的十二项契约覆盖完整快照、零容量及极端整数预算、精确撤销、幂等、节点归属、解码校验/兼容、慢订阅关闭与重新订阅、实际授权 facade，另以独立集合模型检查 4096 个三状态组合，以及大快照重复输入/撤销和耗时观察。两项库内回收测试还验证反复订阅/丢弃的资源上界与活跃流。
- [mpsc_deferred_contract](../crates/parrot-remote/tests/mpsc_deferred_contract.rs) 检查延后唤醒仍保留有界队列的 admission、原值恢复和 FIFO。库内补充契约检查自定义 Waker 重入、兄弟通知与 panic、服务表销毁/关闭订阅回收，以及网络快照和成员撤销的外层锁边界。网关在通知错误时返回 Panic，但表修改已提交；详见 [运行时说明](RECEPTIONIST_RUNTIME.md)。
- [receptionist_network](../crates/parrot-remote/tests/receptionist_network.rs) 的十一项契约覆盖实际 TCP 注册/订阅、codec/ASK/reply、协作节点关闭后的 Dead 撤销、身份/ACL/能力及生命周期，以及旧节点的规范快照/空撤销兼容和未协商原生地址拒绝；本地接收端为受控 ActorRef，不是引擎 actor，也不是进程强杀。
- [test_network_receptionist](../crates/parrot/tests/test_network_receptionist.rs) 的五项用例中，四项执行十六种真实 Thread 三调度器/Actix 有序两端组合，从 context 到 TCP 发现、facade 解析和双向消息处理闭环；第五项对四种真实引擎服务进程分别执行 ASK 后 SIGKILL，检查实际 Dead、精确撤销、本地服务保留及 signal9/wait。进程死亡不等于同节点 actor-death watch；重启/静默分区恢复与应用端云自动装配仍须独立完成。

当前契约命令：`cargo test --locked -p parrot-remote --features mem --test receptionist_contract`。

---

## 4. K3 · QuicTransport（transport/quic.rs）

```rust
pub struct QuicTransport { /* quinn::Endpoint, alpn=["parrot/1"], 0-RTT */ }
```

实现要点（06 §2.3）：
- connect：`Endpoint::connect(addr, "parrot/1")`；**每连接一个 bi 流作控制面（握手/心跳/SYSTEM_EVENT），每个 ask 一个 uni 流作数据面**（帧格式不变——流内仍是 Wire 1.0 字节序列）
- listen：accept bi 流 → 握手 → 控制面任务；accept uni 流 → 数据面分发
- 连接迁移验证：集成测试改 IP（容器网络）不断流
- 依赖增量：`quinn = "0.11"` + `rustls`（quinn 自带 feature）——已在决策档

### K3 测试义务

- `quic_connect_handshake`（与 TCP 同断言集——Transport 抽象的意义）
- `quic_uni_stream_per_ask`（并发 ask 各走独立流，无 HOL——对比 TCP 单流串行的吞吐差异断言）
- `quic_migration`（端点 IP 变更后连接存活）
- `quic_tcp_parity`（DEV_01 T2 的 parity 测试扩一列）

---

## 5. K4 · mTLS（tls.rs）

实现状态（2026-10-10，第五十批）：RemoteActorSystem 的 TCP/QUIC 已接入双向证书链验证、HELLO/ACK 与叶证书 Subject CN 绑定及预期目标身份核对；管理 v1/v2 与 STOP 使用已认证节点白名单。默认仅回环 TCP，禁止网络管理与集群控制；QUIC 需显式 mTLS 或开发模式。CA 信任域内成员仍共享拓扑参与权，逐角色拓扑权限、端到端转发身份、签发/撤销/自动轮换与跨语言网关认证未完成。当前配置、迁移和具体信任边界见 [REMOTE_SECURITY.md](REMOTE_SECURITY.md)。


- `RemoteConfig.tls: Option<TlsConfig { cert_path, key_path, ca_path }>`（06 §2.4）
- TCP：tokio-rustls 包 TcpStream（Framed 不变）；QUIC：quinn rustls 集成
- **node_id ↔ 证书 CN/SAN 强绑定**：握手完成后校验 TLV node_id == 证书 CN，不匹配断连（防身份伪造）
- 工具：`parrot-remote-cli cert gen`（自签 CA+节点证书，开发环境 10 分钟可用）

### K4 测试义务

- `tls_handshake_success` / `tls_reject_bad_ca` / `tls_node_id_cn_mismatch`（断连+错误码）
- `cert_gen_tool`（CLI 冒烟）

---

## 6. K5 · akka 网关 + pb 栈

### 6.1 pb 栈（parrot-remote codec.rs 的 Pb 分支实现）

- prost 依赖（决策档已裁定）；`.proto` 文件 P2 手维护（06 ⚠ 复核点：初期量少）
- TYPE_KEY `pb:{package}.{Message}`；`#[remote(key = "pb:...")]` 显式键（DEV_01 §3.4 已支持）
- CodecRegistry 不变——pb entry 与 bin entry 同表

### 6.2 JVM 网关（parrot-protocol-jvm/，Maven 项目）

```
parrot-protocol-jvm/
├── src/main/scala/parrot/protocol/jvm/
│   ├── ParrotTransportExtension.scala   # Netty TCP/QUIC(Netty-Quic) server，说 Wire 1.0（含 golden vectors 单测）
│   ├── BridgeActor.scala                # akka typed：ASK→AskPattern→REPLY/REPLY_ERR；TELL→ref !；STOP→UnsupportedOperation（I4 缺口保留）
│   ├── ReceptionistBridge.scala         # akka receptionist key ↔ parrot ReceptionistEvent 双向
│   └── Codec.scala                      # protobuf-java 对应；golden vectors 对齐
└── src/test/scala/...                   # vectors 逐字节断言 + 双向 ask 集成
```

路径映射：`parrot://{gw}/jvm/user/{akkaPath}` ↔ akka selection/receptionist（06 §2.5.2）。

### 6.3 K5 测试义务与门禁

- JVM 单测：golden vectors 逐字节（读 `protocol/vectors/wire1.json`——DEV_01 冻结的同一组）
- 集成（Rust 侧驱动）：`akka_interop_ask_echo/cpu`（RTT <300µs 同机回环，门禁）
- `akka_death_notification`（JVM actor 死 → parrot is_alive=false + Unregistered 事件）
- CI 矩阵：GitHub Actions 双语言一致性（06 §2.5.3）

---

## 7. K6 · 集成语义复跑

RC1-RC8 在三节点 mem 集群 + gossip 开启下复跑（断言不变，环境加噪：随机 kill 一节点后 N ask 仍达多数派成员）；QUIC+TLS 全链路冒烟（ask/echo 过 akka 网关）。

---

## 8. DoD

1. workspace 全绿（632+P1 增量+P2 增量）；JVM 侧 `sbt test`/`mvn test` 绿
2. 目标验收：真实进程 kill‑9 后故障收敛预算与 `akka_interop` RTT <300µs；手拨时钟测试不满足该项。当前实现与证据边界见 [SWIM_RUNTIME](SWIM_RUNTIME.md)。
3. golden vectors Rust/JVM 双语言矩阵绿（CI）
4. 集成锚点：`ActorContext` 增量落 parrot-api（receptionist 三方法）；Thread/Actix 均已转发。`crates/parrot/tests/test_actix_receptionist.rs` 以真实托管 actor 验证全部三个方法、路径可查找并处理消息、先后注入、替换、错误、并发和退出所有权；此为单进程接线验证，不核销跨节点验收。
5. 04 §13 P2 勾选 + ADR-18 状态更新

---

## 9. 实现注意事项

1. **SwimActor 不用引擎**：见 §2.2——自举顺序：Transport ready → SWIM 起来 → 成员进 NodeTable → 引擎系统才可注册。测试里用 `tokio::time::pause` 注入时钟（POC 已用此模式）。
2. **gossip 带宽目标**：原设计要求 MembershipGossip 与 ReceptionistSync 同车多事件、每节点≤50KB/s。当前实现以独立任务按相同配置周期发送独立完整快照，尚未满足该聚合/预算要求；应继续实现并以规模测试验收，不能从功能回归通过推导达标。
3. **quinn 0.11 API**：`Endpoint::client/server` + `Connection::open_uni/accept_uni`；uni 流数据面记得 `finish()` 半关闭。
4. **JVM 侧帧解码**：Netty ByteToMessageDecoder 复刻 `Frame::decode` 半包语义（不足一帧 return，不消费 readerIndex）——golden vectors 的 partial 用例必须移植。
5. **证书轮换**（P3 完整）：P2 只做双证书容忍（CA 链同时信任新旧）。
6. **Receptionist key 校验**：`ReceptionistKey::new` 与 ACL 共用严格分段语法；空值、空段、`.`/`..`、空白/控制字符、`%`、`?`、`#`、`*`、反斜杠均在构造和 wire 解码时拒绝——ACL 前置（P3.5 铺垫）。
7. **K5 并行策略**：JVM 网关与 K1-K4 完全并行（不同语言不同仓）——集成只需 vectors 文件与端口约定，这是 golden vectors 先行的回报。
