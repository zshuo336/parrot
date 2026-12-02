# LiveKit 轨道订阅组件

把 `track/` 作为 Parrot Python 网关的 PyModule 制品部署，模块名为 `subscription`。每个组件实例负责一个房间里一条已发布轨道与一名观众之间的订阅。部署配置是包含 `room`、`publisher`、`track_sid`、`subscriber` 四个字符串的 UTF-8 JSON。组件宿主从环境取得 `LIVEKIT_URL`、`LIVEKIT_API_KEY` 和 `LIVEKIT_API_SECRET`。这些凭据仅供受信任的专用网关及其任务使用。生产 RoomService 应使用 TLS；宿主应限制部署与 ASK 的调用权限。

向部署返回的 Actor 路径发送 `bin:livekit/SetSubscribed`。单字节 `01` 请求订阅，`00` 请求取消。订阅前校验服务端的观众权限。两种操作均查询发布者当前的轨道，绑定 SID 已撤回时返回 `track-unavailable`。正常回复类型为 `bin:livekit/SubscriptionResult`，载荷为 `accepted`、`denied` 或 `track-unavailable`。RoomService 查询或更新失败、超时或无效请求通过 Wire 错误返回。查询与更新是两次请求，更新只携带绑定 SID。`accepted` 表示 RoomService 接受设置，播放由接收客户端观测。超时后需要核实实际状态。同名参与者重连沿用身份，重新发布后应使用新 SID 和独立的 Actor 路径，避免旧调用者访问新绑定。

## 实际媒体回归

使用独立的 Linux 网络命名空间，主机名应能解析到可用于 ICE 的接口，7880、7881 和 7882 端口应空闲。安装项目的 Ray 网关依赖、上列 Python 依赖和 LiveKit Server 1.13.11 的官方 Linux 程序。从仓库根目录运行：

```sh
python3 -m pip install -e './interop/python[ray]' -r apps/livekit/requirements.txt
make test-livekit-media LIVEKIT_SERVER=/path/to/livekit-server
```

测试启动私有 SFU 和 Parrot Ray 网关，用 admin-v2 部署并停止组件。独立的观众 RTC 会话关闭自动订阅，通过发布与撤回事件识别 SID。同名重发后测试向仍在运行的旧 Actor 请求订阅和取消，再向新轨道发送画面并检查接收端像素。启动日志、两代 SID、像素和撤权回执保存在命令打印的目录。

## 通过 Receptionist 发现轨道

在相同的 Linux 环境运行以下命令。它会编译目录程序，启动独立的发布节点和查询节点，检查房间级发现、按 SID 接收当前快照、实际播放、注销和旧地址失效。

```sh
make test-livekit-discovery LIVEKIT_SERVER=/path/to/livekit-server
```

使用已运行的 LiveKit 和专用 Ray 网关时，将其 RoomService 凭据设置在桥接器和网关环境中，让网关能读取本机的 `apps/livekit/track`。以下命令跟踪单个房间里一名发布者的所有轨道，订阅操作绑定到指定观众。

```sh
make build-livekit-directory
PYTHONPATH=interop/python python3 apps/livekit/track_bridge.py \
  --room "$ROOM" --publisher "$PUBLISHER" --subscriber "$VIEWER" \
  --gateway-port "$RAY_PORT" --directory target/debug/livekit-directory
```

把输出的 `TRACK_DIRECTORY_PORT` 传给独立消费者。命令逐行输出注册与注销事件，每个事件含可发送 Wire ASK 的完整 Parrot URI。传入可选的最后一个参数 `TRACK_SID` 可精确订阅一条轨道。

```sh
target/debug/livekit-directory watch "$ROOM" "$TRACK_DIRECTORY_PORT"
```

桥接器每轮完成后等待半秒再读取 RoomService；短于两次观测间隔的发布可能未被看到。目录进程检查独立生成的 Actor 路径，向控制器确认预留后在 Ray 部署组件，收到成功回执才登记房间级与 SID 级服务。SID 消失后先撤回路由与注册，再停止组件。普通标识保留 `media/track/{room}/{sid}` 拼写，含路径分隔符、非法字符或以 `~` 开头的标识编码为 `~` 加 UTF-8 十六进制。

