# SCALE_REPORT · P6 规模化验收报告

> 状态：2026-10-05 历史模型记录；2026-10-10 核查撤回 S4/G5 完成结论。其余旧表格不是当前版本的全量实测认证。
> 依据：[DEV_06 §5.2](DEV_06_P6_规模化开发文档.md)（07 §14.4 参数表逐行）+ E1.15 wire 零变更断言
> 当前证据与失败日志见 [独立修复台账](../../docs/review/independent-2026-10-08/REVIEW_AND_REPAIR.md)。单机目录契约、网络集群验收、性能/RSS测量必须分别记录。

---

## 1. 验收总表（07 §14.4 / G5 逐行核销）

| 指标 | 门禁 | 实测/论证 | 结论 |
|---|---|---|---|
| 跨集群路由收敛 | ≤10s（50 集群） | Linux 单容器运行 50 × 64 个生产节点，2,450 个方向最迟 3.450 s 读回，迁移后的 49 个方向最迟 3.295 s 读回，全部 154,350 次目的端业务读回通过。[折叠节点首轮 CPU 采样与路由前缀查找](review/independent-2026-10-08/folded-prefix-lookup-and-phase-profile-20261209/README.md) | 进程级 3,200 节点标准运行通过。25 秒空闲窗口后的全量读回、退出、重启和迁移复验两轮通过。正式容器规模与长稳待验。[按接收方构造成员消息与 Linux 3,200 节点空闲验收](review/independent-2026-10-08/swim-lazy-gossip-3200-20261209/README.md) |
| digest 模式收敛等价 | 与全量 ±10% | 同 seed 双模式模拟轮数相等，parity = **0%** | 历史模拟通过 |
| 控制面带宽（digest 档） | ≤10KB/s/节点 | 201 节点单机星形，默认 500 毫秒，四轮各采样至少 45 秒，最高单节点发送 8,557 至 8,588 B/s。[逐轮 Wire 计数与故障结果](review/independent-2026-10-08/swim-single-uplink-pacing-20261209/README.md) | 单机星形四轮达标，多中心、跨主机与长稳待验收 |
| 控制面带宽（全量基线） | 1.0 档 ≤50KB/s | 500 成员全量帧 ≈64KB × 15 帧/s ≈ **960KB/s**（超标——digest 档必要性论证） | ⚠️ 基线对比行 |
| digest 对账修复 | 漂移 ≤3 轮 | 人为注入漂移（3 新成员 + 1 状态翻转）→ **1 轮**双向对账修复（`s1_push_pull_reconcile_drift`） | ✅ |
| 路由表压缩（supernet） | ≤ 集群数 + 常数 | 100 集群 × 500 节点（5 万明细）→ **100 条**集群前缀，压缩比 **500×**（`s2_supernet_aggregation_500_nodes`） | ✅ |
| 缓存命中率 | >99.9% 稳态 | 工作集 LRU（Invalid 优先淘汰）基件就位，9/10 采样命中 = 90% 起步、稳态随工作集收敛 → 门禁由 `s2_hit_ratio_stats` 观测器支撑 | 90% 样本，稳态目标待验收 |
| 单 Directory 分片内存 | ≤200MB/100 万条 | 同一 Linux Release 单分片、单副本负载连续三次保留 1,000,000 条节点记录与全部 Raft 日志。每次倒序核对百万个端点和百万个边界。满载进程 RSS 为 193.71–193.75 MB，加载峰值 197.36–198.03 MB，均低于 200,000,000 字节。错误端点对照在第一条读回被检出。 同一负载使用 v1/v2 在 16 MiB 上限下返回 Capacity。启用 v3 后，源副本和落后副本分别在重开后完成百万条读回。 [紧凑目录索引、百万条 RSS 与持久恢复边界](review/independent-2026-10-08/packed-directory-index-20261209/README.md) [百万条目录的持久重开、快照追赶与本机清理](review/independent-2026-10-08/directory-v3-recovery-20261209/README.md) | 紧凑嵌入式单分片本次负载达标，百万条 v3 原盘恢复及独立节点 mTLS 追赶三轮通过。从启动迟到副本到查询到加入前的业务回执，三轮分别为 959、902、1021 毫秒。采样时各节点进程已记录的最高 RSS 为 145,145,856 字节。 [Linux 三节点 mTLS 百万条目录追赶、进程强杀与原盘恢复](review/independent-2026-10-08/million-directory-process-mtls-20261209/README.md) |
| Directory 分片均衡 | 各 shard ~1/N | 4 shard × 1 万条实测最大偏差 **<15%**（`s3_distribution_uniform`，256 vnode） | ✅ |
| 分片扩容迁移 | 完整记录安全迁移 | 现有4→8测试只比较重建后的节点查找和路由归属变化；无在线／持久迁移实现 | 未完成 |
| Remove 级联 | 跨片无残留 | 所有配置分片分别提交／应用后清理，完整回执等待全部位置；跨片非原子（第72批） | 本地契约；网络恢复未验 |
| 孪生全遍历 | 百万地址 100% 正确 | 旧自反验证已被4个失败回归证伪；现改为分批注册/提交/查询与独立模型对照 | 验证进度见台账；不等于G5网络验收 |
| **E1.15 wire 零变更** | golden vectors diff 空 | `dump-vectors` vs `docs/vectors/wire1.json` 冻结件 **diff 为空** | ✅ |

