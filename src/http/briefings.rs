//! 「耳机里的日报」路由。省略 `items` 时经内核取稿，显式传入（含空数组）
//! 时直接沿用请求内的条目。
//!
//! - `GET /briefings/progress` — 最近一次生成的进度（仅内存）。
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
//! 与 `progress` 都不设门（同 `GET /tasks`）。

use std::sync::{Arc, Mutex};
use std::time::Instant;

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use crate::ai::briefing::{self, BriefingItemInput, Confidence, DistillError, DistillOutcome};
use crate::ai::briefing_feed;
use crate::core;
use crate::store::{Briefing, BriefingItem};

use super::state::{HttpModelPort, Sin90State};
use super::{error_response, map_err, parse};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GenerateReq {
    #[serde(default, deserialize_with = "present")]
    date: Option<String>,
    #[serde(default, deserialize_with = "present")]
    source: Option<String>,
    #[serde(default, deserialize_with = "present")]
    items: Option<Vec<ItemReq>>,
    /// 通用播报的条目 id 顺序；带上它走不萃取模式（不调模型）。
    #[serde(default)]
    general: Option<Vec<String>>,
}

// Only omission selects the default. In particular, `items: null` must
// remain a 400 and never trigger a network request.
fn present<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// One feed item as it arrives on the wire. `id`/`title`/`url` 必填；
/// `description` 可空；`category`/`pub_date` 守护进程会带上但 Sin90 不用
/// （博客已按日期分期），原样接收、忽略。`one_liner`/`domain`/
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

impl ItemReq {
    fn into_input(self) -> Result<BriefingItemInput, String> {
        let confidence = self.confidence.as_deref().and_then(Confidence::parse);
        if let (Some(c), None) = (&self.confidence, confidence) {
            return Err(format!(
                "item {} has invalid confidence {c:?}; expected \"verified\" or \"reported\"",
                self.id
            ));
        }
        Ok(BriefingItemInput {
            id: self.id,
            title: self.title,
            description: self.description,
            tags: self.tags,
            url: self.url,
            one_liner: self.one_liner,
            domain: self.domain,
            confidence,
        })
    }
}

/// Only the latest attempt is visible. An older request can still finish
/// after a new one starts, so each writer checks its generation.
#[derive(Clone, Default)]
pub(super) struct BriefingProgress(Arc<Mutex<Option<Progress>>>);

struct Progress {
    generation: u64,
    date: String,
    stage: &'static str,
    started: Instant,
    stage_started: Instant,
    total: Option<usize>,
    by_domain: Vec<(String, usize)>,
    missing: Vec<String>,
    error: Option<&'static str>,
}

struct Attempt<'a> {
    latest: &'a BriefingProgress,
    generation: u64,
}

impl BriefingProgress {
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Progress>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn begin(&self, date: &str) -> Attempt<'_> {
        let mut slot = self.lock();
        let generation = slot.as_ref().map_or(1, |p| p.generation.wrapping_add(1));
        let now = Instant::now();
        *slot = Some(Progress {
            generation,
            date: date.to_owned(),
            stage: "fetching",
            started: now,
            stage_started: now,
            total: None,
            by_domain: Vec::new(),
            missing: Vec::new(),
            error: None,
        });
        Attempt {
            latest: self,
            generation,
        }
    }
}

impl Attempt<'_> {
    fn update(&self, stage: &'static str, change: impl FnOnce(&mut Progress)) {
        let mut slot = self.latest.lock();
        if let Some(p) = slot
            .as_mut()
            .filter(|p| p.generation == self.generation && p.stage != "done" && p.stage != "failed")
        {
            p.stage = stage;
            p.stage_started = Instant::now();
            change(p);
        }
    }

    fn distilling(&self, items: &[BriefingItemInput], missing: Vec<String>) {
        self.update("distilling", |p| {
            p.total = Some(items.len());
            p.missing = missing;
            for item in items {
                let key = item
                    .domain
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("other");
                if let Some((_, count)) = p.by_domain.iter_mut().find(|(name, _)| name == key) {
                    *count += 1;
                } else {
                    p.by_domain.push((key.to_owned(), 1));
                }
            }
        });
    }

    fn failed(&self, code: &'static str) {
        self.update("failed", |p| p.error = Some(code));
    }
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        // A disconnected caller may cancel generate while fetching, distilling or saving.
        self.failed("cancelled");
    }
}

