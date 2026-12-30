# Sin90

个人助理的领域 OS —— 方向（Direction）、节奏（Rhythm）、任务（Task）三层，跑在 [Agent24](https://github.com/iDoris-ai/Agent24) 上。

**同时是「怎么写一个 Agent24 领域 OS」的参考实现。** 另一个样例是 Cos72（社区 OS）。

---

## 现在能做什么，不能做什么

| | 状态 |
|---|---|
| 业务半边（HTTP 路由 + 自己的存储） | ✅ **现在就能写**，形状不会因 ME-3 改变 |
| 作为 `out_of_process_provider` 被 Agent24 装载 | ✅ **通道已通**（Agent24 ME-3 于 2026-09-20 整体收口，见 `docs/STATUS.md`） |
| 握手 / 回调通道（`initialize`、事件上报） | ✅ 已在 `src/adapter_agent24/` 自己实现；⚠️ 仍**没有 Rust SDK** |

**为什么业务半边现在就能写**：Agent24 的受约束代理是**透明转发** —— 内核把 `/api/v1/sin90/*` 原样代理给模块进程，模块只要在自己的命名空间下提供 HTTP 服务。这一层与握手层是两件事，握手怎么定，都不改你的 handler 长什么样。

**M0/M1/M2 已合入 main，下一刀是 M3（Routine & Rhythm）**。进度、验收标准见 [`docs/DESIGN-LIFEOS.md`](docs/DESIGN-LIFEOS.md)。

---

## 快速开始

```bash
cp -r . ~/my-domain-os && cd ~/my-domain-os
$EDITOR domain-os.yml     # 改 name / route_namespace / event_module / data_dir —— 四处必须一致
cargo test
```

写你自己的 OS：读 [`docs/DEVELOPMENT.md`](docs/DEVELOPMENT.md)，它按「现在能定的」和「握手细节」分开讲。

---

## 目录

```
domain-os.yml         清单 —— 模块身份的唯一来源
src/core/             领域模型：实体、状态机、纯函数
src/store/            自己的持久化（Sin90 不用内核记忆）
src/http/             业务半边：HTTP handler。★ 你主要改这里
src/adapter_agent24/  握手半边：initialize 握手 + 事件上报，已实现
docs/DESIGN-LIFEOS.md  ★ 设计裁决 + 里程碑拆解（M0 验收标准在这里）
docs/LIFEOS-DESIGN-INPUT.md  设计输入记录（构想全文，非决策）
docs/STATUS.md       今天能做什么/不能做什么，以及怎么自己核实
docs/DEVELOPMENT.md  开发建议
```

## 操作声明

从 0.13.0 起，`domain-os.yml` 的 `operations:` 列出 Sin90 经 Agent24 内核对外提供的全部 HTTP 操作（方法、路径、访问档位）。声明是关闭式的：表外的请求由内核直接回 404 `operation_not_declared`。档位：只读为 `read`；普通写入为 `write`；清空数据、恢复备份、导入、导出全部数据为 `confirm`，每次调用都要用户在场确认。

需要 Agent24 内核协议版本 ≥ 5；更旧的内核会以「内核版本太旧」拒绝加载。在 `src/http/mod.rs` 加路由时必须同时补声明，`tests/operations_declared.rs` 会逐条对照。

## 每日简报

Sin90 0.12.1 要求 Agent24 ≥ 0.7.15。桌面用 human 身份向
`POST /api/v1/sin90/briefings/generate` 提交 `{}` 或 `{"date":"2026-12-28"}`。
收到 202 后，用返回的日期轮询 `GET /api/v1/sin90/briefings/progress?date=YYYY-MM-DD`。
当 `progress.stage` 为 `done`，再读 `GET /api/v1/sin90/briefings/today?date=YYYY-MM-DD`。
遇到 `failed` 或 `cancelled` 停止轮询。「取消」按钮调用 `POST /api/v1/sin90/briefings/cancel`，请求体为 `{"date":"2026-12-28"}`。

[桌面对接说明](docs/design/briefing/README.md#桌面对接)列出字段、错误码及带 `items` 的同步兼容方式。

## 安装发布包

正式 Release 最终有 4 个平台的包，外加一份 `SHA256SUMS`。推送 `vX.Y.Z` tag 时 CI 只上传 Linux 包，校验和只覆盖这些文件；已签名公证的 macOS 包由维护者随后上传，并更新 `SHA256SUMS`：

| 包名 | 平台 |
|---|---|
| `sin90-<版本>-macos-arm64.tar.gz` | macOS（Apple Silicon） |
| `sin90-<版本>-macos-x64.tar.gz` | macOS（Intel） |
| `sin90-<版本>-linux-x64.tar.gz` | Linux（x86_64） |
| `sin90-<版本>-linux-arm64.tar.gz` | Linux（arm64） |

下载对应平台的包和 `SHA256SUMS`，然后：

```bash
shasum -a 256 -c SHA256SUMS               # 校验完整性（对 SHA256SUMS 里列出的全部包）
tar -xzf sin90-<版本>-<os>-<arch>.tar.gz  # 解包出 sin90-<版本>-<os>-<arch>/
agent24 os install sin90-<版本>-<os>-<arch>/
```

自己打包：`scripts/package.sh [--target <triple>]`，支持 4 个目标三元组
（`aarch64-apple-darwin` / `x86_64-apple-darwin` / `x86_64-unknown-linux-gnu`
/ `aarch64-unknown-linux-gnu`）；不传 `--target` 时自动探测本机平台。用
`cargo build --release --target <triple>`，产物落在 `dist/`，末尾自带 sha256
+ tar 内容 + 二进制架构三项自检。CI 侧见 `.github/workflows/release.yml`：
4 个目标各自在对应的原生 runner 上构建并自检（macOS 在 CI 里不签名，只作为
workflow artifact）。推送 `vX.Y.Z` 形式的 tag 时自动创建 Release，资产只有
Linux 包和只覆盖这些包的 `SHA256SUMS`；也可以用 `workflow_dispatch`
（`dry_run` 默认 `true`，只构建不发布）手动触发。

### 发版前：真实内核挂载测试

打 tag 之前，必须用真实的 `agent24d` 跑一遍 `tests/agent24_mount_blackbox.rs`。0.13.0 的单元测试全过，但模块在 Agent24 内核下启动不了，这条测试能挡住这类问题。

1. 构建调试版 Agent24 内核和 CLI。这里要的是调试版：测试安装的是本地构建、未签名的 sin90，发布版内核会拒绝它。在 Agent24 仓库的 `rust/` 目录下运行：

   ```bash
   cargo build -p agent24d -p agent24-cli
   cp target/debug/agent24d target/debug/agent24 <某个目录>/
   ```

   Agent24 的提交选和 `Cargo.toml` 里 `agent24-os-sdk` 相同、或比它更新的版本。
2. 在本仓库运行：

   ```bash
   SIN90_AGENT24D=<某个目录>/agent24d SIN90_AGENT24_CLI=<某个目录>/agent24 \
     cargo test --test agent24_mount_blackbox -- --ignored --test-threads=1 release_gate
   ```

   通过时输出 `release gate passed`。测试在临时目录里安装本次构建的 sin90，然后依次检查：内核挂载到 `mounted`；`GET /sin90/today` 返回 200；`POST /sin90/tasks` 返回 201，且任务出现在列表里；表外请求返回 404 `operation_not_declared`；日志里没有 `ManifestCheck`，模块也没有被停止重启（熔断）。失败时会打印内核日志里与 sin90 相关的部分。
3. 两个环境变量没有设置时，测试只打印 `skipped` 就返回，不会报错，所以要看到 `release gate passed` 才算跑过。去掉末尾的 `release_gate` 会连同本文件的其他真实挂载测试一起跑。

## 许可

Apache-2.0，与 Agent24 一致。数字公共物品：开源、免费、无许可。
