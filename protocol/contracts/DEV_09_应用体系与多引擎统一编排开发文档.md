> **实现状态补充（第192批，2026-10-15）**：Raft 教学内核的投票日志元数据与 AppendEntries 成功回执上界已加固并有独立契约；这不改变其固定成员、宿主驱动、无真实网络 quorum 的边界。文档中的“已接线”能力必须继续以实际宿主和测试证据为准。

# DEV_09 · 应用体系与多引擎统一编排开发文档（A-G 施工合同）

> 定位：**开发文档 = 实施合同**。本文是 [TECH_DESIGN_09](./TECH_DESIGN_09_应用体系与多引擎统一编排设计.md)（2026-10-06 定稿，决策 D1-D4 已冻结）的逐函数级施工图——开发者照此实现，评审者照此验收。
> 状态基准：2026-10-06 · commit `48b34e7`（TECH_DESIGN_08/09 编号重排后）· workspace 1740+ 测试全绿 · 配置切面已交付（[TECH_DESIGN_08](./TECH_DESIGN_08_配置切面设计.md)）
> 上位约束：[DEV_00 §1/§4](./DEV_00_总体测试与验收计划.md)（测试金字塔与验收流程）· [07 §14](./TECH_DESIGN_07_异构联邦协议设计.md)（工程验收基线）· 冲突时以 TECH_DESIGN 为准并先修文档再写代码。
> 本文规则：所有设计决策引 09 条款号（D1-D4/Y1-Y6/§n.n），DEV 不新造决策。

---

## 1. 范围与红线

**做**（09 §11.1 A-G 全量）：

| 阶段 | 交付 |
|---|---|
| A | crate `parrot-app`：AppManifest 数据模型 + Planner + AssemblingContext + `parrot app run` 本地宿主 |
| B | admin-v2 统一部署协议 + parrot Executor artifact 通道 + ray/erlang/akka 三网关方言 |
| C | crate `parrot-wasm`：wasmtime + WIT `parrot:actor@0.1.0` + 沙箱限额（D1） |
| D | crate `parrot-abi` + dylib 加载器 + 四步卸载协议 + 禁止清单 CI 扫描（D1） |
| E | Orchestrator：AppSupervisor/Planner/HealthWatch/RolloutTracker（D2 内嵌自举） |
| F | 调试五件套：app run 同构 / trace span 树 / 镜像 actor / record-replay / 孪生门禁（D4） |
| G | M1-M5 存量迁移（09 §11.3）+ 全量验收 |

**不做**（红线，引 09）：

1. 配置热重载 / SIGHUP 热更（08 §10.1——变更走组件升级通道）
2. WIT ctx 网络能力（09 §4.2——1.0 只给 log/config/clock，网络能力 P2 再议）
3. 外部编排服务依赖：etcd/k8s API/Redis（09 D2、X12——控制面 parrot 自举）
4. HOCON/include 多文件合并（08 §10.2）
5. JVM classloader 强卸载保证（09 §5.2 诚实声明表——软卸载+计划性重启）
6. WIT 接口破坏性变更（09 §8.2——semver 冻结管理）

---

## 2. 任务分解（T 任务表 + 依赖序）

### 2.1 依赖图

```mermaid
graph LR
    A1[A1 Manifest 模型] --> A2[A2 Planner]
    A2 --> A3[A3 AssemblingContext]
    A3 --> A4[A4 app run CLI]
    A4 --> B1[B1 admin-v2 协议]
    B1 --> B2[B2 parrot Executor]
    B1 --> B3[B3 ray 方言]
    B1 --> B4[B4 erlang 方言]
    B1 --> B5[B5 akka 方言]
    B2 --> E1[E1 AppSupervisor]
    B1 --> E1
    E1 --> E2[E2 RolloutTracker]
    E1 --> E3[E3 HealthWatch]
    B2 --> C1[C1 parrot-wasm 核心]
    C1 --> C2[C2 WIT 冻结+vectors]
    B2 --> D1[D1 parrot-abi]
    D1 --> D2[D2 卸载协议+扫描]
    E2 --> F1[F1 trace span 树]
    E3 --> F2[F2 镜像 actor]
    F1 --> F3[F3 record-replay]
    E2 --> F4[F4 孪生门禁]
    C2 --> G1[G1 crawler-lab 迁移]
    D2 --> G1
    E1 --> G1
    F4 --> G2[G2 M2-M5 迁移]
    G1 --> G3[G3 全量验收 DoD]
    G2 --> G3
```

### 2.2 T 任务表（估算为含测试的工程日）

| 任务 | 内容 | 依赖 | 估算 | 测试义务归属 |
|---|---|---|---|---|
| A1 | `parrot-app/src/manifest.rs` 全类型 + 校验器 + TOML 双形态 | — | 3d | §5.1 Manifest 25+ |
| A2 | `planner.rs` DAG 拓扑排序 + placement 过滤 | A1 | 2d | §5.1 Planner 15+ |
| A3 | `assemble.rs` 依赖序装配 + 失败回滚 + config_overlay（Y3） | A2 | 3d | §5.1 Assembling 20+ |
| A4 | `parrot app run`（本地四引擎 mem 组装，§3.4） | A3 | 3d | MG12 前置 |
| B1 | `AdminCommandV2` 四命令 + 码点 0x03/0x04（Y1）+ golden vectors | A1 | 2d | §5.1 admin-v2 20+ |
| B2 | parrot-node artifact 通道 + caps bit `1<<5`（ARTIFACTS）+ 就绪协议兼容 | B1 | 3d | §5.1 Executor 15+ |
| B3 | ray_gw.py admin handler → ray job API | B1 | 2d | MG11 ray 侧 |
| B4 | parrot_gw.erl admin → `code:load_abs` 热加载 | B1 | 2d | MG11 erl 侧 |
| B5 | JVM ParrotGatewayMain AdminPort + child-first loader | B1 | 3d | MG11 jvm 侧 |
| C1 | `parrot-wasm`：wasmtime 集成 + fuel/epoch + 句柄表 + panic 边界 | B2 | 4d | §5.1 wasm 30+ |
| C2 | WIT world 冻结 + 四语言编解码 vectors | C1 | 1d | Vectors 行 |
| D1 | `parrot-abi`（repr(C) 协议）+ 加载器 + digest 校验 | B2 | 3d | §5.1 dylib 35+ |
| D2 | 四步卸载协议 + 禁止清单扫描脚本（CI 挂接） | D1 | 3d | 同上 |
| E1 | AppSupervisor 调和循环 + desired 持久化（Raft 复用） | B1/B2 | 4d | §5.1 Orchestrator 40+ |
| E2 | RolloutTracker 状态机 + 回滚 | E1 | 3d | 状态机全弧 |
| E3 | HealthWatch（心跳半开/SWIM 事件接调和） | E1 | 2d | 失联/重启 diff |
| F1 | cid 贯穿 trace span 树 + `app trace` CLI | E1 | 3d | MG 观测断言 |
| F2 | 镜像 actor（路由层双写） | E3 | 2d | 零干扰断言 |
| F3 | record-replay（trace 落盘 + 回放器） | F1 | 3d | 确定性 hash |
| F4 | 孪生输入 Manifest 化 + CI 门禁 | E2 | 2d | §11.2.3 六场景 |
| G1 | M1：crawler-lab → `crawler.app.toml`（编排 ≤50 行） | B/C/D/E | 3d | 行为等价（cid 轨迹一致） |
| G2 | M2-M5：孪生输入 / parrot-node builtin.app.toml / 网关 fixture / 既有测试入口 | G1 | 4d | 各自断言（09 §11.3 表） |
| G3 | 全量验收：§5.6 命令表逐项 + 覆盖率报告 + 性能门禁 | 全部 | 2d | DoD 核销 |

