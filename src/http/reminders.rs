//! 定时提醒路由（存储和调度见 `store::reminders`）。
//!
//! - `POST /reminders` — 新建；201 返回提醒对象。
//! - `GET /reminders` — 默认只列 `active`；`?status=all` 列全部，
//!   `?status=done|cancelled` 只列该状态。返回 `{"reminders": [...]}`，按
//!   `at` 的时刻升序。
//! - `PATCH /reminders/{id}` — 改 title / note / repeat / at / tz，或把
//!   status 改为 `cancelled` / `active`；200 返回改后的对象。
//! - `DELETE /reminders/{id}` — 200 返回 `{"deleted": true, "id": "..."}`。
//!
//! 写操作与 Routine 的写路由同档：必须 human key（`require_human`）；列表是
//! 纯读，不设门。每次成功的写都镜像一条事件到 `EventSink`
//! （`reminder.created` / `reminder.updated` / `reminder.deleted`）。
//!
//! 到点：`scheduler_fired`（`http/mod.rs`）把 key 以 `reminder.` 开头的回调
//! 交给 [`fired`]，新回执发 `reminder.due`。

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use crate::core::FireTrigger;
use crate::store::reminders::due_payload;
use crate::store::{
    NewReminder, ReminderFilter, ReminderFireOutcome, ReminderPatch, ReminderStatus,
};

use super::state::Sin90State;
use super::{error_response, map_err, parse};

#[derive(Deserialize)]
pub(super) struct ListQuery {
    status: Option<String>,
}

pub(super) async fn create(
    State(state): State<Sin90State>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(r) = state.require_human(&headers) {
        return r;
    }
    let req: NewReminder = match parse(&body, "reminder") {
        Ok(b) => b,
        Err(r) => return r,
    };
    match state.store.create_reminder(&req).await {
        Ok(reminder) => {
            match serde_json::to_value(&reminder) {
                Ok(payload) => state.emit("reminder.created", payload),
                Err(e) => return map_err(e.into()),
            }
            (StatusCode::CREATED, Json(reminder)).into_response()
        }
        Err(e) => map_err(e),
    }
}

pub(super) async fn list(State(state): State<Sin90State>, Query(q): Query<ListQuery>) -> Response {
    let filter = match q.status.as_deref() {
        None | Some("active") => ReminderFilter::Status(ReminderStatus::Active),
        Some("all") => ReminderFilter::All,
        Some("done") => ReminderFilter::Status(ReminderStatus::Done),
        Some("cancelled") => ReminderFilter::Status(ReminderStatus::Cancelled),
        Some(other) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                &format!("status must be one of active, done, cancelled, all; got {other:?}"),
            )
        }
    };
    match state.store.list_reminders(filter).await {
        Ok(v) => Json(json!({ "reminders": v })).into_response(),
        Err(e) => map_err(e),
    }
}

pub(super) async fn update(
    State(state): State<Sin90State>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    if let Err(r) = state.require_human(&headers) {
        return r;
    }
    let patch: ReminderPatch = match parse(&body, "reminder patch") {
        Ok(b) => b,
        Err(r) => return r,
    };
    match state.store.update_reminder(&id, &patch).await {
        Ok(outcome) => {
            // 与 `update_routine` 同一规则：没改动就没有内部事件，也不镜像。
            if !outcome.changed.is_empty() {
                let mut payload = match serde_json::to_value(&outcome.reminder) {
                    Ok(v) => v,
                    Err(e) => return map_err(e.into()),
                };
                if let serde_json::Value::Object(map) = &mut payload {
                    map.insert("changed".to_string(), json!(outcome.changed));
                }
                state.emit("reminder.updated", payload);
            }
            Json(outcome.reminder).into_response()
        }
        Err(e) => map_err(e),
    }
}

pub(super) async fn delete(
    State(state): State<Sin90State>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(r) = state.require_human(&headers) {
        return r;
    }
    match state.store.delete_reminder(&id).await {
        Ok(()) => {
            state.emit("reminder.deleted", json!({ "reminder_id": id }));
            Json(json!({ "deleted": true, "id": id })).into_response()
        }
        Err(e) => map_err(e),
    }
}

/// `scheduler_fired` 的提醒分支。每种结果都回 2xx（内核把非 2xx 当投递失败
/// 重试）；只有新回执发 `reminder.due`。
pub(super) async fn fired(
    state: &Sin90State,
    fire_id: &str,
    key: &str,
    scheduled_for: &str,
    fired_at: &str,
    trigger: FireTrigger,
) -> Response {
    match state
        .store
        .record_reminder_fire(fire_id, key, scheduled_for, fired_at, trigger)
        .await
    {
        Ok(ReminderFireOutcome::Due(due)) => {
            state.emit(
                "reminder.due",
                due_payload(&due, scheduled_for, fired_at, fire_id),
            );
            Json(json!({ "status": "recorded", "reminder_id": due.reminder_id })).into_response()
        }
        Ok(ReminderFireOutcome::Duplicate { reminder_id }) => {
            Json(json!({ "status": "duplicate", "reminder_id": reminder_id })).into_response()
        }
        Ok(ReminderFireOutcome::Unknown) => {
            tracing::warn!(key = %key, fire_id = %fire_id, "sin90: fired for an unknown reminder key");
            Json(json!({ "status": "unknown_key" })).into_response()
        }
        Ok(ReminderFireOutcome::Inactive {
            reminder_id,
            status,
        }) => Json(json!({
            "status": "reminder_inactive", "reminder_id": reminder_id, "reminder_status": status,
        }))
        .into_response(),
        Err(e) => map_err(e),
    }
}