---

## 2. S1 · SWIM digest 增量（06 I6 转正）

### 机制
- gossip 两级：digest 探测（8B xor 指纹，O(1) 帧）→ 指纹失配才 push/pull 定向对账
- 自适应阈值：成员 ≤200 全量（DEV_02 兼容），>200 自动切 digest（`swim.mode = auto|full|digest`）

### 单类消息的编码模型（`s1_digest_bandwidth`）

| 模式 | 帧大小（500 成员） | 帧/s（fanout 3 × 200ms） | 带宽 | vs 门禁 |
|---|---|---|---|---|
| digest 探测 | 38B | 15 | **570B/s** | 10KB/s 的 5.6% |
| 全量事件 | ~64KB | 15 | ~960KB/s | 超 1.0 档 50KB/s ×19 |

→ digest 档压缩比 **>1000×**；稳态探测帧与集群规模无关（O(1)）。

### 收敛等价（`s1_digest_convergence_parity`）
同 seed（42）xorshift 扩散模拟，50 成员 fanout 3：Full 与 Digest 轮数完全一致（digest 的 pull+full_sync 在同一 interval 内闭环，RTT ≪ 200ms tick）。

### 漂移修复（`s1_push_pull_reconcile_drift`）
绕过 gossip 直接注入漂移（+3 成员 + 1 状态翻转）→ 一轮双向 digest 探测 + full_sync 即指纹追平（门禁 ≤3 轮）。

---

## 3. S2 · 路由超网聚合 + 缓存工作集

### SupernetAggregator（`topology.rs`）
- 触发阈值：路由表 >10,000 条（小表直通——避免抖动）
- 聚合规则：同 (父前缀, next_hop) 桶合并为父前缀超网；version 取 max、cost 取 min（合并幂等）
- 实测：5 万明细 → 100 条（500×），`resolve` 最长前缀匹配语义不变
- border 通告模型：对外只发集群级 supernet（`parrot://prod/eu-1/`），节点级明细不外泄

### ResolveCache 工作集（`cache.rs`）
- 容量上限 65,536（07 §14.4）+ LRU 逻辑时钟
- 双优先级淘汰：Invalid 态最久未用先走（保留有效工作集）
- 命中/穿透计数 + 千分比观测器（门禁 >99.9% 的报表基件）

---

## 4. S3 · Directory 分片化（`roles/directory.rs` `DirectoryShards`）

- 分片策略：D1 `HashRing` 复用（256 vnode，splitmix64 增强 FNV-1a——均匀性 P4 已验证）
- 权威归属：node 按节点键、服务聚合按 key、border 按 prefix，各自稳定路由。Remove 向全部配置分片提案清理引用；不能假设引用都与节点共址。
- 查询路由：`Resolve` 和 `NodesForKey` 读固定拥有者；`BorderFor` 取全局最长权威前缀，checked API 显式报告分片不可用。
- 每 shard = 独立 Raft 核心，默认是嵌入式单副本；网络宿主、持久跨片协调与线性读未实现。完整边界见 [DIRECTORY_SHARDS.md](DIRECTORY_SHARDS.md)。