关键路径：A1→A2→A3→A4→B1→B2→E1→E2→G1→G3（约 32 工程日）；B3/B4/B5、C、D 可并行分流。

---

## 3. 逐模块施工图（文件 → 签名 → 行为规约 → 测试义务）

### 3.1 A 阶段：`crates/parrot-app`（新 crate）

Cargo.toml 依赖：`parrot-api`（remote feature）、`parrot-config`、`parrot-remote`、`serde`、`toml`、`thiserror`、`tracing`。**不依赖 `parrot` 主 crate**（引擎访问经 parrot-remote 的 LocalLookup/facade 协议——09 §2.2 分层铁律；本地组装用 parrot-api 的 ActorSystem trait）。

```rust
// crates/parrot-app/src/manifest.rs —— A1
pub struct AppManifest {
    pub name: String,
    pub version: String,                       // semver 文法校验（不引 semver crate，手写校验省依赖）
    pub components: Vec<ComponentSpec>,
    pub wiring: Vec<WireSpec>,
    pub config_overlay: Option<toml::value::Table>,
}

pub struct ComponentSpec {
    pub name: String,
    pub engine: EngineKind,                    // enum { Parrot, Akka, Ray, Erlang, LiteTs, LiteCpp }
    pub artifact: ArtifactRef,
    pub instances: InstancePolicy,             // enum { Singleton, Sharded(usize), Pool(usize), Ephemeral }
    pub placement: PlacementConstraint,
    pub upgrade: UpgradePolicy,                // enum { HotSwap{drain_timeout_ms:u64}, Rolling{max_surge:u8}, Recreate{state_snapshots:u8} }
    pub deps: Vec<String>,
    pub config: Option<toml::value::Table>,
    pub hooks: ComponentHooks,                 // struct { on_start: Option<String>, on_stop: Option<String>, on_drain: Option<String> }（路径引用——宿主解析）
}

pub enum ArtifactRef {   // 09 §2.2 原样
    Props { factory: String },
    Wasm { digest: String, uri: String },
    Dylib { digest: String, uri: String, abi: u32 },
    Jvm { main_class: String, coords: Option<String> },
    PyModule { module: String, runtime_env: Option<toml::value::Value> },
    Beam { app: String },
}

/// 校验器：返回逐项错误（不 panic——错误驱动测试的全部分支源）。
pub fn validate(m: &AppManifest) -> Result<(), Vec<ManifestError>>;
pub enum ManifestError {
    DuplicateComponent(String), UnknownDependency{comp:String, dep:String},
    CycleDetected(Vec<String>),              // 环路径回放
    WiringUnreachable{from:String, to:String},
    BadSemver(String), EngineArtifactMismatch{comp:String, engine:EngineKind, artifact:String},
    EmptyComponents,
}

impl AppManifest {
    pub fn to_toml(&self) -> Result<String, toml::ser::Error>;
    pub fn to_toml_with_limits(&self, limits: &ApplicationLimits) -> Result<String, toml::ser::Error>;
    pub fn from_toml(s: &str) -> Result<Self, toml::de::Error>;
    pub fn from_file(path: &std::path::Path) -> Result<Self, AppLoadError>;
}
```

行为规约：① 校验全项通过才可进 Planner；② 在模型与规范输出均满足所用预算时，TOML roundtrip字节稳定；输出先做模型准入，再逐层检查源文本预算，简写输入不保证规范输出仍在同一字节上限内；③ `engine-artifact` 匹配表：Parrot→Props/Wasm/Dylib、Akka→Jvm、Ray→PyModule、Erlang→Beam、Lite*→无（网关进程自备）。普通DesiredStateRecord Serde使用默认清单策略，FileStateStore双向转换及Mirror身份计算使用各自宿主策略；保持旧规范TOML、四字段快照和SHA-256身份兼容。submit的清单/overlay/组件规范比较各自受宿主源预算限制，失败不改变revision或在途generation；Mirror投影的source/shadow路径展开使用同一宿主策略，详见[应用资源准入](APPLICATION_ADMISSION.md)。

本地装配的manifest/Plan组件规格比较也分别使用装配器源预算，拒绝先于宿主configure/start；
本地Mirror展开向两端传递同一策略。Dylib构造信封使用借用模型并逐次检查1 MiB后端输出上限，
保持旧规范字节；不承诺限制插件堆分配或进程RSS，见[SER03/MIR02/HOST03](review/independent-2026-10-08/assembly-output-20261113/README.md)。

```rust
// crates/parrot-app/src/planner.rs —— A2
pub struct Plan { pub order: Vec<PlannedComponent>, pub warnings: Vec<String> }
pub struct PlannedComponent { pub spec: ComponentSpec, pub shard_plan: Option<Vec<String>> /*路径分配*/ }

pub fn plan(m: &AppManifest, topology: &TopologyView) -> Result<Plan, PlanError>;
pub enum PlanError { Manifest(Vec<ManifestError>), Unplaceable{comp:String, reason:String} }

/// 拓扑视图（测试替身友好——真实实现查 SWIM/Directory）。
pub trait TopologyView: Send + Sync {
    fn candidates(&self, c: &PlacementConstraint) -> Vec<CandidateNode>;
    fn self_is(&self, role: Option<&str>) -> bool;
    fn self_matches(&self, c: &PlacementConstraint) -> bool {
        c.realm.is_none() && c.label.is_none() && self.self_is(c.role.as_deref())
    }
}
pub struct CandidateNode { pub node_id: String, pub role: String, pub labels: Vec<String>, pub load: f32 }
```

行为规约：① Kahn 算法确定性排序（同输入同序——稳定性测试锁）；② deps 缺失报 `UnknownDependency` 带组件名；③ placement 无候选 → `Unplaceable` 带原因串；④ Sharded(n) 生成 n 个路径（`/user/{name}-{i}`）。

补充当前合同：候选身份须非空、无控制字符且每次查询唯一；同负载按身份排序，
包括正负零。反亲和要求候选数不少于实例数，候选不足返回Unplaceable，不再按轮转
重用节点或以告警表示成功。`LocalDeployer`不执行逐实例跨节点分配，本地装配在全部
宿主配置之前拒绝多实例反亲和，公开Plan的节点列表不能绕过该检查。
候选全部准入后，Planner按role精确相等及label完整成员匹配过滤，再排序和计算容量；
realm由提供方过滤。装配使用本机`self_matches`检查全部声明维度，旧实现的默认方法
保守拒绝未知realm/label。`LocalTopology`是normal且无realm/label的明确本机视图；
`LocalNodeTopology`可显式携带本机元数据，CLI/crawler使用最终配置的身份及角色。
可信集群元数据接线与跨节点部署仍归K17/K13，见[应用资源准入](APPLICATION_ADMISSION.md)。

