# DEV_04 · P4 集群深化开发文档（sharding / singleton / 批量帧 / C++ lite）

> 状态：**开发文档（实施合同）** · 2026-10-04 · 基准 commit `9e35fc0` + DEV_01-03 交付后
> 设计依据：[06](./TECH_DESIGN_06_P2-P4集群与联邦详细设计.md) 第三部分（P4.1-P4.3）
> 前置：DEV_02 DoD（SWIM/Receptionist 是 sharding/singleton 的地基）
> 上位约束：[07 §14.6 E5](./TECH_DESIGN_07_异构联邦协议设计.md)

---

## 0. 范围与红线

**做**：Cluster Sharding（D1，复用 ADR-14）+ Cluster Singleton（D2，租约制）+ 批量帧 BATCH（D3）+ C++ lite 与 C ABI（D4）。

**不做（红线）**：
- 实体自动状态迁移协议（06 P4.1 明示：P4=无状态实体或状态外部化已由业务完成；有状态迁移=akka event-sourced 配合，超出范围）
- Directory/RESOLVE（P5）
- gossip digest（P6）

---

## 1. 任务分解

```
D1 sharding ── 依赖 SWIM 成员表 + ADR-14 Sharded 调度
D2 singleton ── 依赖独立授权协议／持久任期／执行端围栏，SWIM只提供故障线索
D3 BATCH ── 依赖 DEV_01 帧层（flags bit2 已分配）
D4 C++ lite / C ABI ── 独立（协议子集同 TS lite）
```

估算：D1=5d D2=3d D3=2d D4=6d 缓冲 3d。

---

## 2. D1 · Cluster Sharding（parrot-remote/src/sharding.rs）

### 2.1 机制（06 P4.1）

```rust
// 原两级亲和目标路径（不同于当前 Node /shards/{family}/{key} 入口）：
// ask(parrot://…/user/entity-{key}) → facade 命中 ShardRouter（注册为 /user/entity-* 前缀处理器）
// → ring.node(hash(key)) → 目标节点本地 spawn（thread 引擎 Sharded{affinity_key:key}——两级亲和）
```

### 2.2 rebalance

membership 变更 → 哈希环更新 → 迁出节点对未完成消息 drain → 实体 passivate（stop + 可选状态快照 KV 回调）→ 新 holder 惰性再激活。

2026-11-11当前本地契约：单锁保护哈希环及实体登记，spawn前由
`begin_activation`预留Activating代次；`activated`／`passivated`只接受原
`EntityLease`，陈旧回调不能影响同key同node的替代代次。`rebalance`返回
可失败的退休请求，保留真实旧宿主，空成员集也请求退休；宿主实际清理完成后才
确认并允许新代次预留。HashRing实际被DirectoryShards使用，但coordinator目前
只有测试调用；新的Node路由独立组合HashRing与共识授权，不复用该本地表。API迁移、输入及责任
边界见[本地分片契约](SHARDING.md)。各节点独立登记不能保证集群单活。

标准Directory角色现提供[经共识提交的条件所有权元数据](OWNERSHIP_AUTHORITY.md)，
持久保存请求结果与代次，并使用实际认证入口。ShardCoordinator尚未消费此服务；
所有权变更不会停止旧actor或隔离其在途效果，不能替代执行端围栏与退休接线。
同一服务现有[外部化状态接收端](FENCED_STATE.md)，在状态写入的同次Raft应用中
检查当前持有者、代次及状态版本；真实actor示例会拒绝仍存活旧actor的新写入。
该围栏只保护这个状态接收端，不代替其他副作用的围栏与退休。
2026-11-12的[Node分片宿主](SHARD_ROUTER.md)已接通实际路由、有界准入、真实子actor、
正常退休／释放与状态接续，并有mTLS独立进程测试和可运行示例；成员由操作者明确配置，
family只串行处理路由和准入，不同实体由独立EntityWorker执行；单实体业务仍保持FIFO。
普通宿主在进程崩溃／同身份重启时仍拒绝夺取未释放代次。使用 PostgreSQL 围栏的宿主已支持成员故障后的自动位置收敛和按需重建。ADR-14 两级执行亲和及 D1/D2 的其余验收仍待完成。

