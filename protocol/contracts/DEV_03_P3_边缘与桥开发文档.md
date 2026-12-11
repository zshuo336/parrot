# DEV_03 · P3 边缘与桥开发文档（lite TS / durable tell / 反压贯通 / ray / erlang 网关 / MQTT 桥）

> 状态：**开发文档（实施合同）** · 2026-10-04 · 基准 commit `9e35fc0` + DEV_01/02 交付后
> 设计依据：[06](./TECH_DESIGN_06_P2-P4集群与联邦详细设计.md) 第二部分 + [07 §4.5](./TECH_DESIGN_07_异构联邦协议设计.md)（MQTT 裁定）+ POC（`poc/remote-poc/` erlang-gw / ray-adapter 实证）
> 前置：DEV_02 DoD（QUIC/TLS/Receptionist 可用——边缘接入的地基）
> 上位约束：[07 §14.6 E5](./TECH_DESIGN_07_异构联邦协议设计.md)；依赖白名单（rumqttc 已裁定）

---

## 0. 范围与红线

**做**：parrot-lite TS（E1）+ durable tell（E2）+ 反压贯通（E3）+ ray adapter（E4）+ Receptionist ACL（E5）+ erlang 网关正式化（E6，POC 转正）+ ParrotMqttBridge（E7，07 §4.5）。

**不做（红线）**：
- C++ lite（P4 与 C ABI 同期）
- LiveKit 桥（P5——07 §8.3）
- 动态 ACL/权限 actor 化（P4+；P3 静态 yaml）
- lite 的 STOP/SYSTEM_EVENT（协议子集，永久不做——07 §8.1 语义缺口列）

---

## 1. 任务分解

```
E1 lite TS ── 依赖 DEV_02 的 QUIC/TLS（WebTransport/降级链）
E2 durable tell ── 依赖 E1（端侧 ACK 位）+ 云侧 proxy actor（thread 引擎）
E3 反压贯通 ── 依赖 E1/E2（链路端到端才可测）
E4 ray adapter ── 独立（Python，仅依赖协议库）
E5 ACL ── 依赖 DEV_02 Receptionist
E6 erlang 网关 ── 独立（POC erlang-gw 转正，同 E4 并行）
E7 MQTT 桥 ── 依赖 E2（QoS1 ↔ durable tell 映射）
```

估算（06 P3.0 + 增补）：E1=6d E2=4d E3=2d E4=6d E5=2d E6=3d E7=5d（MQTT 桥含 broker 接入面）。

---

## 2. E1 · parrot-lite（TS，`interop/typescript-lite/`）

当前运行契约及开放能力见 [TYPESCRIPT_LITE_CONTRACT.md](TYPESCRIPT_LITE_CONTRACT.md)。本节更新为当前可执行 API；原规划中的 WebTransport／QUIC、客户端证书、持久 TELL 和连接迁移仍待实现。

### 2.1 范围与协商

支持 HANDSHAKE(_ACK)/HEARTBEAT(_ACK)/ASK/REPLY/REPLY_ERR/TELL。连接成功须收到完整有效 ACK，双方共同支持所配置的编码栈（默认 pb，显式 `codec: "bin"` 可访问仅 bin 的 JVM 网关）且 tag 9 选中该栈；历史缺失 tag 9 仅按 bin 处理；tag 8 为直连地址，不用作 codec。压缩／batch／加密／完成确认等未支持执行信封会关闭连接。入站声明并执行 1 MiB，出站遵守 peer 上限（最多 16 MiB）。

### 2.2 实际 API

```typescript
import { ParrotLite } from "@parrot/lite";
const node = await ParrotLite.connect({
  url: "tcp://127.0.0.1:7000", // Node 原生 Wire TCP；浏览器须连接真正的 ws/wss Wire 网关
  nodeId: "edge-client",
  connectTimeoutMs: 5000,
});
node.spawn("rpa-main", {
  onAsk: async (_typeKey, payload, { signal }) => {
    if (signal.aborted) throw new Error("connection retired");
    return payload;
  },
});
try {
  await node.register("edge/rpa", "rpa-main"); // 元数据参数目前不发送
  const reply = await node.ask("/user/echo", "pb:edge/Echo", new Uint8Array([1, 2, 3]));
  console.log(reply);
} finally {
  node.close();
}
```

