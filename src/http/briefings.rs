//! 「耳机里的日报」路由 (issue #102, contract 取稿方式 A) — Sin90 不出站，
//! 条目由 Agent24 守护进程放进 `generate` 的请求体；Sin90 只做提炼和存储。
//!
//! - `POST /briefings/generate` — 校验请求体 → 一次
//!   [`crate::ai::briefing::distill`]（local_only 的引擎梯塌缩成唯一的
//!   `Model(Local)` 步）→ 覆盖写入当天简报 → 200 返回与 `today` 同形的对象。
//! - `GET /briefings/today?date=YYYY-MM-DD` — 读当天简报；没有 → 404
//!   `{"error":"no_briefing","date":"…"}`。
//! - `POST /briefings/heard` — 把若干条目标为已听（未知 id 忽略），返回更新后的对象。
//!
//! 空 `items` 不调模型：`reason` 为 `"no_new_items"`；模型返回但没有任何
//! 条目存活校验 → `"nothing_matched"`。模型不可用 / 输出不是合法 JSON →
//! 按现有 AI 路由的错误约定返回 502 错误信封，绝不回退成念摘要。
//!
//! 请求体可选新字段（博客 `get_daily_briefing`，老请求不变）：每个 item 可带
//! `one_liner` / `domain` / `confidence`（`verified`|`reported`，其他值 → 400），
//! 顶层可带 `general`（id 数组）。带 `general` 走不萃取模式：按 `general`
//! 顺序直接用各条 `one_liner`，不调模型，`model` 记 `"none"`；不带走模型萃取。
//!
//! 两种模式都过同一套上限（`ai::briefing::enforce_limits`）：world 条目每句
//! ≤30 字、最多 10 条，其他每句 ≤50 字、最多 10 条，总 ≤20 条、≤900 字。
//!
//! Actor 门：`generate`/`heard` 与现有直写路由同档，必须 human key
//! （`require_human`；automation key 收到同样的 403 拒绝）；`today` 是纯读，
//! 不设门（同 `GET /tasks`）。

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use crate::ai::briefing::{self, BriefingItemInput, Confidence, DistillError, DistillOutcome};
use crate::core;
use crate::store::{Briefing, BriefingItem};

use super::state::{HttpModelPort, Sin90State};
use super::{error_response, map_err, parse};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GenerateReq {
    date: String,
    source: String,
    #[serde(default)]
    items: Vec<ItemReq>,
    /// 通用播报的条目 id 顺序；带上它走不萃取模式（不调模型）。
    #[serde(default)]
    general: Option<Vec<String>>,
}

/// One feed item as it arrives on the wire. `id`/`title`/`url` 必填；
/// `description` 可空；`category`/`pub_date` 守护进程会带上但 Sin90 不用
/// （当天过滤由守护进程负责），原样接收、忽略。`one_liner`/`domain`/
/// `confidence` 是博客 `get_daily_briefing` 新增的可选字段。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ItemReq {
    id: String,
    title: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    // Accepted on the wire (the daemon sends them) but unused — Sin90 does
    // not day-filter; the underscore keeps them out of the dead-code lint.
    #[serde(default, rename = "category")]
    _category: Option<String>,
    #[serde(default, rename = "pub_date")]
    _pub_date: Option<String>,
    url: String,
    #[serde(default)]
    one_liner: Option<String>,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    confidence: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct TodayQuery {
    // Optional so a missing `date` reaches `bad_date` (v1 error envelope)
    // instead of axum's plain-text query rejection.
    date: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HeardReq {
    date: String,
    #[serde(default)]
    ids: Vec<String>,
}

fn no_briefing(date: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({"error": "no_briefing", "date": date})),
    )
        .into_response()
}

fn bad_date(date: &str) -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        "invalid_request",
        &format!("date must be YYYY-MM-DD, got {date:?}"),
    )
}

/// Build the storable/returnable [`Briefing`] for `date`.
fn assemble_briefing(
    date: &str,
    lines: Vec<briefing::BriefingLine>,
    inputs: &[BriefingItemInput],
    model: String,
    reason: Option<&'static str>,
) -> Briefing {
    let items: Vec<BriefingItem> = lines
        .into_iter()
        .map(|line| {
            let src = inputs
                .iter()
                .find(|i| i.id == line.id)
                .expect("select_lines only returns ids present in the request");
            BriefingItem {
                id: line.id,
                sentence: line.sentence,
                title: src.title.clone(),
                url: src.url.clone(),
                heard: false,
                domain: src.domain.clone(),
            }
        })
        .collect();
    let n = items.len();
    Briefing {
        date: date.to_string(),
        opening: briefing::opening_sentence(date, n)
            .expect("date was validated by validate_request"),
        items,
        model,
        generated_at: core::now_iso8601(),
        reason: reason.map(str::to_string),
    }
}