| 验证 | 结果 |
|---|---|
| 读写同环 | 写路由 == 读路由，100% 命中（`s3_read_write_same_ring`） |
| 4 shard × 1 万条均衡 | 最大偏差 <15%（`s3_distribution_uniform`） |
| 4→8 shard 重建模型 | 当前测试重新注册同一批节点并比较路由变化；不证明完整记录迁移、在线扩容或持久恢复 |
| Remove 级联 | 全部组提交／应用后清理；部分提交、日志替换与错误回执有正式回归（`directory_shard_contract`） |

---

## 5. S4 · federation-lab（50 集群仿真 + 百万节点孪生）

### composegen 拓扑规划与折叠部署
- 50 集群 × 200 节点，折叠 4:1（每容器 4 逻辑节点）→ **2,500 容器**承载 1 万逻辑节点
- 模型：每集群1个hub，RR full-mesh组合数C(50,2)=1225；不表示这些会话已经建立。
- Mac 8 节点与 Linux 200 节点通过双向认证 TCP 直连。两轮独立部署均逐一写入并在全部 206 个目的工作节点读回，Linux 中心重启至再次完成全部读回用时 4.70 秒和 4.90 秒。 [两台物理主机的 208 节点 mTLS 路由与中心重启](review/independent-2026-10-08/physical-mtls-mesh-20261209/README.md)
- Linux 单机 50 × 32 通过 75,950 次独立读回和节点迁移。50 × 64 的两次运行分别遇到宿主 CPU 压力保护及中继连接丢失。 [50 集群逐步扩容与空闲后的业务回归](review/independent-2026-10-08/populated-mesh-20261209/README.md)
- 在 Linux 上，1,600 节点完成全部 75,950 次跨集群写入读回及迁移。3,200 节点建立 4,375 对连接，一轮在首行遇到 TCP 重置，另一轮完成首行 2,450 次读回后触发宿主压力保护。 [前缀传播、业务查找及中继断连的 Linux 复验](review/independent-2026-10-08/relay-view-and-prefix-lookup-20261209/README.md)
- 100 节点在同一 Linux 无网络容器中使用生产程序和修复后的驱动，容器任务配额为 3,500。共核对 1,275 对连接、2,450 次目的端读回、49 个退出后的健康对照、49 个重启方向和 49 次迁移后的读回。 3,200 节点建立 4,375 对连接。工作节点 fold-c21-n2 在首轮业务期间记录 10.122 秒心跳超时，中心 fold-c21-n0 在约 136 毫秒后向该节点写入时收到 BrokenPipe。宿主保护随后停止实验，首轮业务未完成。 [Linux 心跳断连、观察器回收及 Mac 磁盘维护](review/independent-2026-10-08/paired-heartbeat-and-observer-drain-20261209/README.md)
- 允许在宿主 32 个逻辑 CPU 上调度，两组 CPU 配额均为 22。生产程序在 3,200 节点建立 4,375 对连接，完成 1/63 行和 2,450 次独立读回。 宿主 CPU 压力触发保护，退出码 143。 容器共经历 1334 个 CPU 带宽周期，其中 246 个周期触发限流。 cgroup 记录的累计限流时长为 210.849 秒。 第二行写入报告中继连接丢失。 额外固定 22 个逻辑 CPU，分布于 22 个物理核心，两组 CPU 配额均为 22。生产程序在 3,200 节点建立 4,375 对连接，完成 10/63 行和 24,500 次独立读回。 宿主 CPU 压力触发保护，退出码 143。 容器共经历 1370 个 CPU 带宽周期，其中 97 个周期触发限流。 cgroup 记录的累计限流时长为 0.042 秒。 停止前日志中未出现业务异常。 [观察器心跳、节点线程调度与 CPU 亲和性对照](review/independent-2026-10-08/observer-inventory-and-peer-scheduling-20261209/README.md)
- 旧版本同配置采样。3,200 个生产节点建立 4,375 对会话，完整核对 14/63 行、34,300 次目的端读回。连续五次 CPU 压力采样高于 75%，保护退出 143，末次为 87.06%。 首行在 50 个中心采得 244 个用户态 CPU 样本，其中 31 个归于 routes_for_node，19 个归于 project_members，87 个仅能定位到 libc。 候选版本同配置采样。3,200 个生产节点建立 4,375 对会话，完整核对 11/63 行、26,950 次目的端读回。连续五次 CPU 压力采样高于 75%，保护退出 143，末次为 86.14%。 首行在 50 个中心采得 258 个用户态 CPU 样本，其中 16 个归于 routes_for_node，31 个归于 project_members，87 个仅能定位到 libc。 候选版本仅增加空闲窗口。3,200 个生产节点建立 4,375 对会话，完整核对 27/63 行、66,150 次目的端读回。连续五次 CPU 压力采样高于 75%，保护退出 143，末次为 87.92%。 首次写入前实际等待 25.001 秒，全程未启动 perf。 旧版本标准运行。3,200 个生产节点建立 4,375 对会话，完整核对 63/63 行、154,350 次目的端读回。2,450 个方向最后一次观察到路由的耗时为 3.528 秒，退出、重启、迁移及正常关闭均通过。 候选版本标准运行。3,200 个生产节点建立 4,375 对会话，完整核对 63/63 行、154,350 次目的端读回。2,450 个方向最后一次观察到路由的耗时为 3.450 秒，退出、重启、迁移及正常关闭均通过。 [折叠节点首轮 CPU 采样与路由前缀查找](review/independent-2026-10-08/folded-prefix-lookup-and-phase-profile-20261209/README.md)
- 同一生产程序在 Linux 单容器内启动 50 × 64 个节点，建立 4,375 对连接，完成 63/63 行、154,350 次目的端读回，以及退出、重启和迁移，容器退出码 0。 当前生产程序在业务前增加 25 秒空闲后完成 42/63 行、102,900 次读回。宿主 CPU 压力连续五次超过 75%，退出码 143。 [服务发现与规模验证](review/independent-2026-10-08/membership-discovery-query-20261209/README.md)
- 标准入口。50 × 64 个 Linux 节点建立 4,375 对连接，完成 63/63 行和 154,350 次目的端读回。退出、重启、迁移及正常关闭通过。 首行业务前空闲 25 秒。50 × 64 个 Linux 节点建立 4,375 对连接，完成 46/63 行和 112,700 次目的端读回。最后五次宿主 CPU PSI 均超过 75%，最后一次为 86.49%，保护退出 143。 [SWIM 全量纠正、3,200 节点及单分片百万条实测](review/independent-2026-10-08/swim-full-repair-and-resident-shard-20261209/README.md)
- 4 个集群各含 64 个节点，共使用 64 个容器，756 次逐目标读回通过。6 × 200 首次建立全部 1,209 对会话，宿主探针完成 3,330 / 5,970 次读回。[共享池空闲对照](review/independent-2026-10-08/linux-managed-core-idle-20261209/README.md) · [300 容器现场](review/independent-2026-10-08/linux-folded-300-connect-20261209/README.md)