### 2.3 测试义务（06 验收）

- PostgreSQL 围栏宿主可按 SWIM 报告选择名单内的活动节点。三个宿主的网络分区用例覆盖仍在运行的旧 actor、数据库拒绝旧票据及更高成员代次恢复后的回迁。[SWIM 分片放置](review/independent-2026-10-08/shard-swim-placement-20261201/README.md)

- 三个独立 mTLS 宿主中强杀实际持有者，保持 Directory 和 PostgreSQL 可用。已验证正常业务入口在 **5 秒内**读回原状态、写入及原节点重启后回迁。[三宿主验证记录](review/independent-2026-10-08/shard-crash-route-20261201/README.md)
- 在 A 存活并可访问数据库时隔离 A 与 B、C，已复核 B 接管、旧事务拒绝、旧 actor 析构及连接恢复后的状态回迁。[网络分区与回迁](review/independent-2026-10-08/shard-partition-heal-20261201/README.md)
- B 接管后在释放前退出、两个候选争抢同一代次，以及接管期间 Directory 失去多数派后换主，均有独立进程记录。[接任者二次故障](review/independent-2026-10-08/shard-successor-loss-20261201/README.md) · [并发认领](review/independent-2026-10-08/shard-competing-hosts-20261201/README.md) · [Directory 换主](review/independent-2026-10-08/shard-directory-failover-20261201/README.md)
- 当前`sharding_membership_removal`注入成员移除和退休确认，验证精确受影响键集与代次顺序；不kill节点，也不证明5秒门禁。
- 当前`sharding_affinity_l1`只验证同key的节点放置稳定，不验证实际同线程执行。
- 当前`sharding_local_retirement_and_state_transfer`验证两个实际本地实例间的退休、显式checkpoint恢复及有序效果ID，不证明自动网络drain、故障无丢失或重试去重。

---

## 3. D2 · Cluster Singleton（parrot-remote/src/singleton.rs）

目标仍是租约制 singleton（06 P4.2，lease 10s / renew 3s）：候选节点须向固定投票配置取得真实、互斥且有期限的多数授予，或经共识提交所有权。SWIM Alive 视图仅提供故障线索，不能充当多数授予或防双主证明；轮次须持久化，执行端须拒绝旧轮次命令并正确退休旧 owner 的在途工作。

标准节点通过 `RunningNode::install_singleton` 托管业务 actor。每次续约推进 Directory 记录号，接任者须观察未变化的记录并经多数派提交取得新任期。宿主从已提交状态构造 actor，稳定路径按持有者转发。Directory 在提交业务更新时核对授权，宿主在返回成功回复前再次核对任期。[Singleton 租约与宿主 API](SINGLETON_LEASE.md)

用途：云 proxy 分配器、全局定时器、ACL 管理者。

业务客户端只需连接一个能传播成员信息的宿主。真实进程用例中，客户端观察到目标地址撤回，同身份宿主在新端口启动后通过 SWIM 发布更高代次。原有业务引用据此重新直连。成员代次用于发现地址，业务写入仍需当前 Directory 授权。[换端口恢复与旧代写入围栏](review/independent-2026-10-08/singleton-swim-rejoin-20261201/README.md)

强杀持有者到接任者首次成功业务写入的门槛为 **13 秒**。进程用例覆盖三个本机 mTLS Directory 进程、两个独立业务宿主、同身份重启、旧宿主与 Directory 断连、迟到命令及成功回复。使用 `apply_command` 的业务请求将状态和原回执一起提交；接任者按窗口与业务 ID 去重。三个投票进程全部从原盘重启后也验证了原回执与退休水位。外部业务系统须在自己的事务提交点核对授权并持久保存回执。[真实进程记录](review/independent-2026-10-08/singleton-business-host-20261201/README.md) · [跨宿主重投与全体冷启动](review/independent-2026-10-08/singleton-business-receipts-20261201/README.md)

---

## 4. D3 · 批量帧（BATCH）