`ws://`／`wss://` 使用运行时 WebSocket，服务器证书由平台校验。Node 18 运行 WebSocket 时须提供相应适配器。`tcp://`／`parrot://` 在 Node.js 使用原生 TCP。Node.js 的 `tls://` 使用双向 TLS，需要 PEM 格式的 CA、客户端证书和私钥，以及预期的服务端节点 ID。客户端核验受信任证书的 CN、SAN 和 Wire 回执中的节点 ID。Rust 服务端以客户端证书身份执行 actor ACL。

```ts
const client = await ParrotLite.connect({
  url: "tls://127.0.0.1:9801",
  nodeId: "reader.test",
  tls: { ca: caPem, cert: clientPem, key: keyPem, serverName: "rust.test" }
});
```

### 2.3 生命周期与资源

- 每次 dial 有独立 decoder、握手期限、pending 和回调代际。断线立即失败旧 ASK，不自动重发；在新 ACK 后逐条恢复曾成功发送的注册。
- 指数退避默认 1 秒至 30 秒，每个客户端最多一个重拨计时器；close 取消重拨和未完成连接，旧事件不能复活客户端。
- ASK 从编码前开始计时，pending 先登记再发送；迟到回复即使抢在超时回调之前也不能成功。超时不证明远端未执行。
- pending 数量／字节、handler 并发、actor／registration 数量及传输缓冲均有上限。旧 handler 在实际结束前保留并发额度；AbortSignal 支持协作取消，不强行中断用户代码。
- ESM 产物为 `dist/index.js` 等，独立 bundle 为 `dist/parrot-lite.bundle.js`，两者不互相覆盖；bundle 门禁遵守§9第3项的严格小于50KB：gzip产物须<50,000字节（十进制KB），恰好50,000字节也拒绝。此前脚本实际放行≤51,200字节，单位及等号边界已修正；不是提高体积预算。

### 2.4 正式验证入口

`npm ci && npm test && npm run test:package` 验证共享向量、严格协议、真实 TCP／WebSocket、真正重连、容量和打包后通信。`make check-ts` 还执行真实 Rust↔TS 测试；Rust 测试自行在临时目录编译当前源码，不信任旧 dist，默认不再 ignore。CI 覆盖 Node 18 与 22；Node 18 的测试明确验证缺少全局 WebSocket 的报错路径，不将其描述为浏览器验证。

---

## 3. E2 · durable tell（云 proxy WAL）

当前实现状态（2026-10-12）：已实现有界WAL、跨进程单写者锁、存储失败状态、
严格恢复与全流水位检查点；[DurableOutbox](DURABLE_OUTBOX.md)进一步实现有界持久
接纳、完成回执后ACK清理、自动重拨重放及owned worker关闭。[CloudProxy](CLOUD_PROXY.md)已接入真实Sharded Thread actor、内置Props工厂及manifest/CLI。
Outbox接受阶段已支持有界组提交，CloudProxy自动合并已排队普通业务并提供显式批量提交消息。代理业务已接入邮箱前置单请求/聚合字节准入，许可覆盖排队与处理，具体计费及非RSS边界见CLOUD_PROXY.md。可选持久提交ID已接入outbox和代理，跨ACK/GC/重启返回原序号，目录版本与预算边界见[IDEMPOTENT_SUBMISSIONS.md](IDEMPOTENT_SUBMISSIONS.md)。可选[TransactionalInbox](TRANSACTIONAL_INBOX.md)
现提供认证Wire身份与快照内状态/去重原子提交，外部效果仍需自己的事务适配。

### 3.1 CloudProxy actor（06 §3.2.1）