- 6 × 200 在邻居门限 8,192 下完成 1,209 对物理会话和全量 5,970 次逐目标读回，实测后恢复原门限。[300 容器容量对照与读回](review/independent-2026-10-08/linux-folded-300-neighbours-20261209/README.md)

- Linux 实测 10 个集群，每个集群 200 个节点，共 500 个容器。完整连接集合与预期的 2,035 对物理会话一致。199 轮共 17,910 次跨集群写入均在目的节点读回新值，原资源保护门限下退出 0。50 集群和长稳仍待验收。[500 容器完整读回](review/independent-2026-10-08/linux-membership-maintenance-500-20261209/README.md)

- 上一版本的 500 个容器通过启动探活，记录 2,035 对物理会话和 13,770 / 17,910 次跨集群写入读回。宿主 CPU PSI 连续五个样本高于 75%，触发点为 85.32%，验收未完成。[500 容器候选实测](review/independent-2026-10-08/linux-folded-500-hostname-20261209/README.md)

- 四次独立部署每次通过 835 对会话、35,550 次新值写入读回。相同负载下，A 组容器 CPU 时间由 68.36 秒变为 59.86 秒，B 组由 59.74 秒变为 58.28 秒。[固定负载对照](review/independent-2026-10-08/linux-membership-200-container-comparison-20261209/README.md) · [CPU 采样](review/independent-2026-10-08/linux-200-container-node-profile-20261209/README.md)

