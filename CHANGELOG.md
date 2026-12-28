# 变更记录

## 0.12.1

**要求 Agent24 不低于 0.7.15。**

- 修复桌面生成简报时的 504。Agent24 统一限制模块转发的首字节等待时间为 10 秒、总时间为 30 秒。取稿和模型提炼可能耗时数分钟，原来的同步请求会超时并中断生成。现在省略 `items` 的 `POST /briefings/generate` 返回 202，后台继续执行，同一天的重复请求共用一次生成。
- `GET /briefings/progress` 支持按日期查询，完成后通过 `GET /briefings/today?date=YYYY-MM-DD` 读取。新增 `POST /briefings/cancel`。模块重启时未完成的任务标为 `cancelled`，不会续跑。
- 保留旧内核携带 `items` 的同步调用和完整简报响应。详见[桌面对接说明](docs/design/briefing/README.md#桌面对接)。