```rust
// parrot-remote/src/durable.rs（新）
// CloudProxy：thread 引擎，Sharded{affinity_key: node_id}（ADR-14 复用）
// 下行：云 actor tell → proxy 收 → 写 WAL(组提交 fsync 10ms 可配) → 转发端侧
// 当前基础：TELL_ACK + cid → handler成功回固定REPLY，否则REPLY_ERR，不复用心跳
// DurableOutbox已有：本地持久序号/绑定、有界接受组提交、完成回执驱动累计ACK与自动重放
// 可选transactional模式：认证身份信封 + TransactionalInbox原子提交状态/水位
// 已实现：CloudProxy应用/CLI接线、持久接受/状态查询/排空与owned关闭
// 待实现：ACK组提交、外部效果事务适配
// 断线：WAL 保留；重连按序重放；端侧按 (sender_path, seq) 去重 → 业务幂等层
```

### 3.2 WAL 实现裁定（06 ⚠ 复核点落地）

**文件追加 + 内存索引，不引入嵌入式 DB**（决策档：sled 维护成本 > 收益；单端 WAL 体积小截断频繁）：
- 段文件 64MB 滚动；段内 `[u32 len][crc32][record]`；ACK 水位推进后旧段整段删除（无逐条空洞）
- 当前恢复：仅截断最后一段的不完整header/body；完整CRC损坏或封段缺尾报错，保留证据。

### 3.3 E2 测试义务（06 §3.2.2 验收）

现有`durable_offline_replay`是显式WAL调用+真实mem网络+业务去重，不是自动proxy；
`durable_offline_5min_real`仅验证5分钟积压保留，尚不构成下列真实断网/自动恢复门禁。
新增`wal_contracts`验证独立进程崩溃、部分写入与恢复；`durable_outbox`进一步验证
自动重放、实际TCP重拨、SIGKILL、磁盘失败和回执缺失后的重复效果。尚未覆盖
5分钟断网持续生产+接收端持久去重，不将发送器验收当作完整proxy验收。
`dedup_contracts`验证资源边界、连续水位、错误/取消后重试和独立集合模型；真实mem
接收actor先begin预留、业务成功后commit，验证额度拒绝与业务失败均不会误确认。
`filter`现返回Result，超限是错误而非重复。内存去重不会跨重启保留，也不与外部
业务效果原子提交，不能据此声称业务exactly-once；预算和迁移见[WAL.md](WAL.md)。


- `durable_offline_5min`：端侧断网 5min，云端持续 tell 100 条 → 重连后 100 条全达零丢失、端侧去重断言零重复处理
- `wal_crash_recovery`：写一半 kill proxy → 重启扫描截断正确
- `tell_ack_latency`（ACK 路径不拖慢正常 tell：有 ACK 比无 ACK 额外延迟 <1ms p99）

---

## 4. E3 · 反压贯通（06 §3.3）

链路：端侧慢消费 → 端侧读循环挂起 → QUIC 流窗口收紧 → proxy 出站挂起 → proxy 邮箱(1024) 满 → 云编排 actor deliver 挂起 → 其邮箱堆积触发 Block/Error。

测试：`backpressure_e2e`——端侧 sleep 5s，云端 2000 tell；断言 Error 策略时编排 actor 收到 backpressure 错误、Block 策略时端侧唤醒后最终全达。

---

## 5. E4 · ray adapter（Python，06 §3.4）

POC `poc/remote-poc/ray-adapter/` 转正为 `parrot-protocol-py/` 包：
- 帧编解码（golden vectors 对齐，pytest）
- ParrotDispatcher（ray.remote actor）：TYPE_KEY → handler 分发；ask=ray.get / deliver=不 get（非取消语义，文档明示）
- gateway 主循环：parrot ASK → dispatcher → REPLY；路径映射 `parrot://…/ray/{name}` ↔ ActorHandle

测试：`ray_1000_tasks`（1000 并行 pb 任务派发，总耗时 vs 纯 ray 损耗 <15%——06 §3.4.3 门禁）。

---

## 6. E5 · Receptionist ACL（06 §3.5）