```rust
// crates/parrot-app/src/assemble.rs —— A3
pub struct AssemblingContext { /* registry: 组件名→BoxedActorRef 集合; started: Vec<String>（逆序停用栈）*/ }

pub struct LocalDeployer<'a> {
    pub topology: &'a dyn TopologyView,
    pub gateway_factory: &'a dyn GatewayFactory,
    pub parrot_spawner: &'a dyn ParrotSpawner,
}

/// 本地网关工厂（A4 的四引擎内嵌实现点；测试替身=memory transport 对）。
#[async_trait::async_trait]
pub trait GatewayFactory: Send + Sync {
    async fn configure(&self, cfg: &parrot_config::Resolved) -> Result<(), DeployError>;
    /// 为非 parrot 组件建本地执行面：返回该组件的入口 ActorRef（经 Wire 编解码——与生产同路径）。
    async fn start_gateway(&self, comp: &ComponentSpec, paths: &[String], version: &str) -> Result<Vec<BoxedActorRef>, DeployError>;
    async fn hook_target(&self, comp: &ComponentSpec, path: &str) -> Result<BoxedActorRef, DeployError>;
    async fn stop_gateway(&self, comp: &ComponentSpec) -> Result<(), DeployError>;
}

pub enum DeployError { Artifact(String), Engine(String), Config(String), HookPanic{comp:String, hook:String} }

impl AssemblingContext {
    pub fn new() -> Self;
    /// 按依赖序装配；失败执行逆序清理，终止失败的资源保留以供重试。
    pub async fn assemble(&mut self, plan: &Plan, deployer: &LocalDeployer<'_>, manifest: &AppManifest, cfg: &parrot_config::ParrotConfig) -> Result<(), DeployError>;
    pub async fn drain(&mut self, deployer: &LocalDeployer<'_>) -> Result<(), DeployError>;
    pub async fn teardown(&mut self, deployer: &LocalDeployer<'_>) -> Result<(), DeployError>;
    pub fn component_ref(&self, name: &str) -> Option<&BoxedActorRef>;
}
```

行为规约：① config_overlay 并入 parrot-config（Y3：overlay > 代码 > parrot.toml > 默认）；② `on_start` 在每个实例的指定 hook actor 上发送 `ParrotAppHook(START)`，必须收到同阶段回执；③ 失败按逆依赖序清理。hook 路径可为 `.`（实例根）、`lifecycle` 等相对路径，或 `/user/<组件名>/lifecycle` 等逻辑绝对路径；Pool/Sharded 的逻辑根会逐实例展开为 `/user/<组件名>-<i>`，禁止跨组件、父目录、空段及带节点 URI 的路径。组件名称也必须是有效单路径段，实例数必须非零。

宿主在 spawn 成功后解析并保留声明的 hook 引用，子 actor 应在此时可被解析；本地清理使用原始引用，不重新按路径停止后来替换的实例。线协议 codec `bin:app.hook#v1` 只接受一个字节：0=Start、1=Stop、2=Drain。错误类型、错误阶段、额外字节、错误返回、panic 或超时均不能算成功。

正常停用对每个组件按逆依赖序执行：`on_drain` → `on_stop` → owned actor/网关终止。start 未成功的组件跳过 drain，但仍尝试 stop hook 与资源终止。显式 `drain` 和 teardown 共用每实例的成功回执记录，不重复执行已成功的 hook；失败/超时的操作可能重试，因此业务 hook 必须幂等。hook 错误不跳过其他实例与资源回收；真正终止失败的组件仍保留在 context，供下一次 teardown 重试。每个 hook 使用 hooks_timeout，终止等待使用有效配置的 thread.shutdown_timeout_ms；超时表示等待结束，不能推断业务副作用回滚或底层资源已释放。

本地原实例已关闭时，后置 hook 等待 `stop_for_owned_cleanup` 的原身份实际退休结果，
可在公开 stop 历史超时后确认晚到成功，并报告晚到析构失败；不重新查找同路径实例。
不支持回执的第三方引用仍须 stop 成功，仅 ActorNotFound 不能证明退休。退休进度与
hook ACK 分开，START 必须真正完成初始化。返回错误的格式化和析构分别受保护，
失败成员保留重试责任，健康成员继续清理；格式化无法完成时返回明确诊断，不伪报
成功或丢弃整个回滚 owner。具体失败边界见 [应用清理所有权](APPLICATION_CLEANUP.md)。

组件创建／终止、hook 解析／执行及接线解析捕获的 panic 载荷采用独立析构边界。
载荷 Drop 再次 panic 仍保留原阶段失败，继续回滚或健康成员清理；失败网关保留
重试责任。该保护不等于完整第三方 future 清理认证，也不恢复单值内部 double
panic、panic=abort 或永久同步阻塞。

这里的 drain 是合作式业务钩子：组件负责拒绝新业务并完成自己的在途工作。宿主尚未统一封锁任意直持 ActorRef、全部网络入口或维护跨引擎在途账本，不能把 hook ACK 当作运行时已证明零在途。完整滚动升级/网络 drain 仍在后续验收范围。测试辅助 `Assembled::drain`、`teardown` 均借用 `&mut self`，失败后不丢失重试所需所有权。

```rust
// crates/parrot-app/src/cli.rs —— A4（bin 名 parrot-app；后续阶段并入统一 CLI）
// Usage: parrot-app run --manifest crawler.app.toml [--bind 127.0.0.1:19880]
pub async fn cmd_run(manifest_path: &std::path::Path) -> Result<(), Box<dyn std::error::Error>>;
```

当前本地宿主实现（2026-10-09）：先 `effective_config(manifest, base)` 校验合并配置，再由同一个 `Resolved` 构建 thread/remote。现有宿主传入装配器时会检查配置一致性。`ParrotSpawner`/`GatewayFactory` 的启动停止操作为异步；组件配置与 manifest 版本传入执行器。parrot 组件使用 `host::ThreadPropsFactory { name, spawn }` 注册，回调收到 `Arc<ThreadActorSystem>`、实例路径及 `Option<toml::Table>`，不能用全局引擎代替传入实例。原 admin `PropsFactory` 仍是不同接口，不自动作为应用工厂使用。

标准 CLI 没有编译任何用户 Props 工厂。运行本地 Rust 业务组件需在自定义宿主二进制中链接并注册 `ThreadPropsFactory`；不能仅在 TOML 写工厂名称就动态加载代码。JVM/Ray/Erlang 组件由 `ProcessGatewayFactory` 启动独立本机进程，分别执行 java、python3 与 erl（先检查 erlc 编译结果），经真实 TCP 注册。JVM 默认 classpath 由构建的 JAR 与 `target/cp.txt` 组成，也可显式提供 `PARROT_JVM_CLASSPATH`；其他组件制品按 manifest 提供。

CLI 使用 `ApplicationLookup` 与网关工厂共用的 `GatewayRoutes`，成功部署后发布精确实例路径（Pool(1) 仍为 `/user/name-0`）。外部客户端可调用 `parrot://app-host/user/name-0`；宿主转发原始线协议载荷并关联回执，无需链接网关业务 codec。停止组件/全体清理时撤销对应路径；这不是负载均衡别名、服务发现或鉴权机制。`PARROT_APP_READY_FILE` 原子发布实际端点；SIGTERM/中断执行应用、网关子进程、远程与 thread 的清理。网关当前要求 TCP，组件子进程回收不代表 Ray 的所有后代进程生命周期已验收。