控制器被强杀后，目录进程通过控制管道 EOF 回收自己的 Ray 组件。目录进程单独异常退出时，控制器按已获预留的路径尝试补偿停止，并返回错误。重新启动桥接器会为仍在房间里的轨道部署新地址。可在同一 Linux 环境运行 `make test-livekit-recovery LIVEKIT_SERVER=/path/to/livekit-server` 检查两种强杀、已占用路径、独立组件和恢复播放。

目录通过直连向支持 admin-v2 命令 21 的 Ray 网关申请随连接回收的部署。网关观察到该连接关闭后，跳过尚未开始的部署，并回收该连接已启动的组件。两个控制进程在部署回执送达前同时退出也适用。普通 Deploy 继续由网关持有。使用匹配版本的目录和网关，运行 `make test-livekit-owner-loss LIVEKIT_SERVER=/path/to/livekit-server` 可验证旧路径失效及同一 SID 恢复播放。

已运行的桥接器每轮向 Ray 查询轨道组件状态。物理连接丢失时撤回路由并保留已承担的清理责任。网关在同一地址恢复后，目录核对网关状态，取得旧组件的停止或不存在回执，再为仍活跃的 SID 部署新路径。外部停止单个轨道组件也会触发此流程。观众应监听注销和新增事件，并向新路径重新请求订阅。运行 `make test-livekit-gateway-restart LIVEKIT_SERVER=/path/to/livekit-server` 可在保留发布和观看会话的条件下验证两类恢复。

桥接器通过 RoomService 读取参与者，并在读取前后核对房间 SID。应用的 `livekit-room-host` 按房间 SID 创建 Thread Actor，由它按参与者 SID 创建、调用及停止 Actix Actor，再将发布者的轨道清单返回给桥接器。参与者离开时停止对应实例。删房或同名换代时先停止旧房间，检查两个引擎的活跃 Actor 数，再接纳新一代。`make build-livekit-directory` 会生成目录与房间宿主两个程序。桥接器默认从目录程序所在位置寻找宿主，也可显式传入 `--room-host`。本机管道每次接收的 UTF-8 房间快照上限为 1 MiB。

运行 `make test-livekit-room-reopen LIVEKIT_SERVER=/path/to/livekit-server` 验证删房前后同一观察者收到注册和注销、房间与参与者实例退休，以及同名新房间的实际播放。`make test-livekit-recovery` 还覆盖单独强杀房间宿主后的组件清理。

每代房间有一个独立的 Actix Policy Actor。受管轨道通过 Parrot Wire 查询它，同时读取 SFU 的实时观众权限与发布轨道。策略根据当前观众 SID、轨道 SID 和 F8 RouteAcl 决定是否允许订阅。策略拒绝返回 `denied`，策略无响应或回执无效时调用返回错误。取消订阅仍可独立执行。手工部署的四字段轨道组件沿用 RoomService 权限模型。

桥接器的 `--subscription-policy FILE` 参数从宿主加载配置。以下示例允许来自 `media/cn-1` 的已配置观众订阅 `quant/eu-1` 中 meeting 房间的轨道。

```json
{
  "source_realm": "media/cn-1",
  "target_realm": "quant/eu-1",
  "acl": {"routes": {"parrot://quant/eu-1/media/track/meeting": ["media/cn-1"]}}
}
```

省略文件时两个域均为 `local`。策略在桥接器启动时读取，变更文件后需要重启。本地目录和 Ray 网关使用回环 TCP，部署在同一受信任网络命名空间。运行 `make test-livekit-policy LIVEKIT_SERVER=/path/to/livekit-server` 可核对跨域默认拒绝、显式授权播放、策略暂停和 SFU 撤权。

## 通过 mTLS 发起订阅

在上述桥接命令中同时指定 `--subscription-policy POLICY.json --federation-config ROOM.toml`。桥接器输出第二个端口 `TRACK_FEDERATION_PORT`。外部客户端只需要轨道 SID。房间入口先核对证书节点身份，再将请求送到此桥接器绑定的房间、观众和轨道。每个桥接器将获准节点绑定到部署者配置的同一 `source_realm`。