- 原生连接写循环已接入普通 TELL、协商的有序 DATA 与带独立回执的 ADMIT。写侧由首条开始计时，5 ms 或 64 条刷批，ADMIT 只合并已排队的成员。编码、兼容性和逐成员资源边界见 [BATCH.md](BATCH.md)。
- mTLS TCP 用 1,000 和 10,000 条/秒的输入负载逐条核对应用实收。10,000 条固定 16 字节样本在 Linux Release 使用 235,828 个 Parrot 数据帧字节，相同消息逐条编码为 2,200,000 字节。完整测量和故障范围见[本批验收](review/independent-2026-10-08/outbound-batch-20261128/README.md)。

---

## 5. D4 · C++ lite 与 C ABI（`native/cpp-lite/`）

### 5.1 C++ lite（协议子集同 TS：HANDSHAKE/HEARTBEAT/ASK/REPLY/TELL + receptionist 注册）

- 单头文件 + 单实现（`parrot_lite.h/cpp`，≤2000 行）；帧解析 memcpy+reinterpret（固定头 28B 布局）
- golden vectors 断言（GoogleTest 或 assert 宏最小集）

### 5.2 C ABI（机器人主控混合体：Rust 主控 + C++ 执行器进程内直连——04 §9）

```c
// parrot_lite.h——稳定 C ABI（符号零破坏演进）
int  pl_connect(const char* url, const char* node_id, const char* tls_dir);
int  pl_register(const char* key, const char* path, const char* caps_json);
int  pl_ask(const char* target_path, const char* type_key, const uint8_t* payload, size_t len,
            uint8_t** out, size_t* out_len, int timeout_ms);   // 调用方 free(*out)
int  pl_tell(const char* target_path, const char* type_key, const uint8_t* payload, size_t len);
void pl_poll(int timeout_ms);   // 事件泵（onAsk 回调派发）
void pl_close(void);
```

### 5.3 测试义务

- vectors（C++ 侧断言同一 `protocol/vectors/wire1.json`）
- `cpp_interop_ask`（Rust 节点 ↔ C++ lite 双向，同 akka 门禁口径）
- `cabi_smoke`（Rust dlopen C++ 共享库直调——混合体场景闭环）

---

## 6. DoD

1. workspace 全绿 + C++ 测试绿（四语言矩阵扩 C++）
2. D3 的 10,000 条/秒输入样本已核对接收端数据帧字节，收益超过 60%。分片与 singleton 的强杀恢复记录分别见第 2.3 节和第 3 节，各自说明了计时终点与夹具条件。
3. 04 §13 P4 勾选；C ABI 符号表冻结（semver-checks on cbindgen 输出）

---

## 7. 实现注意事项

1. **ShardRouter 的 facade 注册**：已有 `register_prefix_handler` 静态处理器及 `register_prefix_resolver` 路径感知入口，后者接收完整路径并返回实体引用。普通示例注册 `/user/entity-`；实际Node路由注册 `/shards/{family}/` 及单跳接收的 `/_shards/{family}/`，不含星号。显式远程及真实本地actor仍优先；最长匹配拒绝不退更短前缀，替换语义与锁外回调保持。Node 已组合授权与真实退休，PostgreSQL 围栏宿主支持进程故障后的自动位置收敛。完整 D1 验收继续跟踪，见[Node分片契约](SHARD_ROUTER.md)。
2. **租约的多数派定义**：基于固定且一致的投票配置，实际取得严格多数的互斥授予；不能以各自可见Alive集合为分母或仅统计可达性。需要真实授予／共识协议、持久轮次和执行端围栏；仅在本地把 `quorum_ok=false` 改成Vacant不足以阻止旧 owner 的副作用。
3. **BATCH 与 URGENT 交互**：批量帧不设 URGENT（语义互斥，编解码断言拒绝）。
4. **C ABI 的字符串所有权**：`pl_ask` 出参 `out` 由调用方 `pl_free(out)`（补一个 pl_free）——双 free/泄漏是 C 混合体最常见事故。
5. **C++ 端 u64 cid**：`uint64_t` 原生支持（比 TS 简单），但 LE 转换手写（不依赖 Qt/boost）。