标准装配器现解析 wiring 并通过 wired_ref 暴露实际目标连接，支持独立代次及关闭后的消息准入拒绝；详见 [实际连接契约](APPLICATION_WIRING.md)。组件上下文自动注入、WAN逐连接策略、crawler实际manifest迁移、完整运行时 drain/HealthPing 规约仍须继续实现和逐项验收，不由成功部署或 CLI 就绪推断。可复现宿主契约入口：`make test-app-host`（构建 JVM 并显式执行真实网关、子 actor 生命周期与 CLI 业务测试，依赖缺失即失败）。

### 3.2 B 阶段：admin-v2 协议 + 四方言

```rust
// crates/parrot-remote/src/admin.rs 扩展 —— B1（锚点：sys_event_tag mod @ admin.rs:22）
pub mod sys_event_tag {
    pub const ADMIN_CMD: u8 = 0x01;      // v1（不变——Y1）
    pub const ADMIN_REPLY: u8 = 0x02;    // v1
    pub const ADMIN_CMD_V2: u8 = 0x03;   // 新增
    pub const ADMIN_REPLY_V2: u8 = 0x04; // 新增
    // 0x10/0x20 不变
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum AdminCommandV2 {
    DeployComponent { req_id: u64, component: ComponentDeploy },
    DrainComponent  { req_id: u64, path_prefix: String, timeout_ms: u64 },
    StopComponent   { req_id: u64, path_prefix: String },
    ComponentStatus { req_id: u64, path_prefix: String },
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ComponentDeploy {
    pub name: String, pub version: String,
    pub artifact: parrot_app::ArtifactRef,   // serde 透传——各引擎方言各自解释
    pub instances: parrot_app::InstancePolicy,
    pub config: Option<bytes::Bytes>,        // toml 片段
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum AdminReplyV2 {
    Deployed { req_id: u64, instances: Vec<String> },
    Drained  { req_id: u64, drained: usize, aborted: usize },
    Stopped  { req_id: u64 },
    Status   { req_id: u64, states: Vec<ComponentStateReport> },
    Failed   { req_id: u64, code: u16, detail: String },   // code=ErrCode 扩展段 0x0A00+
}
pub struct ComponentStateReport { pub path: String, pub state: String, pub version: String }
```

依赖方向：`parrot-app`依赖parrot-api/config/remote，`parrot-remote`不反向依赖parrot-app。
ComponentDeploy使用remote内的`AdminArtifactRef`镜像，按同名变体和字段映射；Python
runtime_env在TOML值与TOML文本之间转换，并非两侧Rust类型完全相同。parrot-app侧
双向转换现为`TryFrom`，`into_admin()`也返回Result，编码/解析失败不能丢弃成None。
默认及显式宿主预算、调用迁移和边界见[应用资源准入](APPLICATION_ADMISSION.md)。
此为BD-1的现行错误合同；admin-v2字段和线上编码格式未因这次修复改变。

v1 兼容（Y1）：老节点收到 0x03/0x04 tag → `SysEvent` 解码失败按现有防御路径回 `Unsupported` ERROR 帧；发起侧能力位预判（见 B2）不发即不问。`system.rs` 新增：

```rust
// crates/parrot-remote/src/system.rs —— B1（锚点：admin_roundtrip @ system.rs:544 同族）
impl RemoteActorSystem {
    pub async fn deploy_component(self: &Arc<Self>, node: &str, c: ComponentDeploy) -> Result<Vec<String>, RemoteError>;
    pub async fn drain_component(self: &Arc<Self>, node: &str, prefix: &str, timeout: Duration) -> Result<(usize, usize), RemoteError>;
    pub async fn component_status(self: &Arc<Self>, node: &str, prefix: &str) -> Result<Vec<ComponentStateReport>, RemoteError>;
}
```

```rust
// crates/parrot-node/src/lib.rs 扩展 —— B2（锚点：spawn_builtin @ lib.rs:316）
pub struct ArtifactChannel { /* digest 校验 + 本地缓存目录 + 三形态分发 */ }
impl ArtifactChannel {
    pub fn cache_dir() -> std::path::PathBuf;                       // $PARROT_ARTIFACT_DIR 或 /tmp/parrot-artifacts
    pub fn fetch(&self, artifact: &AdminArtifactRef) -> Result<std::path::PathBuf, String>;  // uri→本地（file/http 首期 file）
    pub fn verify(&self, path: &std::path::Path, digest: &str) -> Result<(), String>;        // sha256
}
/// Props 方言执行器：AdminCommandV2 → find_factory spawn（复用 K0 机制）
pub async fn exec_deploy_v2(ts: &Arc<ThreadActorSystem>, cmd: ComponentDeploy) -> Result<Vec<String>, String>;
```

握手能力位（锚点 `handshake.rs:28` caps mod）：`pub const ARTIFACTS: u32 = 1 << 5;`——parrot-node 启动默认置位；Wasm按 feature gate 追加 `WASM=1<<6`；Dylib须同时开启feature并有非空操作者信任策略才追加 `DYLIB=1<<7`（第182批接通）。

```text
B3 ray 方言（锚点 ray_gw.py:72 serve）：
  interop/python/parrot_protocol/ray_gw.py 增 admin 分支：
  - DeployComponent{PyModule} → ray.job_submission submit(working_dir=module 目录, runtime_env)
    → 命名 actor 起 ParrotDispatcher（module 内 def parrot_entry(dispatcher_ctx)）
  - Drain/Stop → ray kill named actors；Status → ray state 查询
  - 测试：interop/python/tests/test_admin_v2.py（无 ray 集群时 mock ray API——契约与真 ray 双跑）

B4 erlang 方言（锚点 parrot_gw.erl:139 service/1）：
  interop/erlang/parrot_gw.erl 增 admin 帧分支（cid 通道复用 ASK/REPLY）：
  - DeployComponent{Beam} → code:add_patha(ArtifactDir) + code:load_abs(Module)
    + supervisor:restart_child（OTP 热替换语义）
  - 测试：interop/erlang/test_admin_v2.erl（热加载新旧模块消息行为切换断言）

B5 akka 方言（锚点 ParrotGatewayMain.scala:61-63 bridge+Netty）：
  interop/jvm .../ParrotGatewayMain.scala：
  - AdminPort handler：DeployComponent{Jvm} → child-first URLClassLoader(jar)
    → loader.loadClass(main_class) 反射构造 Behavior → 网关 system.spawn
  - Drain → graceful stop（PoisonPill 等价）；Status → ActorSelection identify
  - 测试：BridgeAdminV2Spec.scala（child loader 隔离断言：两版本同名类并存）
```

### 3.3 C 阶段：`crates/parrot-wasm`（新 crate，feature gate）

Cargo：`parrot-wasm/runtime` 启用 Wasmtime component model；`parrot-app/wasm` 启用 manifest 宿主，`parrot-node/wasm` 复用共享适配器；这些 feature 默认关闭（09 风险 R1）。WIT 文本与生成绑定随 C2 冻结入库 `crates/parrot-wasm/wit/parrot-actor.wit`（09 §4.2 原文）。