pub async fn progress(State(state): State<Sin90State>) -> Json<serde_json::Value> {
    let slot = state.briefing_progress.lock();
    let progress = slot.as_ref().map(|p| {
        let now = Instant::now();
        json!({
            "date": p.date,
            "stage": p.stage,
            "elapsed_ms": (now - p.started).as_millis(),
            "stage_elapsed_ms": (now - p.stage_started).as_millis(),
            "total": p.total,
            "by_domain": p.by_domain.iter().map(|(domain, count)| json!({
                "domain": domain,
                "count": count,
            })).collect::<Vec<_>>(),
            "missing": p.missing,
            "error": p.error,
        })
    });
    Json(json!({ "progress": progress }))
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
/// 取值非法）。502：取稿失败、模型不可用或输出无效。
pub async fn generate(
    State(state): State<Sin90State>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(r) = state.require_human(&headers) {
        return r;
    }
    let body = if body.is_empty() {
        Bytes::from_static(b"{}")
    } else {
        body
    };
    let req: GenerateReq = match parse(&body, "briefing generate request") {
        Ok(b) => b,
        Err(r) => return r,
    };
    // 保留旧请求的必填字段。自行取稿时，省略日期取本地今天。
    if req.items.is_some() && (req.date.is_none() || req.source.is_none()) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "date and source are required with items",
        );
    }
    let date = req
        .date
        .unwrap_or_else(|| jiff::Zoned::now().date().to_string());
    let date = date.as_str();
    let source = req.source.as_deref().unwrap_or("mushroom");
    if let Err(msg) = briefing::validate_request(date, source, &[]) {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", &msg);
    }

    let attempt = state.briefing_progress.begin(date);
    let (inputs, missing) = if let Some(items) = req.items {
        let inputs = items
            .into_iter()
            .map(ItemReq::into_input)
            .collect::<Result<Vec<_>, _>>();
        match inputs {
            Ok(inputs) => (inputs, Vec::new()),
            Err(msg) => {
                attempt.failed("invalid_request");
                return error_response(StatusCode::BAD_REQUEST, "invalid_request", &msg);
            }
        }
    } else {
        let result = match state.net.as_deref() {
            Some(net) => briefing_feed::fetch_items(net, date).await,
            None => {
                Err("no network client (standalone mode or net capability not granted)".to_owned())
            }
        };
        match result {
            Ok(issue) => (issue.items, issue.missing),
            Err(msg) => {
                attempt.failed("feed_unavailable");
                return error_response(StatusCode::BAD_GATEWAY, "feed_unavailable", &msg);
            }
        }
    };
    if let Err(msg) = briefing::validate_request(date, source, &inputs) {
        attempt.failed("invalid_request");
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", &msg);
    }
    attempt.distilling(&inputs, missing);

    // 空请求不调模型 — 存一条 reason = no_new_items 的空简报。
    if inputs.is_empty() {
        let b = assemble_briefing(
            date,
            Vec::new(),
            &inputs,
            "none".to_string(),
            Some("no_new_items"),
        );
        return save(&state, &attempt, b).await;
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
        return save(&state, &attempt, b).await;
    }

    let Some(model) = state.model.clone().map(HttpModelPort) else {
        attempt.failed("model_unavailable");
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
            save(&state, &attempt, b).await
        }
        Ok(DistillOutcome::NothingMatched) => {
            let b = assemble_briefing(
                date,
                Vec::new(),
                &inputs,
                "none".to_string(),
                Some("nothing_matched"),
            );
            save(&state, &attempt, b).await
        }
        Err(DistillError::Model(f)) => {
            attempt.failed("model_unavailable");
            error_response(StatusCode::BAD_GATEWAY, "model_unavailable", f.kind_str())
        }
        Err(DistillError::BadOutput) => {
            attempt.failed("invalid_output");
            error_response(
                StatusCode::BAD_GATEWAY,
                "invalid_output",
                "model returned invalid JSON; refusing to fall back to raw summaries",
            )
        }
    }
}

async fn save(state: &Sin90State, attempt: &Attempt<'_>, b: Briefing) -> Response {
    if let Err(e) = state.store.save_briefing(&b).await {
        attempt.failed("internal");
        return map_err(e);
    }
    attempt.update("done", |_| {});
    Json(b).into_response()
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