/// `POST /briefings/generate` — 生成并覆盖当天的简报（human key，与直写路由
/// 同档）。200 返回与 `today` 同形的对象；`items` 为空时 `reason` 是
/// `"no_new_items"`（不调模型）或 `"nothing_matched"`。带 `general` 走不萃取
/// 模式：按 `general` 顺序用各条 `one_liner`，不调模型，`model` 记 `"none"`。
/// 400：请求体非法（超 50 条、缺必填字段、date/source 不合法、confidence
/// 取值非法）。502：模型路径下模型不可用或输出无效。
pub async fn generate(
    State(state): State<Sin90State>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(r) = state.require_human(&headers) {
        return r;
    }
    let req: GenerateReq = match parse(&body, "briefing generate request") {
        Ok(b) => b,
        Err(r) => return r,
    };
    // `confidence` 只认 "verified" / "reported"，其他值 → 400。
    for it in &req.items {
        if let Some(c) = &it.confidence {
            if Confidence::parse(c).is_none() {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    &format!(
                        "item {} has invalid confidence {c:?}; expected \"verified\" or \"reported\"",
                        it.id
                    ),
                );
            }
        }
    }
    let inputs: Vec<BriefingItemInput> = req
        .items
        .iter()
        .map(|it| BriefingItemInput {
            id: it.id.clone(),
            title: it.title.clone(),
            description: it.description.clone(),
            tags: it.tags.clone(),
            url: it.url.clone(),
            one_liner: it.one_liner.clone(),
            domain: it.domain.clone(),
            confidence: it.confidence.as_deref().and_then(Confidence::parse),
        })
        .collect();
    if let Err(msg) = briefing::validate_request(&req.date, &req.source, &inputs) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", &msg);
    }
    let date = req.date.as_str();

    // 空请求不调模型 — 存一条 reason = no_new_items 的空简报。
    if inputs.is_empty() {
        let b = assemble_briefing(
            date,
            Vec::new(),
            &inputs,
            "none".to_string(),
            Some("no_new_items"),
        );
        if let Err(e) = state.store.save_briefing(&b).await {
            return map_err(e);
        }
        return Json(b).into_response();
    }

    // 不萃取模式：请求带 `general` → 按其顺序直接用各条 one_liner，
    // 不调模型（model 记 "none"），同样过 enforce_limits 上限。
    if let Some(general) = &req.general {
        let lines = briefing::general_lines(general, &inputs);
        let reason = if lines.is_empty() {
            Some("nothing_matched")
        } else {
            None
        };
        let b = assemble_briefing(date, lines, &inputs, "none".to_string(), reason);
        if let Err(e) = state.store.save_briefing(&b).await {
            return map_err(e);
        }
        return Json(b).into_response();
    }

    let Some(model) = state.model.clone().map(HttpModelPort) else {
        return error_response(
            StatusCode::BAD_GATEWAY,
            "model_unavailable",
            "no model port (standalone mode or models capability not granted)",
        );
    };
    match briefing::distill(&inputs, &model).await {
        Ok(DistillOutcome::Matched(d)) => {
            let model_name = d.model_id.unwrap_or_else(|| "local".to_string());
            let b = assemble_briefing(date, d.lines, &inputs, model_name, None);
            if let Err(e) = state.store.save_briefing(&b).await {
                return map_err(e);
            }
            Json(b).into_response()
        }
        Ok(DistillOutcome::NothingMatched) => {
            let b = assemble_briefing(
                date,
                Vec::new(),
                &inputs,
                "none".to_string(),
                Some("nothing_matched"),
            );
            if let Err(e) = state.store.save_briefing(&b).await {
                return map_err(e);
            }
            Json(b).into_response()
        }
        Err(DistillError::Model(f)) => {
            error_response(StatusCode::BAD_GATEWAY, "model_unavailable", f.kind_str())
        }
        Err(DistillError::BadOutput) => error_response(
            StatusCode::BAD_GATEWAY,
            "invalid_output",
            "model returned invalid JSON; refusing to fall back to raw summaries",
        ),
    }
}

/// `GET /briefings/today?date=YYYY-MM-DD` — `date` 必填（Sin90 不猜时区），
/// 缺失或格式非法 → 400；当天没有简报 → 404 `{"error":"no_briefing",…}`。
pub async fn today(State(state): State<Sin90State>, Query(q): Query<TodayQuery>) -> Response {
    let date = q.date.unwrap_or_default();
    if core::canonical_iso_date(&date).is_none() {
        return bad_date(&date);
    }
    match state.store.get_briefing(&date).await {
        Ok(Some(b)) => Json(b).into_response(),
        Ok(None) => no_briefing(&date),
        Err(e) => map_err(e),
    }
}

/// `POST /briefings/heard {"date", "ids"}` — 把这些条目标为已听，未知 id
/// 忽略；返回 200 + 更新后的简报对象（human key）。当天没有简报 → 404
/// `no_briefing`。
pub async fn heard(State(state): State<Sin90State>, headers: HeaderMap, body: Bytes) -> Response {
    if let Err(r) = state.require_human(&headers) {
        return r;
    }
    let req: HeardReq = match parse(&body, "briefing heard request") {
        Ok(b) => b,
        Err(r) => return r,
    };
    if core::canonical_iso_date(&req.date).is_none() {
        return bad_date(&req.date);
    }
    match state.store.mark_briefing_heard(&req.date, &req.ids).await {
        Ok(Some(b)) => Json(b).into_response(),
        Ok(None) => no_briefing(&req.date),
        Err(e) => map_err(e),
    }
}