```rust
// crates/parrot-wasm/src/lib.rs —— C1
pub struct WasmRuntime { /* wasmtime::Engine + 编译缓存；当前非pooling allocator配置 */ }
pub struct WasmComponent { /* StoreState + typed handler bindings + 恢复状态 */ }

impl WasmRuntime {
    pub fn new(cfg: WasmConfig) -> Result<Self, ComponentError>;
    pub fn instantiate(&self, wasm_path: &std::path::Path, ctx: HostCtx) -> Result<WasmComponent, ComponentError>;
    pub fn instantiate_bytes(&self, bytes: &[u8], ctx: HostCtx) -> Result<WasmComponent, ComponentError>;
}
pub struct WasmConfig { pub fuel_per_message: u64 /*默认 100_000*/, pub epoch_deadline: u64, pub memory_limit_mb: usize }
pub struct HostCtx { pub self_path: String, pub config_overlay: parrot_wasm::toml_table::Table, pub log_level: u8 }

impl WasmComponent {
    /// actor 消息入口：bytes→wit→handle→bytes（与 codec_registry 同构）
    pub fn handle(&mut self, type_key: &str, payload: &[u8]) -> Result<Vec<u8>, ComponentError>;
    pub fn tell(&mut self, type_key: &str, payload: &[u8]) -> Result<(), ComponentError>;
    pub fn on_drain(&mut self) -> Result<(), ComponentError>;
    pub fn take_metrics(&mut self) -> WasmMetrics;   // fuel 用量/实例化耗时——基准门禁数据源
}
pub enum ComponentError { InvalidConfig(String), ResourceLimit(String), Trap(String), OutOfFuel, EpochDeadline, AbiVersion(String), Panic(String) }
```

当前行为：handle/tell/on_start/on_drain各自设置fuel与epoch预算。memory_limit_mb按MiB限制同一Store的全部线性内存，覆盖首次初始化及trap重建；初始/grow分配共用额度，失败回收预留；每Store另限制64个core实例、64块memory、64个table和合计65,536个table元素。拒绝shared memory以免绕过Wasmtime limiter。0/换算溢出/超过宿主可分配范围的内存配置报InvalidConfig。这里不是全进程RSS或编译缓存/宿主/GC堆总内存保证。

trap后先释放旧guest资源，再建受相同限额约束的新Store，保留宿主Context；失败返回Result且可重试，不再expect panic。曾成功执行on_start的实例在恢复业务调用前重跑on_start；显式on_start恢复时只执行一次。组件内部业务状态没有持久恢复，重放启动钩子要求组件正确处理重复初始化。fuel累计包含生命周期钩子，初始化预算使用饱和乘法，计数器饱和不回绕。

当前new运行时拥有10ms epoch线程，组件保留线程所有权至最后释放；new_with_manual_epoch供外部调度/确定性测试。epoch覆盖消息、钩子及初始化guest执行，但不等于Tokio调度片或硬实时抢占。可选版本化WIT已接通显式授权的异步ask/tell，含CLI/Node操作者策略入口，见[Wasm消息](WASM_MESSAGING.md)；manifest/Node宿主在真实actor身份接纳后才执行guest初始化，并等待实际启动回执。独立的[Wasm服务发现](WASM_SERVICES.md)已接通精确授权的实际路径注册、撤销和有界订阅，包含CLI/replay/Node入口；注册使用actor代次围栏，订阅随Store退休，发现路径不自动授予消息权限。仍未实现的原目标包括编译器峰值/GC/宿主内存预算及完整监督策略。WasmActor把OutOfFuel包装为带OverQuota文字的MessageHandlingError，尚无独立ActorError::OverQuota变体或自动限额监督接管。

**当前宿主接线（第179批）**：`parrot-app/wasm` 已接通本地 manifest／CLI 的 Wasm pool、强制摘要、有界读取和同字节编译、完整配置值投影、真实 Thread actor、WIT handle/tell、TCP codec、应用钩子及取消／失败回滚。`parrot-node/wasm` 复用共享适配器，已接通 Admin V2 的部署／调用／状态／停止，经实际 Node 进程的 mTLS TCP 与 QUIC 测试验证。Node 管理操作取消后继续执行、精确选择器与版本归属等契约见 [Node 组件管理](NODE_COMPONENTS.md)；可执行示例、预算与 drain 的有限语义见 [Wasm 应用宿主](WASM_APPLICATIONS.md)。第181批的 [Dylib 本地 manifest／CLI](DYLIB_APPLICATIONS.md)已在显式 unsafe／操作者摘要信任授权后接通，并用真实原生库验证配置、消息、生命周期及取消清理。第182批进一步接通显式 NativeTrust／操作者摘要授权的 Node Admin Dylib；默认拒绝，非空授权才宣告能力。热更新与完整 runtime drain 仍未完成。

### 3.4 D 阶段：`crates/parrot-abi` + dylib 加载器

可选 `PARROT_ABI_MESSAGING_V1` 已为 Rust 嵌入宿主接通同步 native guest ASK/TELL，
与追踪／录制组合并保持 ABI v1；不可变权限精确绑定来源路径、实际制品 SHA、
目标、请求／回复 codec 和操作，默认拒绝，执行信任另行授予。包含真实本地／TCP
路由、每次调用次数／字节预算和取消后实际退休所有权，见 [Native 消息契约](NATIVE_MESSAGING.md)。
标准 App run/replay 使用 `--native-messaging-policy`，Node 使用
`PARROT_NATIVE_MESSAGING_POLICY`／`HostOptions::native_messaging` 选择独立严格
操作者策略，启动后不可扩权，native 执行信任仍单独授予。
独立 `PARROT_ABI_SERVICES_V1` 已接通 [Native 服务发现](NATIVE_SERVICES.md)，
通过嵌入 API／App `--native-service-policy`／Node `PARROT_NATIVE_SERVICE_POLICY`
及 `HostOptions::native_services` 单独授权。注册绑定真实 actor 代次，订阅归
native 实例，消息／服务共享调用预算；发现不自动获得消息权限。
异步 FFI、完整生命周期追踪及跨进程隔离尚未实现。

当前 manifest／Node Dylib 宿主先由引擎接纳真实 actor 身份，再在初始化内执行
native load／construct，并等待独立启动回执；路径冲突或关闭引擎不会执行被拒绝
实例的原生代码。worker 在构造等待前归 actor 所有，取消初始化也保留实际卸载与
线程 join 的责任。ABI v1 与显式信任边界不变。历史 stop 超时后的 App／Node 清理
重试通过原逻辑身份的独立实际退休回执确认，晚到成功归还记录及整批预留，晚到
失败继续报告；公开 stop 历史结果不变，不按路径或 liveness 推断成功。详见
[Dylib 宿主](DYLIB_APPLICATIONS.md) 和 [应用清理所有权](APPLICATION_CLEANUP.md)。

