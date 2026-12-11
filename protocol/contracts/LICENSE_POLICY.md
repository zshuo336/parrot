# 许可证范围与分发规则

项目自有代码、测试、示例、脚本和文档统一使用 SPDX 标识
`AGPL-3.0-only`，仅 GNU Affero General Public License 第 3 版。
项目不授予自动选择后续版本或替换为 MIT/Apache 的许可。
根目录 `LICENSE` 是标准协议全文；文档仓库独立副本为 `LICENSE.md`。
协议全文末尾的通用使用示例不改变本项目明确指定的 `only` 版本选择。

## 分发

- 每个自有 Rust package 明确声明 `license = "AGPL-3.0-only"`，
  `license-file` 指向根协议，Cargo 打包时携带该文件。
  独立 fixture、POC 和 benchmark package 也适用。
- JVM 网关和组件 JAR 在 `META-INF/LICENSE` 中携带项目协议全文。Websearch
  的依赖解析 POM 仅解析依赖。组件自有协议与所打包第三方依赖的声明分别保留。
- Python 使用 PEP 639 许可证表达式与 `license-files`，源码包和 wheel
  包含协议全文；构建后端版本范围保留 Python 3.9 支持。
- TypeScript 的 package 与 lockfile 根包声明同一标识，npm 包包含 `LICENSE`。
- JVM POM 声明同一标识，两个 jar 项目通过资源配置携带 `META-INF/LICENSE`。
- 节点、应用、Erlang、JVM 和 Ray 运行时镜像在 `/usr/share/doc/parrot/LICENSE`
  携带 Parrot 的协议全文，OCI 标签 `org.opencontainers.image.licenses` 标为
  `AGPL-3.0-only`。镜像内第三方组件遵循其各自的协议。
- 发布二进制、镜像及网络服务仍须按协议满足适用的源码和通知义务。
  元数据检查不能证明对应源码供应、最终镜像、网络服务告知或完整发行合规。

## 第三方与历史记录

`vendor/tokio` 保留 MIT；`vendor/flume` 保留 MIT OR Apache-2.0；
`vendor/rumqttc` 保留 Apache-2.0；C++ 测试依赖
`interop/cpp-lite/test_vendor/nlohmann` 保留 MIT。
第三方代码及其本地补丁的原始声明、版权通知、来源和协议文本保持完整。
其它依赖也保留各自许可证，不能把自有项目声明套用到第三方。
冻结输入可以包含 `node_modules` 下的已安装依赖；这些目录中的包清单不按
自有包声明检查，但完整输入校验仍固定其每个文件，依赖被篡改仍须拒绝。
只有完整路径分量 `node_modules` 表示安装目录，自有包名包含该字符串不豁免。

`docs/review` 下不可变候选、旧输入清单、失败报告和历史评审记录不回写。
其中描述旧版本的 MIT 字段不代表当前版本声明；新候选须重新绑定输入与证据。
先前已授予的许可不通过本次元数据修正撤销。

## 检查

运行 `python3.11 scripts/check_licenses.py`，检查实际 Git 选中的自有各语言
manifest、协议全文副本和第三方原始协议摘要。新增自有 package 自动纳入检查。
冻结导出目录使用 `--root <source> --manifest <manifest.json>`，同时核对完整输入。
门禁拒绝缺失、MIT 回退、`or-later`、双许可、错误分发文件和第三方协议篡改。

本门禁只是 T27-01 的许可证一致性子项，不是完整依赖兼容性、SBOM、漏洞、
vendor 来源或真实 CI 验收；这些要求仍须分别保留证据。
