# LiveKit 轨道订阅组件

把 `track/` 作为 Parrot Python 网关的 PyModule 制品部署，模块名为 `subscription`。每个组件实例负责一个房间里一条已发布轨道与一名观众之间的订阅。部署配置是包含 `room`、`publisher`、`track_sid`、`subscriber` 四个字符串的 UTF-8 JSON。组件宿主从环境取得 `LIVEKIT_URL`、`LIVEKIT_API_KEY` 和 `LIVEKIT_API_SECRET`。这些凭据仅供受信任的专用网关及其任务使用。生产 RoomService 应使用 TLS；宿主应限制部署与 ASK 的调用权限。

向部署返回的 Actor 路径发送 `bin:livekit/SetSubscribed`。单字节 `01` 请求订阅，`00` 请求取消。订阅前校验服务端的观众权限。两种操作均查询发布者当前的轨道，绑定 SID 已撤回时返回 `track-unavailable`。正常回复类型为 `bin:livekit/SubscriptionResult`，载荷为 `accepted`、`denied` 或 `track-unavailable`。RoomService 查询或更新失败、超时或无效请求通过 Wire 错误返回。查询与更新是两次请求，更新只携带绑定 SID。`accepted` 表示 RoomService 接受设置，播放由接收客户端观测。超时后需要核实实际状态。同名参与者重连沿用身份，重新发布后应使用新 SID 和独立的 Actor 路径，避免旧调用者访问新绑定。

## 实际媒体回归

使用独立的 Linux 网络命名空间，主机名应能解析到可用于 ICE 的接口，7880、7881 和 7882 端口应空闲。安装项目的 Ray 网关依赖、上列 Python 依赖和 LiveKit Server 1.13.11 的官方 Linux 程序。从仓库根目录运行：

```sh
python3 -m pip install -e './interop/python[ray]' -r apps/livekit/requirements.txt
make test-livekit-media LIVEKIT_SERVER=/path/to/livekit-server
```

测试启动私有 SFU 和 Parrot Ray 网关，用 admin-v2 部署并停止组件。独立的观众 RTC 会话关闭自动订阅，通过发布与撤回事件识别 SID。同名重发后测试向仍在运行的旧 Actor 请求订阅和取消，再向新轨道发送画面并检查接收端像素。启动日志、两代 SID、像素和撤权回执保存在命令打印的目录。当前用例覆盖一台机器内的 WebRTC 和 Actor 控制。跨集群路由、房间监督树、Receptionist 自动发现和 AI 降采样另行验收。