```rust
// crates/parrot-abi/src/lib.rs —— D1（09 §4.3 原样 repr(C)；双端共同依赖，零 std 之外依赖）
pub const PARROT_ABI_VERSION: u32 = 1;
#[repr(C)] pub struct AbiMeta { pub abi_version: u32, pub parrot_min: u32, pub name: *const u8, pub name_len: u32, pub hooks: AbiHooks }
#[repr(C)] pub struct AbiHooks { pub construct: extern "C" fn(AbiStr, *mut *mut AbiComponent) -> AbiResult, pub destroy: extern "C" fn(*mut AbiComponent) }
#[repr(C)] pub struct AbiComponent { pub vt: *const AbiVt, pub self_: *mut () }
#[repr(C)] pub struct AbiVt { pub handle_msg: extern "C" fn(*mut (), AbiMsg, *mut AbiReplyBuf) -> AbiResult, pub on_drain: extern "C" fn(*mut ()) -> AbiResult }
#[repr(C)] pub struct AbiMsg { pub type_key: *const u8, pub key_len: u32, pub payload: *const u8, pub payload_len: u32 }
pub const ABI_OK: u32 = 0; pub const ABI_ERR_PANIC: u32 = 1; pub const ABI_ERR_STATE: u32 = 2;
```

```rust
// crates/parrot-abi/src/loader.rs —— D2（宿主侧，libloading）
pub struct DylibHandle { /* libloading::Library + 活跃实例计数 + drain 栅栏 */ }
pub struct DylibLoader;
impl DylibLoader {
    pub unsafe fn load(path: &std::path::Path, digest: &str) -> Result<DylibHandle, LoadError>; // 调用方保证原生库/依赖可信、ABI有效及加载期间路径稳定
    pub fn construct(&self, h: &DylibHandle, cfg: &str) -> Result<*mut AbiComponent, LoadError>; // 配置借用在同步钩子返回前有效；quarantine后拒绝构造
    /// 调用即启动owned清理线程：Quarantine→全部on_drain→全部destroy→Dlclose
    pub fn unload(&self, h: DylibHandle, drain_timeout: Duration) -> impl Future<Output = Result<UnloadReport, UnloadError>> + Send + 'static;
    pub fn scan_violations(path: &std::path::Path) -> Result<Vec<Violation>, LoadError>; // ELF/Mach-O直接解析；失败返回Scan，不能视为无违例
}
pub struct UnloadReport { pub drained: usize, pub aborted: usize, pub force_closed: bool }
```

测试载体：`crates/parrot-abi/tests/fixtures/` 下用 `crate-type=["cdylib"]` 的示例组件（`testcomp/`，violating/ 规范双份）——CI 同一 workspace 构建，跨平台（macOS `.dylib`/Linux `.so`）。**施工裁定 BD-2**：violating fixture 用 `#[used]` static 模拟 TLS 注册扫描目标，不真制造 UB。

2026-10-10复核：扫描器已消除nm工具失败/缺失的放行和Linux符号误解析；组件TLS存储保守拒绝，按解码符号识别的Rust std TLS豁免。它不能证明没有动态符号调用或实际TLS析构，不是原生沙箱。fixture独立workspace现有版本化锁文件，每次通过Cargo增量核验源码；`PARROT_ABI_FIXTURE_DIR`明确指向预构建库所在目录。生命周期现在由句柄拥有：普通Drop同步执行全部on_drain、全部destroy，最后关闭库；unload在调用时启动独立OS清理线程，即使返回future未poll或被丢弃也继续回收。等待需启用time的Tokio runtime，期限从调用时计算且覆盖全部清理；TimedOut仅表示停止等待，不能强行中断原生代码。drain错误收集为DrainFailed并继续销毁全部实例；drained只计返回ABI_OK的钩子，aborted=0/force_closed=false。异常非零in-flight选择保留实例/库并返回InstancesAlive，不卸载活跃代码。插件仍必须遵守unsafe加载约定：钩子可迁移线程、不跨extern C unwind、destroy在drain报错后仍有效、无逃逸回调。完整FFI缓冲/资源预算、管理部署及任意插件的隔离仍待完成。

原生制品默认输入预算64MiB；通过NativeArtifactLimits的max_file_bytes以及load_with_limits/scan_violations_with_limits可显式调整。先非阻塞打开并检查描述符为regular file，拒绝FIFO（含符号链接）/目录，再校验文件大小；读取也限制为额度加一个检测字节，防止stat后增长绕过。非法额度返回InvalidConfig、超限返回ResourceLimit，不代表限制库映射、依赖或原生堆。静态分析另有默认262,144个符号条目、32MiB累计符号名（含重复引用）、16,384个节的预算，可通过NativeArtifactLimits对应字段显式调整；额度耗尽不允许继续load。扫描过程中借用名字去重，成功后只复制唯一诊断；std TLS识别只输出5字节前缀，保留Rust合法$转义，仅剥离确切$tlv$init后缀。

### 3.5 E 阶段：Orchestrator（`crates/parrot-app/src/orchestrator/`）

当前公共签名摘录（省略字段和实现；网络I/O与动作执行由宿主驱动）：

```rust
// orchestrator/supervisor.rs —— E1
pub struct AppSupervisor { /* DesiredStateRecord、store、宿主limits及注入clock */ }
impl AppSupervisor {
    pub fn new(manifest: AppManifest, store: Arc<dyn DesiredStateStore>, clock: Arc<dyn Clock>) -> Result<Self, String>;
    pub fn new_with_limits(manifest: AppManifest, store: Arc<dyn DesiredStateStore>, clock: Arc<dyn Clock>, limits: ApplicationLimits) -> Result<Self, String>;
    /// 调和循环一步（测试逐 diff 形态驱动——不依赖定时器）。
    pub fn reconcile_once(&self, observed: &ObservedState) -> ReconcileReport;
    pub fn submit(&mut self, m: AppManifest) -> Result<(), String>; // 原子提交新desired
}
pub struct ReconcileReport { pub actions: Vec<ReconcileAction>, pub converged: bool }
pub enum ReconcileAction { Deploy{comp:String,node:String}, Drain{comp:String}, Stop{comp:String}, Wait{comp:String,reason:String} }

// orchestrator/rollout.rs —— E2（状态机：显式 enum + 转移表——测试穷举源）
pub enum RolloutPhase { Pending, Planning, Draining, Deploying, Verifying, Switching, Running, RollingBack, Done }
pub struct RolloutTracker { pub phase: RolloutPhase, pub steps_done: Vec<RolloutPhase> }
impl RolloutTracker {
    pub fn advance(&mut self, event: RolloutEvent) -> Result<RolloutAction, RolloutError>;   // 事件驱动——每条转移弧一个用例
}
pub enum RolloutEvent { PlanReady, Drained{aborted:usize}, DeployOk, VerifyOk, VerifyFail(String), NodeLost(String), SwitchDone, ObservationComplete, RollbackComplete{aborted:usize} }

// orchestrator/health.rs —— E3：订阅链接状态（links_snapshot 差分）+ admin ComponentStatus 轮询 → observed 更新
```

`SwitchDone`只将Switching推进到Running；Running中的重复切换回执无动作，
观察窗结束必须由宿主发`ObservationComplete`。回滚后仅接受
`RollbackComplete { aborted }`作为恢复完成回执；迟到的正向`Drained`报错且保留状态。
回滚中的重复`NodeLost`无动作，保留最初原因与历史；中止数累加溢出返回
`AbortedCountOverflow`，不会部分推进。旧调用方须迁移复用SwitchDone/Drained的完成逻辑，
并适配新增enum分支。宿主负责观察、恢复、回执来源及升级代次的核对，状态机本身不执行I/O。
`MultiRollout::broadcast`按组件名依次收集每项结果，错误不回滚其他组件的合法转移；
它不提供依赖调度、跨组件事务或HotSwap/Rolling/Recreate执行器。

