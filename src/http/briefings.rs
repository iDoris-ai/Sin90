//! 每日简报。省略 items 时先登记任务并返回 202，取稿与模型调用在后台执行。
//! 显式传入 items（含空数组）的旧内核需要同步的 200 简报或错误信封。
//! progress 可按日期查询，done 后用 today 读取。cancel 终止该日期的生成。
//! generate、cancel、heard 要求 human key，progress 和 today 为纯读。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::oneshot;

use crate::ai::briefing::{self, BriefingItemInput, Confidence, DistillError, DistillOutcome};
use crate::ai::briefing_feed;
use crate::core;
use crate::store::briefings::DomainCount;
use crate::store::{Briefing, BriefingItem, Sin90Store};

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

/// SQLite owns admission and publication. These senders only wake workers
/// so a cancellation also drops any pending kernel RPC promptly.
#[derive(Clone, Default)]
pub(super) struct BriefingCancellations(Arc<Mutex<HashMap<String, oneshot::Sender<()>>>>);

impl BriefingCancellations {
    fn remove(&self, id: &str) -> Option<oneshot::Sender<()>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).remove(id)
    }
}

struct Attempt {
    id: String,
    store: Sin90Store,
    cancellations: BriefingCancellations,
    finished: bool,
}

impl Attempt {
    fn register(state: &Sin90State) -> (Self, oneshot::Receiver<()>) {
        let id = core::ulid();
        let (tx, rx) = oneshot::channel();
        let cancellations = state.briefing_cancellations.clone();
        cancellations
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id.clone(), tx);
        (
            Self {
                id,
                store: state.store.clone(),
                cancellations,
                finished: false,
            },
            rx,
        )
    }

    fn finish(mut self) {
        self.finished = true;
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        self.cancellations.remove(&self.id);
        // A synchronous caller may disconnect, or a worker may unwind.
        // Startup also handles an interrupted runtime or process.
        if !self.finished {
            let store = self.store.clone();
            let id = self.id.clone();
            tokio::spawn(async move {
                let _ = store.cancel_briefing(None, Some(&id)).await;
            });
        }
    }
}

pub async fn progress(State(state): State<Sin90State>, Query(q): Query<TodayQuery>) -> Response {
    if let Some(date) = &q.date {
        if core::canonical_iso_date(date).is_none() {
            return bad_date(date);
        }
    }
    match state.store.briefing_progress(q.date.as_deref()).await {
        Ok(progress) => Json(json!({ "progress": progress })).into_response(),
        Err(e) => map_err(e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelReq {
    date: String,
}

pub async fn cancel(State(state): State<Sin90State>, headers: HeaderMap, body: Bytes) -> Response {
    if let Err(r) = state.require_human(&headers) {
        return r;
    }
    let req: CancelReq = match parse(&body, "briefing cancel request") {
        Ok(req) => req,
        Err(r) => return r,
    };
    if core::canonical_iso_date(&req.date).is_none() {
        return bad_date(&req.date);
    }
    let status = match state.store.cancel_briefing(Some(&req.date), None).await {
        Ok(Some(id)) => {
            if let Some(tx) = state.briefing_cancellations.remove(&id) {
                let _ = tx.send(());
            }
            "cancelled"
        }
        Ok(None) => "not_running",
        Err(e) => return map_err(e),
    };
    Json(json!({"date": req.date, "status": status})).into_response()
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

/// The legacy kernel treats every 2xx as done and forwards the body verbatim.
/// Only callers omitting items can accept a 202 acknowledgement.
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
    let source = req.source.as_deref().unwrap_or("mushroom");
    let inputs = match req
        .items
        .map(|items| {
            items
                .into_iter()
                .map(ItemReq::into_input)
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()
    {
        Ok(inputs) => inputs,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, "invalid_request", &msg),
    };
    if let Err(msg) =
        briefing::validate_request(&date, source, inputs.as_deref().unwrap_or_default())
    {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request", &msg);
    }

    let (attempt, cancelled) = Attempt::register(&state);
    match state.store.begin_briefing(&date, &attempt.id).await {
        Err(e) => return map_err(e),
        Ok(false) => {
            attempt.finish();
            if inputs.is_some() {
                return error_response(
                    StatusCode::CONFLICT,
                    "already_running",
                    "briefing already running for this date",
                );
            }
            return accepted(&date, "running");
        }
        Ok(true) => {}
    }

    let acknowledgement = inputs.is_none().then(|| accepted(&date, "started"));
    let job = async move {
        let result = tokio::select! {
            biased;
            _ = cancelled => Err(GenerateError::cancelled()),
            result = produce(&state, &attempt.id, &date, inputs, req.general) => result,
        };
        if let Err(error) = &result {
            // A committed cancellation is already terminal and cannot be overwritten.
            state.store.fail_briefing(&attempt.id, error.code).await?;
        }
        attempt.finish();
        result
    };
    if let Some(response) = acknowledgement {
        tokio::spawn(job);
        return response;
    }
    match job.await {
        Ok(b) => Json(b).into_response(),
        Err(e) => error_response(e.status, e.code, &e.message),
    }
}

fn accepted(date: &str, status: &str) -> Response {
    (
        StatusCode::ACCEPTED,
        Json(json!({"date": date, "status": status})),
    )
        .into_response()
}

struct GenerateError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl GenerateError {
    fn upstream(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_GATEWAY,
            code,
            message: message.into(),
        }
    }

    fn cancelled() -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code: "cancelled",
            message: "briefing cancelled".into(),
        }
    }
}

impl From<crate::store::StoreError> for GenerateError {
    fn from(_: crate::store::StoreError) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: "internal",
            message: "store error".into(),
        }
    }
}