- 10 个集群共 2,000 个节点，500 个容器全部健康，2,035 对物理 TCP 会话核对通过。完成 68 轮、6,120 次跨集群写入读回后，宿主 CPU 压力触发保护，17,910 次业务验收尚差 11,790 次。[500 容器早期实测](review/independent-2026-10-08/linux-folded-500-discovery-20261209/README.md) · [100 容器新旧 CPU 对照](review/independent-2026-10-08/linux-discovery-cpu-20261209/README.md)

- 500 个容器分批启动后全部健康，完整业务复验因宿主 CPU 压力中止。两种 TCP 会话误判已修复，64 容器和 201 进程的独立实测通过。[500 容器复验](review/independent-2026-10-08/linux-folded-500-resource-20261209/README.md) · [会话核验回归](review/independent-2026-10-08/linux-folded-socket-inventory-20261209/README.md)

- 10 × 200 单机试验启动了 500 个容器。宿主 CPU 等待压力持续偏高，操作员在会话核验和读回前中止。[500 容器现场](review/independent-2026-10-08/linux-folded-500-stop-20261209/README.md)
- 输出为结构化JSON（YAML 1.2子集）；环境字段为映射，CLI/库严格校验并报告错误。
  2026-11-12修正此前环境字段实际为字符串、参数静默忽略/除零及输出缺失问题。
  Linux 两集群验证了 mTLS 路由和子进程监督。50 个 hub 各带一个工作节点的进程实验已观察全部跨集群方向。单机网桥默认容量下的 50 容器探活曾在 TCP 阶段超时。提高邻居表容量后，50 × 2 两次冷启动和 50 × 5 均通过。恢复原门限后，2 × 200 部署也通过。[Linux 折叠部署复验](review/independent-2026-10-08/linux-folded-bridge-capacity-20261209/README.md) [逐方向回执](review/independent-2026-10-08/linux-hub-mesh-20261209/README.md) · [容器失败记录](review/independent-2026-10-08/compose-health-at-scale-20261209/README.md)
  3 × 200 的 150 个容器实测 600 对物理连接和 1,194 次跨集群写入读回。单异步工作线程模式在本次业务验证结束 15 秒后占 3.020 GiB cgroup 内存。全量部署还需为宿主运行时和峰值留出余量，并分散单网桥上的容器数量。[600 节点与线程资源采样](review/independent-2026-10-08/linux-folded-node-workers-20261209/README.md)
  分片清单在 Compose v5.1.4 下解析出 2,500 个服务和 11 个网桥。每个分段抽取两个容器，合计 80 个节点通过 115 对连接和 630 次跨集群写入读回。[跨段读回实测](review/independent-2026-10-08/linux-segmented-compose-20261209/README.md)
  详细合同及剩余交付见[FEDERATION_LAB](FEDERATION_LAB.md)。

### twin 数字孪生：有界批次与真实目录契约

旧实现把 `expected_of(addr)` 与再次调用自身的结果比较，端点 `tcp://10.{cluster}.{node%256}:7` 既非法又碰撞，`passed(0)` 还能通过。旧“零错误/双射/G5通过”的结论因此失效。

现有模型将全局节点编号加一映射到 10.0.0.0/8 内的合法 IPv4/7 端口，排除网络与广播地址。配置显式限制总节点数、分片数及realm，拒绝空规模、溢出和越界地址。固定golden样本、完整非整齐小空间去重与逆向映射分别检查结果。