HealthWatch的`begin_poll`在I/O前发出票据，`StatusPoll::fetch`执行目标节点查询，
宿主将结果交回`apply_poll`；旧票据不能覆盖失联、迁移或更新后的观察。
`register_node_components`先以借用的最终map检查数量与JSON元数据预算，通过后才
复制并发布；不在拒绝前为每个组件复制长节点名。拒绝保留状态与票据，成功只失效
被移除/换节点的组件；同节点重新部署仍须宿主调用`invalidate_component`。
本批[HLT01记录](review/independent-2026-10-08/health-assignment-20261113/README.md)
给出精确边界、分配观测及版本范围，不代表自动网络循环或内嵌集群选主已完成。

Raft 持久化目标：`desired` 序列化为 Raft proposal（复用 `raft/` 内核的 `step/poll` 驱动，宿主 DirectoryStore 模式——锚点见 raft/mod.rs 头注释）；单节点模式使用本地 KV。当前实现补充了 `DesiredStateRecord`（manifest + revision + pending upgrade generation）与 `DesiredStateStore::commit(expected_revision, state)` 原子比较提交。`FileStateStore` 负责本地单owner的有界校验和快照、锁和重启恢复；它不冒称Raft quorum。旧监督器在revision冲突时只产生Wait，升级完成回执必须携带generation。Observed报告逐实例核对规范路径／版本／running，缺失或歧义cohort不会收敛。**施工裁定 BD-3仍是未完成目标**：Node常驻Orchestrator、deploy CLI和双／多Orchestrator的真实Singleton选举尚未接通；`singleton.rs` 的本地状态机不能直接当成选举服务。需固定配置的互斥多数授予／共识提交、持久轮次和执行端拒绝旧命令，不能用SWIM Alive或布尔确认代替，见 [Singleton租约](SINGLETON_LEASE.md)。

### 3.6 F 阶段：调试五件套

| 件 | 落点 | 锚点复用 |
|---|---|---|
| F1 trace span 树 | `parrot-remote/src/frame.rs` trace_line 扩展 `trace_id` 字段透传（Wire flags 预留位 bit）；`parrot app trace <app>` 聚合 cid→span | cid 关联现有实现 |
| F2 镜像 actor | facade copier、有界worker、Wire入站、应用manifest和CLI本地接入已实现；远程会话支持协商、版本确认及退休回执，见 [MIRROR.md](MIRROR.md)。Unix专用MirrorSupervisor已接通持久策略调和、健康放置投影及真实控制回执，见[持久化编排](MIRROR_ORCHESTRATION.md)；宿主仍须执行组件动作，内嵌集群选主、统一调试与全局退休屏障仍待完成 | facade / Wire / 应用装配与管理协议 |
| F3 record-replay | `run --record` 捕获有界帧并写结束回执；`replay` 预检输入后通过 codec 按序执行 ASK/TELL。本地回放支持显式 OTLP，受控计数器已核对两次新实例的业务轨迹及回复摘要。远端回放支持显式目标节点，已取得接收端账本及两端 OTLP。任意外部状态和并发调度的确定性仍需按应用验证。[回放指南](REPLAY.md) | durable.rs WAL 格式参考 |
| F4 孪生门禁 | `tools/federation-lab/src/twin.rs` 输入改 AppManifest；`make twin-app` CI 目标 | twin.rs 既有 |

> F1 当前状态：Rust类型化与普通动态消息已接通进程内因果身份，显式TraceRecorder在实际调用边界记录终态和丢失回执，SpanForest可按明确parent身份呈现单次快照的本地因果森林。
> 未观察到父节点、重复身份和环路单独诊断，不把它们猜成完整树。旧Wire文本诊断仍是cid/path投影；独立的Rust Wire因果父身份传播、持久inbox/outbox传播及受管ContextTasks生命周期现已接通。
> `parrot-app` CLI支持run/replay，显式TraceExporter支持持续OTLP/HTTP导出和关闭收据。run已接通显式入站自动根与收集接线，本地非Send worker生命周期已接通。
> Python/Ray支持显式父身份和handler记录，JVM/Erlang支持逐条ASK/TELL协商及实际受管同步回调的宿主SDK子span，详见 [JVM_CAUSAL_CONTEXT.md](JVM_CAUSAL_CONTEXT.md) 和 [ERLANG_CAUSAL_CONTEXT.md](ERLANG_CAUSAL_CONTEXT.md)。
> 宿主仍须显式配置tracer/采样/导出；JVM/Erlang网关未覆盖追踪BATCH/durable信封、所有自发或任意异步工作及回复存活期。
> Unix runner 的本地查询和 app trace --follow 已接通，见 [APP_TRACE_QUERY.md](APP_TRACE_QUERY.md)。Wasm/native 的可选因果传播与客体子span录制已实现，覆盖的调用和生命周期边界分别见 [WASM_TRACE_CONTEXT.md](WASM_TRACE_CONTEXT.md) 和 [NATIVE_TRACE_CONTEXT.md](NATIVE_TRACE_CONTEXT.md)。Thread/Actix及本地类型化的实际init/before_stop/流安装钩子现有独立记录，见 [ACTOR_LIFECYCLE_TRACE.md](ACTOR_LIFECYCLE_TRACE.md)。其他无父自发入口、整个actor寿命及完整宿主生命周期、采样互通及持久历史仍开放；不能据此宣称完整F1验收。见 [TRACE.md](TRACE.md)。

### 3.7 G 阶段：M1-M5 迁移施工序（09 §11.3 表为验收合同）

1. **G1/M1**：`apps/crawler-lab/src/app_manifest.rs`（`crawler.app.toml` 嵌入或读文件）替换 main.rs 手写装配；保留 CLI 参数→config_overlay 注入；断言：爬取 N 页结果与迁移前 golden 输出一致 + cid 轨迹 hash 一致。
2. **G2/M2**：twin.rs 输入 Manifest 化（G4 联动）。
3. **G2/M3**：`crates/parrot-node/src/builtin_app.toml`（echo/counter/kv/slow 四组件 Manifest）+ main.rs 启动走 `cmd_run` 路径（env 语义不变：PARROT_ACTORS 变为 overlay 过滤）。
4. **G2/M4**：三网关示例 handler 收敛为 `interop/*/tests/` 的 admin-v2 fixture（MG11 数据源）。
5. **G2/M5**：`test_hub_relay.rs`/`test_config_aspect.rs` 等装配入口抽公共 `test_assemble(manifest)` helper——断言逻辑零改动。

---

## 4. 集成锚点（commit 48b34e7 核实；施工前随 master 重核）

