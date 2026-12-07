# 在 Linux 上运行有内存上限的 Wasm 应用

本目录的 Compose 服务运行启用了 Wasm 的 `parrot-app`。需要 Linux、Docker Compose v2 和 cgroup v2。以下命令从仓库根目录执行。

## 构建镜像

在与目标 Linux 架构和运行镜像 glibc 兼容的构建环境中执行。通用应用镜像使用仓库的 `target/release/parrot-app`，检查 ELF 架构后将它安装为 `/usr/local/bin/app`。

```sh
cargo build --locked --release --target-dir target -p parrot-app --features wasm --bin parrot-app
docker build -f deploy/images/gw-app.Dockerfile --build-arg BIN=parrot-app \
  --build-arg TRIPLE= -t parrot-wasm-host:local .
export PARROT_WASM_HOST_IMAGE=parrot-wasm-host:local
```

## 准备应用包

下面的示例使用仓库附带的 counter 组件。部署自己的组件时使用可信构建发布的 SHA-256。宿主以 UID/GID 65532 读取应用目录，`file:///` 使用容器内的绝对路径。

```sh
export PARROT_WASM_BUNDLE="$(mktemp -d)"
chmod 755 "$PARROT_WASM_BUNDLE"
install -m 644 crates/parrot-wasm/tests/fixtures/fixture-component.wasm "$PARROT_WASM_BUNDLE/counter.wasm"
cat > "$PARROT_WASM_BUNDLE/application.toml" <<'TOML'
name = "counter-app"
version = "1.0.0"
[[components]]
name = "counter"
engine = "parrot"
artifact = { Wasm = { digest = "6d3140b431d842807cb9e3e0ffe34d2e1e1138af946164f3cb350202ac00788e", uri = "file:///application/counter.wasm" } }
TOML
chmod 644 "$PARROT_WASM_BUNDLE/application.toml"
```

应用包只读挂载为 `/application`。可将宿主配置放在同目录的 `parrot.toml`。容器使用 Linux 宿主网络，默认监听 `127.0.0.1:19880`。改变 `PARROT_WASM_BIND` 对外服务时，应在部署包中配置 mTLS、可供服务账户读取的证书及相应对端身份，并核对 manifest 中优先级更高的网络配置。每次 guest 调用的 epoch 增量由 `PARROT_WASM_EPOCH_TICKS` 设置，默认为 1。

## 启动和恢复

```sh
docker compose -f deploy/wasm-host/compose.yaml up -d --wait
docker compose -f deploy/wasm-host/compose.yaml ps -a
docker compose -f deploy/wasm-host/compose.yaml logs --tail 100 wasm-host
```

就绪检查读取独立 tmpfs 中的启动回执，表示宿主已经装配应用并完成 START。持续业务可用性需要客户端实际发送请求。进程重启会重新实例化组件，内存中的计数器从初始值开始。

默认宿主内存上限为 512 MiB，内存加交换上限与之相同，可用交换额度为零。内核对同一 cgroup 中的 guest、GC、编译和宿主开销统一计费。意外退出触发最多三次重新启动。持续启动 OOM 时可查看退出原因，然后按实际容量调整预算并重新部署。

```sh
cid=$(docker compose -f deploy/wasm-host/compose.yaml ps -aq wasm-host)
docker inspect --format '{{.State.OOMKilled}} {{.State.ExitCode}} {{.RestartCount}}' "$cid"
export PARROT_WASM_HOST_MEMORY=768m
docker compose -f deploy/wasm-host/compose.yaml up -d --wait
docker compose -f deploy/wasm-host/compose.yaml down
```

回归程序 `verify.py` 使用独立 Compose 项目、随机回环端口和临时应用包。在 Linux 上向它传入镜像及以 `--features wasm` 编译的 `wasm_assembly` 测试可执行文件，即可复验正常请求、进程强杀后重启、6 MiB 启动 OOM，以及修正预算后的业务恢复。

在同一构建环境中运行以下命令。从 Cargo 输出的 `Executable` 行取本次生成的测试程序路径，传给 `--probe`。

```sh
cargo test --locked --release -p parrot-app --features wasm --test wasm_assembly --no-run
python3 deploy/wasm-host/verify.py --image parrot-wasm-host:local --probe "$PROBE_BINARY"
```

首次启动、重启和恢复分别记录原始 `probe_output`。每次都要求具名用例成功，并从实际应答读取计数器的两个值 0、7 和字节求和结果 32640。用以下命令可单独复验回执解析，包括缺失、重复和数值错误的回执。

```sh
python3 deploy/wasm-host/test_verify.py
python3 -O deploy/wasm-host/test_verify.py
```
