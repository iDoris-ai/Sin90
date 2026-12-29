# 变更记录

## 0.13.1

**要求 Agent24 内核协议版本 ≥ 5。**

- 修复 0.13.0 在 Agent24 内核下无法启动。模块内嵌的 Agent24 SDK 仍是协议 4 的版本，启动时用它的清单解析器校验随包的 `domain-os.yml`，读不懂 `operations` 和 `min_daemon_protocol: 5`，握手前就退出（日志 `ManifestCheck(InvalidYaml { origin: "embedded" })`），连续 5 次后被内核停止重启。现在 SDK 改用带协议 5 的 Agent24 提交（`ab/ui` 6dd891de6）。Agent24 发布新的 SDK 标签后会换回标签。
- 业务接口、数据和操作声明没有变化。

## 0.13.0

**要求 Agent24 内核协议版本 ≥ 5（0.7.15 及更早的内核会以「内核版本太旧」拒绝加载）。**

- `domain-os.yml` 新增 `operations:`，按 Agent24 模块加载标准（COMPONENT-SPEC-v1 甲.6）声明全部 84 个对外 HTTP 操作：33 个 `read`、47 个 `write`、4 个 `confirm`（导出全部数据、导入、清空数据、恢复备份，每次调用都要在场确认）。声明是关闭式的，表外的请求由内核回 404 `operation_not_declared`。清单同时写 `min_daemon_protocol: 5`。
- 新增 `tests/operations_declared.rs`：把声明与 `src/http/mod.rs` 实际注册的路由逐条对照，并核对访问档位。加了路由忘了声明，测试会失败。
- 业务接口与数据没有变化。

## 0.12.1

**要求 Agent24 不低于 0.7.15。**

- 修复桌面生成简报时的 504。Agent24 统一限制模块转发的首字节等待时间为 10 秒、总时间为 30 秒。取稿和模型提炼可能耗时数分钟，原来的同步请求会超时并中断生成。现在省略 `items` 的 `POST /briefings/generate` 返回 202，后台继续执行，同一天的重复请求共用一次生成。
- `GET /briefings/progress` 支持按日期查询，完成后通过 `GET /briefings/today?date=YYYY-MM-DD` 读取。新增 `POST /briefings/cancel`。模块重启时未完成的任务标为 `cancelled`，不会续跑。
- 保留旧内核携带 `items` 的同步调用和完整简报响应。详见[桌面对接说明](docs/design/briefing/README.md#桌面对接)。