| 锚点 | 位置 | 用途 |
|---|---|---|
| sys_event_tag mod | [admin.rs:22](../crates/parrot-remote/src/admin.rs) | B1 新码点 0x03/0x04 挂接 |
| AdminCommand 枚举 | [admin.rs:30](../crates/parrot-remote/src/admin.rs) | V2 超集不改 v1 |
| spawn_named / admin_roundtrip | [system.rs:544](../crates/parrot-remote/src/system.rs) | B1 三方法同族复用 |
| AdminHook（SysEventHook） | [system.rs:666](../crates/parrot-remote/src/system.rs) | B2 v2 命令分发点 |
| caps mod | [handshake.rs:28](../crates/parrot-remote/src/handshake.rs) | ARTIFACTS=1<<5 / WASM=1<<6 / DYLIB=1<<7 |
| serve() | [ray_gw.py:72](../interop/python/parrot_protocol/ray_gw.py) | B3 admin 分支 |
| service/1 | [parrot_gw.erl:139](../interop/erlang/parrot_gw.erl) | B4 admin 帧分支 |
| bridge + Netty ext | [ParrotGatewayMain.scala:61](../interop/jvm/src/main/scala/parrot/protocol/jvm/ParrotGatewayMain.scala) | B5 AdminPort |
| spawn_builtin | [parrot-node/src/lib.rs:316](../crates/parrot-node/src/lib.rs) | B2 Executor + G2/M3 builtin app |
| prefix_handlers | [system.rs:167](../crates/parrot/src/system.rs) | F2 镜像双写 |
| Raft 内核 step/poll | [raft/mod.rs](../crates/parrot-remote/src/raft) | E1 desired 持久化 |
| Singleton lease | [singleton.rs](../crates/parrot-remote/src/singleton.rs) | BD-3 多 Orchestrator 选举 |

**施工裁定记录**（工程消解，不属设计决策）：BD-1 AdminArtifactRef 镜像类型防循环依赖 / BD-2 violating fixture 用静态模拟非真 UB / BD-3 Orchestrator 首期形态=可选组件+直连 admin 口。

---

## 5. 测试矩阵与 DoD（09 §11.2 全量落地）

### 5.1 单元（每任务出口即跑；总数 200+）

按 §3 各模块"测试义务"列执行；补充归属：A1→25+（校验全分支+roundtrip）、A2→15+、A3→20+（含回滚逆序、overlay 优先级）、B1→20+（roundtrip/去重/超时/Unsupported 预判/四方言同向量 golden）、B2→15+、C1→30+、D1+D2→35+、E1→20+（diff 五形态+幂等）、E2→15+（状态机全弧含 Rollback 每入口）、E3→5+。

### 5.2 场景 + 集成归属

| MG | 阶段 | 说明 |
|---|---|---|
| MG12（本地/集群同构） | A4 出口 | app run 轨迹基线建立 |
| MG1-4（跨引擎部署全链） | B3/B4/B5 齐后 | CI docker 四网关起真实进程 |
| MG5-8（升级三策略） | E2 出口 | HotSwap/Rolling/Recreate 各一场 + WAL 零丢断言 |
| MG9-10（引擎重启无感） | E1 出口 | 网关 kill/重启 reconcile |
| MG11（四方言契约 golden） | B1-B5 滚动 | vectors 随方言落地即冻结 |
| 三形态 9 套生命周期 | C2/D2 出口 | 含 RSS 无泄漏断言 |

### 5.3 混沌（F4 出口 + 每夜）

09 §11.2.3 六场景原样落 CI：升级中 kill -9 / Raft 分区 / 网关双杀 / drain 风暴 / dylib 重载 / wasm fuel 风暴。

### 5.4 覆盖率铁律

新 crate 行覆盖 **100%** / 分支 ≥95%（`cargo llvm-cov` 报告归档 `docs/coverage/`）；不可测项入 `docs/coverage-waiver.md`（≤10 条，需求方签批）。

当前尚未达标，也没有已批准的自动豁免。旧报告未绑定当前源码且分支分母为0。可执行的固定工具链/功能组合、源码与采样回执要求、当前分支专项和真实数值门禁见 [COVERAGE.md](COVERAGE.md)。报告生成成功不等于满足上述标准。

### 5.5 性能门禁（G3 独占裸机）

Dylib 增量 <1µs / Wasm 增量 <10µs / deploy 回执 P99 <1s / HotSwap 端到端 <10s / 孪生 ≤100 组件全分支 <10min / record-replay 确定性 hash。

### 5.6 DoD 验收命令表（G3 逐项执行）

```bash
# 编译与静态
cargo build --workspace --all-features && cargo clippy --workspace --all-features -- -D warnings
# 单元 + 集成全量
make test-full && MODE=polyglot make matrix && MODE=stress make test
# 覆盖率
# 分支插桩与原始采样须按 COVERAGE.md 在全新独立目录执行。
# 本地/CI 必须先确认采集及测试成功；不要覆盖早期 dev09.txt。
python3 scripts/check_dev09_coverage.py --report "$coverage_run/report.json"
# MG 跨引擎（CI 同款）
cargo test -p parrot-app --test mg_multiengine -- --ignored
# 混沌门禁
make twin-app                      # M2 孪生 Manifest 化后的入口
# 行为等价（M1/M5）
apps/crawler-lab/run_regression.sh # 固定负载计数与查询 golden 对比；不是 cid 轨迹／manifest 迁移验收
# 性能
cargo bench -p parrot-wasm -- --gate c1 && cargo bench -p parrot-abi -- --gate d2
```

**G 阶段 DoD**：上表全绿 + M1-M5 各自断言（09 §11.3 表右列）+ 覆盖率报告签收 + `TECH_DESIGN_09` 决策 D1-D4 核销行勾选。

---

## 6. 实现注意事项（本仓库已知坑）

1. **inventory 注册键跨测试二进制隔离**：消息/工厂 type_key 带测试名前缀（`bin:app_tests::X#v1` 模式——crawler-lab/test_hub_relay 先例），否则跨二进制收集冲突。
2. **mem 直连对 knobs**：`connect_mem_pair` 两侧 ConnParams 各自取 config.knobs——B2 Executor 测试里双侧都要断言（配置切面 CFG2 先例）。
3. **升级路由切换 × TELL 重排 seq**：HotSwap Switching 阶段新实例从 seq=1 冷启动——接收端 reorder 冷启动路径（250ms gap）天然兼容，但 drain 中残留旧 seq 迟到帧会被 LATE_TELL_DROPPED——MG5 断言必须把这类丢弃计入预期（不是 bug）。
4. **AdminReply 码点向后兼容**：v2 回执一律走 0x04 tag；老 Rust 节点对 0x03 的防御路径已存在（ingress 未知 tag 丢帧+warn）——B1 需补"未知 sys_event tag 回 ERROR 帧"用例固化该行为。
5. **wasmtime 体积/编译时**：feature gate `wasm` 默认关；CI 加 `--all-features` 全编译档与默认档双跑（R1）。
6. **JVM 测试挂接**：B5 的 ScalaSpec 进 `interop/jvm` mvn test；`make matrix` 已含 mvn 入口（Makefile:191 风格）——新增 `test_admin_v2` 目标挂同一矩阵。
7. **Bootstrap 顺序**：parrot-app CLI 起 thread 引擎必须用 `ThreadActorSystem::shared()`（set_self_weak——CFG5 踩过的"System self reference not initialized"坑）。
8. **Raft 时钟注入**：E1 持久化测试用注入 Clock（raft/mod.rs 头注释明令禁止系统时间差判任期）。
9. **dylib 测试跨平台**：fixtures 构建产物名平台差异（.dylib/.so）——用 `env!("CARGO_CDYLIB_FILE_PREFIX_testcomp")` 类机制或 build.rs 探测，禁止硬编码后缀。
10. **行为等价基线先行**：G1 动手前先在 master 上录制 crawler-lab cid 轨迹 golden（迁移前快照）——否则"等价"无参照。