各节点使用标准 Parrot TCP mTLS 配置，`remote.node.node_id` 与该节点独立证书的身份一致。设置 `remote.node.bind`，提供 `remote.security` 中的 `mode = "mtls"`、`cert_path`、`key_path` 和 `ca_path`。房间和两个中继在 `[remote.security.actor_acl]` 中配置精确路径 `"/user/livekit-subscription"` 对应的客户端节点 ID 列表。第二个中继和房间入口分别在 `remote.security.actor_relays` 中列入有权转述来源身份的上一跳。

```sh
# 在第二个中继连接房间，记下输出的监听端口
livekit-directory relay second.toml room.test "$ROOM_ADDRESS"
# 在第一个中继连接第二个中继
livekit-directory relay first.toml second.test "$SECOND_ADDRESS"
# 客户端连接第一个中继，最后一个参数控制订阅或取消
livekit-directory subscribe viewer.toml first.test "$FIRST_ADDRESS" "$TRACK_SID" true
```

地址采用 `IP:PORT`。中继退出时输出实际转发的 ASK 数量。Linux 回归需要 OpenSSL、LiveKit Server 与本页列出的 Python 依赖。运行 `make test-livekit-federation LIVEKIT_SERVER=/path/to/livekit-server` 验证两种证书对同一 SID 的授权结果、视频解码、取消和撤回。

Linux Docker 主机还可验证信令与媒体的实际网络路径。测试镜像需要 Python 3.11+、项目的 Ray 网关与 LiveKit Python 依赖、LiveKit Server 1.13.11、OpenSSL、tcpdump 和 nsenter。将与镜像架构兼容的 `livekit-directory` 和 `livekit-room-host` 放在同一目录。wc-pc 上的复跑命令如下。

```sh
make test-livekit-network-paths LIVEKIT_PATH_IMAGE=parrot-livekit-paths:20261203 \
  LIVEKIT_BIN_DIR=/data/labs/parrot-livekit-paths-20261203/bin
```

入口自动创建四个内部 Docker 网络以及六个网络命名空间。测试进程使用 `SYS_ADMIN` 切换到本批命名空间，tcpdump 只记录测试地址间的 IPv4 流量并排除 RoomService 端口。输出目录保留可用 Wireshark 打开的六份 PCAP 和配套的 `result.json`，记录三跳 TLS 数据、视频 SSRC、两端各自的包数以及停中继后的画面。结束后回收本批容器与网络。

## AI 视频采样

旁挂 worker 使用 Python 3.11+，一次跟踪一个房间、发布者和视频 SID。部署接收 `bin:livekit/Rgb2x2` 的组件后，用独立 RTC 身份启动 worker。环境变量 `LIVEKIT_URL` 指向 SFU，`LIVEKIT_AI_TOKEN` 是具有该房间加入和订阅权限的参与者令牌。将桥接器的 `--subscriber` 设为该身份，在收到 worker 的 ready 回执后通过轨道 Actor 申请订阅。

```sh
PYTHONPATH=interop/python python3 apps/livekit/ai_worker.py \
  --room "$ROOM" --publisher "$PUBLISHER" --track-sid "$TRACK_SID" \
  --gateway-port "$RAY_PORT" --target /user/analysis --fps 5
```

worker 关闭自动订阅，按单调时钟限速，解码缓冲最多保留一帧。每条 Wire TELL 的 UTF-8 JSON 包含 `room`、`sid`、RTC 帧的 `timestamp_us`、原始 `width` 和 `height`，以及 `rgb` 中的 12 个字节值。RGB 张量按从上至下、从左至右的顺序取四个象限的中心像素。支持 1 至 10 fps，默认 5 fps，实际频率受源视频及处理速度限制。普通 TELL 不提供送达回执。撤回、取消订阅、发布者离开或房间断开会结束此次观察，新的 SID 需要新的 worker。

运行 `make test-livekit-ai LIVEKIT_SERVER=/path/to/livekit-server`，用真实目标 Actor 的收件时间核对滑动一秒窗口，验证实际张量跟随发布者的画面变化。