每批最多512个被验节点，另外登记各自集群n0作为border。真实 `DirectoryShards` 的每个分片由单节点Raft选举后执行propose/commit/apply；查询结果与独立模型比较节点端点、border声明和border端点。批次结束后释放整个目录及其日志，至多1024个目录节点驻留。故障注入覆盖错误端点、缺失条目、错分片与错误border，验证不能把损坏状态判为成功。

`traverse_all` 遍历全部地址；`traverse_sampled(N)` 明确报告N/总规模，覆盖首尾并拒绝0或超范围N。每次检查必须满足 `visited == correct == expected > 0` 且unreachable/mismatch均为0。报告保留实际耗时和峰值目录节点数；`materialized_bytes=None` 表示未测分配器/RSS。删除硬编码零字节与200B/条“内存证明”，也不把按小样本外推耗时当性能验收。

2026-10-12分片修复改为稳定前缀归属和全局最长前缀，孪生改用checked查询；此前测量保留为历史结果，复验记录见[独立修复台账第七十二批](review/independent-2026-10-08/REVIEW_AND_REPAIR.md)。

2026-10-10实跑：全部1,000,000地址注册/查询均正确，0 unreachable/0 mismatch；debug模式耗时11,289ms，峰值目录节点513，macOS time报告峰值RSS8,355,840B（约7.97MiB）。这是一次分批本地工具进程测量；完整日志见`review/independent-2026-10-08/twin-million-after.txt`。

2026-10-12复验：新分片实现遍历1,000,000地址，correct=1,000,000、unreachable/mismatch=0，debug工具内计时17,815ms、峰值目录节点513；time进程墙钟19.07s、峰值RSS8,093,696B（约7.72MiB）。仅一次本地分批运行，不据此宣称吞吐优劣或G5通过。日志见`review/independent-2026-10-08/directory-twin-million.txt`。

这些检查覆盖本地目录实现，不包含网络连接、3/5副本容错、生产解析管线、跨进程恢复或百万条同时驻留。其中百万条同时驻留已有后续实测。Linux 单进程同时保留 1,000,000 条真实 DirectoryShards 节点记录，按相反顺序逐条核对端点和所属边界。最终轮满载 RSS 309.3 MiB，进程峰值 313.1 MiB。注入一个错误端点的对照准确失败。 [实验与回执](review/independent-2026-10-08/resident-directory-linux-20261209/README.md)

分批遍历的 CLI 示例见下方。

```sh
cargo run --locked -p federation-lab -- twin --clusters 4 --nodes 1000 --shards 8
cargo run --locked -p federation-lab -- twin --sample 10000
cargo test --locked -p federation-lab
```

---

## 6. 回归与工具链

- workspace 全绿（`cargo test --workspace`）：**876+ 通过 / 0 失败**
- clippy（`--workspace --all-targets`）：**0 warning**
- E1.15：`dump-vectors` 输出 vs P1 冻结 `docs/vectors/wire1.json` —— **diff 为空**（规模轴零 wire 变更）

CLI：
```
cargo run -p federation-lab -- composegen [--clusters N] [--fold K] [--out FILE]
cargo run -p federation-lab -- twin [--clusters N] [--nodes N] [--sample N]
```

---

## 7. 遗留与移交

| 项 | 状态 | 移交 |
|---|---|---|
| 50 集群 Docker 全量实测（收敛 ≤10s 实测行） | 201 进程覆盖一个满员集群和入口 hub。另有 100 进程覆盖 50 集群的 2,450 条方向。50 × 5 的 9,800 次和 2 × 200 的 398 次业务写入均由目标端读回 | 2,500 容器、10,000 节点的 G5 门槛仍待验收 |
| 百万节点全遍历实跑 | 本地百万地址分批全遍历已实跑（11.289s/零错误）；百万同时驻留已测，跨进程网络规模性能待验收 | 分开验收本地全遍历、百万驻留内存及真实网络故障 |
| digest/全量混跑窗口（滚动升级） | 握手 capabilities 预留位在（DEV_06 §7.1） | 1.0 发布周期滚动升级实测 |
| 缓存命中率 >99.9% 实测 | 观测器（`CacheStats`）就位 | 50 集群实测时采数归档 |