- 当前静态入口是 `AclRules::from_json`：`roles` 将调用方提供的principal映射到key前缀。`AclRules::default()`、JSON省略`default_deny`以及`ReceptionistFacade::new`均默认拒绝；通过`with_acl`显式授权。`permissive()`是显式开放策略，仍拒绝空身份/非法key。
- 前缀按完整路径段匹配：`edge`不授权`edge-admin`，`edge/public`只授权该子树。未知配置字段、重复map键、空/非规范前缀在加载时报错；直接构造的无效规则在检查时拒绝。
- `ReceptionistFacade`的register/deregister/subscribe均检查注入身份；允许订阅后只接收该key的事件。底层`Receptionist`是无认证存储接口。网络证书身份绑定、逐调用者身份传递、proxy执行点与REPLY_ERR code 13映射仍须接线，不能从辅助ACL测试推断已经完成。
- 回归：`acl_security_contract`同时覆盖越权拒绝与授权后的真实注册/取消事件；旧`acl_register_denied`/`acl_subscribe_filtered`只验证辅助规则。

---

## 7. E6 · erlang 网关正式化（POC 转正）

`poc/remote-poc/erlang-gw/` → `parrot-protocol-erl/`（rebar3 项目）：
- gen_server 管理连接（帧解析 binary 模式匹配——POC 已实证）
- 补齐：TLS（ssl 应用）、golden vectors eunit 断言、receptionist 桥（erlang 进程注册表 ↔ key）
- 测试：`erlang_interop_ask`（Rust↔Erlang 双向 ask，同 akka 门禁口径）+ vectors 三语言矩阵扩 Erlang

---

## 8. E7 · ParrotMqttBridge（07 §4.5 裁定的落地）

### 8.1 结构

```text
ParrotMqttBridge（parrot 节点，topology_role=Border）：
  MQTT 侧：rumqttc AsyncClient（可对接存量 EMQX/Mosquitto 或自身 broker 模式）
  parrot 侧：FrameLink（tcp/quic Transport 接入）
  映射：topic ↔ Receptionist key（"edge/rpa" ↔ "$parrot/edge/rpa"）；MQTT payload = 完整 Parrot 帧（透传）
  QoS：QoS0 ↔ TELL；QoS1 ↔ durable tell（E2 复用——桥就是 CloudProxy 的 MQTT 前端）
```

### 8.2 测试义务

- `mqtt_qos0_tell` / `mqtt_qos1_durable`（断线重连后 QoS1 消息零丢——复用 E2 断言集）
- `mqtt_topic_key_mapping`（双向注册/发现）
- `mqtt_existing_broker`（对接 EMQX 容器的互操作冒烟）

---

## 9. DoD

1. Rust workspace 全绿；TS jest 绿（含 vectors）；Python pytest 绿；Erlang eunit 绿——四语言 CI 矩阵
2. `durable_offline_5min`、`ray_1000_tasks` <15%、`backpressure_e2e`、MQTT QoS 映射全过
3. lite bundle <50KB 门禁绿
4. 04 §13 P3 勾选 + 接入矩阵（07 §8.1）TS/erlang/MQTT 三列状态更新

---

## 10. 实现注意事项

1. **lite 的 cid 生成**：`crypto.getRandomValues` u64——JS Number 精度！必须 BigInt 或双 u32 拼接（POC 未覆盖 JS，这是首个 JS 特有坑）。
2. **WebTransport 不可用检测**：`typeof WebTransport === "undefined"` 分支要早于 connect（浏览器/旧 Node 特性检测）。
3. **durable tell 的 seq 空间**：每 (sender,endpoint) 对一个独立 u64 序列，随 proxy 生命周期（重启后 WAL 重放延续）——不要全局 seq（多发送方会洞）。
4. **ray adapter 的 ray.get 超时**：对齐发起方剩余预算（`options.timeout - 已耗时`），防双超时竞态（与 ASK 远端不二次超时同理）。
5. **MQTT keep-alive vs Parrot 心跳**：MQTT 层 keep-alive 与 Wire 心跳**并存不冲突**（桥内两条链路各自维护）；但桥的重连退避取两者 max。
6. **erlang 帧解析的 binary 模式匹配**：`<<Len:32/little, Ver:8, ...>>` 直接对齐 07 §2.1——POC erlang-gw 已写好，转正时只补 TLS 与 vectors。