fn domain_counts(items: &[BriefingItemInput]) -> Vec<DomainCount> {
    let mut counts: Vec<DomainCount> = Vec::new();
    for item in items {
        let domain = item
            .domain
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("other");
        if let Some(entry) = counts.iter_mut().find(|entry| entry.domain == domain) {
            entry.count += 1;
        } else {
            counts.push(DomainCount {
                domain: domain.to_owned(),
                count: 1,
            });
        }
    }
    counts
}

async fn produce(
    state: &Sin90State,
    id: &str,
    date: &str,
    inputs: Option<Vec<BriefingItemInput>>,
    general: Option<Vec<String>>,
) -> Result<Briefing, GenerateError> {
    let (inputs, missing) = if let Some(items) = inputs {
        (items, Vec::new())
    } else {
        let net = state
            .net
            .as_deref()
            .ok_or_else(|| GenerateError::upstream("feed_unavailable", "no network client"))?;
        let issue = briefing_feed::fetch_items(net, date)
            .await
            .map_err(|msg| GenerateError::upstream("feed_unavailable", msg))?;
        briefing::validate_request(date, "mushroom", &issue.items)
            .map_err(|msg| GenerateError::upstream("feed_unavailable", msg))?;
        (issue.items, issue.missing)
    };
    if !state
        .store
        .distilling_briefing(id, inputs.len(), &domain_counts(&inputs), &missing)
        .await?
    {
        return Err(GenerateError::cancelled());
    }
    let (lines, model) = if inputs.is_empty() {
        (Vec::new(), "none".to_string())
    } else if let Some(general) = general {
        (
            briefing::general_lines(&general, &inputs),
            "none".to_string(),
        )
    } else {
        let model = state.model.clone().map(HttpModelPort).ok_or_else(|| {
            GenerateError::upstream(
                "model_unavailable",
                "no model port (standalone mode or models capability not granted)",
            )
        })?;
        match briefing::distill(&inputs, &model).await {
            Ok(DistillOutcome::Matched(d)) => {
                (d.lines, d.model_id.unwrap_or_else(|| "local".to_string()))
            }
            Ok(DistillOutcome::NothingMatched) => (Vec::new(), "none".to_string()),
            Err(DistillError::Model(f)) => {
                return Err(GenerateError::upstream("model_unavailable", f.kind_str()))
            }
            Err(DistillError::BadOutput) => {
                return Err(GenerateError::upstream(
                    "invalid_output",
                    "model returned invalid JSON; refusing to fall back to raw summaries",
                ))
            }
        }
    };
    let reason = if inputs.is_empty() {
        Some("no_new_items")
    } else if lines.is_empty() {
        Some("nothing_matched")
    } else {
        None
    };
    let b = assemble_briefing(date, lines, &inputs, model, reason);
    if !state.store.finish_briefing(id, &b).await? {
        return Err(GenerateError::cancelled());
    }
    Ok(b)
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
