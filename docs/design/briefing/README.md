# 耳机里的日报（每日信息简报播报）——产品设计

横跨三个仓库的功能：mushroom 博客（MushroomDAO/blog）供稿，Agent24 + Sin90 萃取偏好、筛选并提炼，AgentEar 合成并播放。

| 文件 | 内容 |
|---|---|
| `v1.html` | **当前版本**（2026-12-04），已按 jason 的拍板修订 |
| `v0-draft.html` | 初稿存档（2026-12-04），5 分钟版，保留作对照 |

两个文件都是自带样式的单页 HTML，直接用浏览器打开。线上同内容：claude.ai artifact「耳机里的日报」（仅作者可见）。

## 已拍板（jason 2026-12-04）

1. 偏好设置、规则、Routine 放 **Sin90**。
2. 早期**不做定制**：博客原样供稿；个性化靠用户在 Sin90 设置的萃取规则 + Agent24 本地默认模型，从当天 topics 重新提炼。
3. 每条新闻**一句话**，说重点，不啰嗦；总时长 **3 分钟以内**（初稿是 5 分钟）。
4. **提前合成**，触发时直接播。
5. 耳机触发：有没听过的新内容、距上次超过 3 小时、08:00–22:00。
6. 内容源只接 **mushroom 博客**（Agent Feed）。
7. 今日简报**先存 Sin90**，以后接入知识库，作为独立子库存储。

## 还没定

- 简报用哪个 TTS 引擎：Agent24 的默认模型（经 iDoris）是文本模型，iDoris §4.2 已排除承接语音，所以合成由 AgentEar 本地 TTS 做。v1 建议用现有 VoxCPM2，之后与 Kokoro-82M 盲听对比。
- 知识库子库的时间和归属（设计里排在 P4）。

## 桌面对接

Sin90 0.12.1 要求 Agent24 ≥ 0.7.15。以下路径均相对于 `/api/v1/sin90/briefings`。
POST 使用 JSON，请沿用 human 身份头 `x-sin90-actor-key`。日期统一为本地日历日 `YYYY-MM-DD`。

| 请求 | 参数 | 成功响应 |
|---|---|---|
| `POST /generate` | 空请求体、`{}` 或可选字段 `date`（默认本地今天）、`source`（仅 `mushroom`）、`general`（条目 ID 数组）。省略 `items` | 202，`{"date":"2026-12-28","status":"started"}`。同日已有任务时为 `running`，原任务参数保持不变 |
| `GET /progress?date=YYYY-MM-DD` | 推荐使用 202 中的日期。省略时查询最近启动的一次生成 | 200，`{"progress":{…}}`。没有对应记录时为 `{"progress":null}` |
| `POST /cancel` | 必填 `{"date":"2026-12-28"}` | 200，`{"date":"2026-12-28","status":"cancelled"}`。无在途任务时为 `not_running`，原终态不变 |
| `GET /today?date=YYYY-MM-DD` | 必填 `date` | 200，完整简报。没有已保存的简报时返回 404 和 `{"error":"no_briefing","date":"2026-12-28"}` |
| `POST /heard` | 必填 `date`，`ids` 为已听条目 ID 数组，默认空数组 | 200，更新后的完整简报。未知 ID 忽略 |

### 进度和结果

收到 `started` 或 `running` 后，轮询对应日期。断开连接不会停止后台生成。
`progress` 包含 `date`、`stage`、总耗时 `elapsed_ms`、当前阶段耗时 `stage_elapsed_ms`、
条目数 `total`（取稿完成前为 null）、`by_domain`（`{domain,count}` 数组）、
缺稿领域 `missing`（字符串数组）和 `error`（错误码或 null）。

| stage | error | 桌面操作 |
|---|---|---|
| `fetching`、`distilling` | null | 继续轮询，允许取消 |
| `done` | null | 停止轮询，读取同日 `/today` |
| `failed` | `feed_unavailable`、`model_unavailable`、`invalid_output` 或 `internal` | 停止轮询，提示取稿失败、模型不可用、模型输出无效或内部错误 |
| `cancelled` | `cancelled` | 停止轮询。用户取消或模块重启中断任务后，可重新生成 |

每个日期保留最近一次进度。取消与保存同时发生时，以先提交的操作为准。收到 `not_running` 后可再查一次进度。
失败和取消都保留上一次成功的简报。成功重新生成会覆盖同日内容并重置已听标记。

完整简报含 `date`、`opening`、`items`、`model`、`generated_at`、`reason`。
每条含 `id`、`sentence`、`title`、`url`、`heard` 和可选的 `domain`。
有内容时 `reason` 为 null。当天没有稿件为 `no_new_items`，筛选后无匹配为 `nothing_matched`，均视为成功。
传入 `general` 会按指定顺序使用原稿的 `one_liner`，跳过模型，`model` 为 `none`。

### 旧内核兼容

Agent24 的旧简报处理器将任意 2xx 记为完成并原样转发响应体，只在失败时读取 `error.code`。
因此传入 `items`（包括 `[]`）会同步等待，成功返回 200 和完整简报，模型失败返回 502。
此时 `date` 和 `source` 必填。每条必填 `id`、`title`、`url`，可选 `description`、`tags`、
`category`、`pub_date`、`one_liner`、`domain`、`confidence`（`verified` 或 `reported`）。
最多 50 条。显式 `items:null`、非法日期等返回 400，缺少 human 身份或权限不足返回 403。
同日已有任务时同步请求返回 409 `already_running`，被取消的同步请求返回 409 `cancelled`。
这些错误使用 `{"error":{"code":"…","message":"…"}}`。
