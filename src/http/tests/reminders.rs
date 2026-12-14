//! 定时提醒的 HTTP 契约：`POST/GET /reminders`、`PATCH/DELETE
//! /reminders/{id}`，以及 `POST /_a24/scheduler/fired` 的提醒分支和
//! `reminder.due` 事件。

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use super::{
    automation_req, body_json, fired_req, get_req, human_req, test_app_mounted, RecordingSink,
    HUMAN,
};
use crate::store::{test_hooks, Sin90Store};

const FIRED: &str = "/_a24/scheduler/fired";

async fn create(app: &axum::Router, body: Value) -> Value {
    let resp = app
        .clone()
        .oneshot(human_req("POST", "/reminders", body))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    body_json(resp).await
}

async fn one_shot(app: &axum::Router) -> Value {
    create(
        app,
        json!({
            "title": "给妈妈打电话", "note": "问体检结果",
            "repeat": "none", "at": "2026-12-15T10:00:00+08:00",
        }),
    )
    .await
}

async fn monthly(app: &axum::Router) -> Value {
    create(
        app,
        json!({
            "title": "交房租", "repeat": "monthly",
            "at": "2026-12-15T10:00:00+08:00", "tz": "Asia/Shanghai",
        }),
    )
    .await
}

fn id_of(v: &Value) -> String {
    v["id"].as_str().unwrap().to_string()
}

fn key_of(id: &str) -> String {
    format!("reminder.{}", id.to_ascii_lowercase())
}

fn fired_body(key: &str) -> Value {
    json!({
        "key": key,
        "scheduled_for": "2026-12-15T02:00:00Z",
        "fired_at": "2026-12-15T02:00:03Z",
        "trigger": "tick",
    })
}

async fn fire(app: &axum::Router, id: &str, fire_id: &str) -> Value {
    let resp = app
        .clone()
        .oneshot(fired_req(FIRED, Some(fire_id), fired_body(&key_of(id))))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await
}

fn due_events(sink: &RecordingSink) -> Vec<Value> {
    sink.0
        .lock()
        .unwrap()
        .iter()
        .filter(|(kind, _)| kind == "reminder.due")
        .map(|(_, payload)| payload.clone())
        .collect()
}

/// The newest outbox row for this reminder (`pending` rows collapse in
/// place, so with no reconciler running there is exactly one).
async fn outbox(store: &Sin90Store, id: &str) -> (String, Value) {
    let rows = test_hooks::outbox_rows_for(store, &format!("reminder:{id}"))
        .await
        .unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].status, "pending");
    (rows[0].kind.clone(), rows[0].desired.clone())
}

async fn list(app: &axum::Router, uri: &str) -> Vec<Value> {
    let resp = app.clone().oneshot(get_req(uri)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await["reminders"]
        .as_array()
        .unwrap()
        .clone()
}

fn delete_req(uri: &str) -> Request<Body> {
    Request::builder()
        .method("DELETE")
        .uri(uri)
        .header("x-sin90-actor-key", HUMAN)
        .body(Body::empty())
        .unwrap()
}

// ---- create + outbox spec ----------------------------------------------------

#[tokio::test]
async fn create_one_shot_writes_an_at_spec() {
    let (app, sink, store) = test_app_mounted().await;
    let r = one_shot(&app).await;
    assert_eq!(r["title"], "给妈妈打电话");
    assert_eq!(r["note"], "问体检结果");
    assert_eq!(r["repeat"], "none");
    assert_eq!(r["at"], "2026-12-15T10:00:00+08:00");
    assert_eq!(r["tz"], Value::Null);
    assert_eq!(r["cron"], Value::Null);
    assert_eq!(r["status"], "active");
    assert_eq!(r["last_fired_at"], Value::Null);

    let id = id_of(&r);
    let (kind, desired) = outbox(&store, &id).await;
    assert_eq!(kind, "scheduler.upsert");
    assert_eq!(
        desired,
        json!({"key": key_of(&id), "spec": {"at": "2026-12-15T02:00:00Z"}, "enabled": true})
    );
    assert!(sink
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|(kind, payload)| kind == "reminder.created" && payload["id"] == r["id"]));
}

#[tokio::test]
async fn create_monthly_writes_a_cron_spec_with_tz() {
    let (app, _sink, store) = test_app_mounted().await;
    let r = monthly(&app).await;
    assert_eq!(r["cron"], "0 10 15 * *");
    assert_eq!(r["tz"], "Asia/Shanghai");

    let id = id_of(&r);
    let (kind, desired) = outbox(&store, &id).await;
    assert_eq!(kind, "scheduler.upsert");
    assert_eq!(
        desired,
        json!({
            "key": key_of(&id),
            "spec": {"cron": "0 10 15 * *", "tz": "Asia/Shanghai"},
            "enabled": true,
        })
    );
}

#[tokio::test]
async fn writes_require_the_human_key_and_valid_input() {
    let (app, _sink, _store) = test_app_mounted().await;
    let body = json!({"title": "x", "repeat": "none", "at": "2026-12-15T10:00:00+08:00"});
    let resp = app
        .clone()
        .oneshot(automation_req("POST", "/reminders", body.clone()))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let id = id_of(&one_shot(&app).await);
    let uri = format!("/reminders/{id}");
    let resp = app
        .clone()
        .oneshot(automation_req("PATCH", &uri, json!({"title": "y"})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let no_key = Request::builder()
        .method("DELETE")
        .uri(&uri)
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(no_key).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    for bad in [
        json!({"title": "  ", "repeat": "none", "at": "2026-12-15T10:00:00+08:00"}),
        json!({"title": "x", "repeat": "none", "at": "2026-12-15 10:00"}),
        json!({"title": "x", "repeat": "daily", "at": "2026-12-15T10:00:00+08:00"}),
        json!({"title": "x", "repeat": "yearly", "at": "2026-12-15T10:00:00+08:00"}),
        json!({"title": "x", "repeat": "none", "at": "2026-12-15T10:00:00+08:00", "snooze": 5}),
    ] {
        let resp = app
            .clone()
            .oneshot(human_req("POST", "/reminders", bad.clone()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{bad}");
        assert_eq!(body_json(resp).await["error"]["code"], "invalid_request");
    }

    let resp = app
        .clone()
        .oneshot(human_req("PATCH", "/reminders/NOPE", json!({"title": "y"})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

// ---- list ---------------------------------------------------------------------

#[tokio::test]
async fn list_defaults_to_active_and_status_all_lists_everything() {
    let (app, _sink, _store) = test_app_mounted().await;
    let keep = id_of(&monthly(&app).await);
    let cancel = id_of(&one_shot(&app).await);
    let resp = app
        .clone()
        .oneshot(human_req(
            "PATCH",
            &format!("/reminders/{cancel}"),
            json!({"status": "cancelled"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let active = list(&app, "/reminders").await;
    assert_eq!(active.len(), 1);
    assert_eq!(active[0]["id"], keep.as_str());
    assert_eq!(list(&app, "/reminders?status=all").await.len(), 2);
    let cancelled = list(&app, "/reminders?status=cancelled").await;
    assert_eq!(cancelled.len(), 1);
    assert_eq!(cancelled[0]["id"], cancel.as_str());

    let resp = app
        .clone()
        .oneshot(get_req("/reminders?status=bogus"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

// ---- patch / delete -> outbox -------------------------------------------------

#[tokio::test]
async fn patch_reschedules_cancels_and_reactivates() {
    let (app, _sink, store) = test_app_mounted().await;
    let id = id_of(&one_shot(&app).await);
    let uri = format!("/reminders/{id}");

    // one-shot -> weekly: the pending row now carries cron + tz.
    let resp = app
        .clone()
        .oneshot(human_req(
            "PATCH",
            &uri,
            json!({"repeat": "weekly", "at": "2026-12-14T08:30:00+08:00", "tz": "Asia/Shanghai"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["cron"], "30 8 * * MON");
    let (kind, desired) = outbox(&store, &id).await;
    assert_eq!(kind, "scheduler.upsert");
    assert_eq!(
        desired["spec"],
        json!({"cron": "30 8 * * MON", "tz": "Asia/Shanghai"})
    );

    // A title-only edit leaves the schedule alone.
    let before = test_hooks::outbox_rows_for(&store, &format!("reminder:{id}"))
        .await
        .unwrap()[0]
        .version;
    let resp = app
        .clone()
        .oneshot(human_req(
            "PATCH",
            &uri,
            json!({"title": "周会", "note": null}),
        ))
        .await
        .unwrap();
    assert_eq!(body_json(resp).await["title"], "周会");
    let after = test_hooks::outbox_rows_for(&store, &format!("reminder:{id}"))
        .await
        .unwrap()[0]
        .version;
    assert_eq!(before, after);

    // cancel -> scheduler.delete
    let resp = app
        .clone()
        .oneshot(human_req("PATCH", &uri, json!({"status": "cancelled"})))
        .await
        .unwrap();
    assert_eq!(body_json(resp).await["status"], "cancelled");
    let (kind, desired) = outbox(&store, &id).await;
    assert_eq!(kind, "scheduler.delete");
    assert_eq!(desired, json!({"key": key_of(&id)}));

    // re-activate -> scheduler.upsert again
    let resp = app
        .clone()
        .oneshot(human_req("PATCH", &uri, json!({"status": "active"})))
        .await
        .unwrap();
    assert_eq!(body_json(resp).await["status"], "active");
    assert_eq!(outbox(&store, &id).await.0, "scheduler.upsert");

    // `done` is only ever reached by firing.
    let resp = app
        .clone()
        .oneshot(human_req("PATCH", &uri, json!({"status": "done"})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn delete_removes_the_row_and_enqueues_scheduler_delete() {
    let (app, sink, store) = test_app_mounted().await;
    let id = id_of(&monthly(&app).await);
    fire(&app, &id, "fire-before-delete").await;

    let uri = format!("/reminders/{id}");
    let resp = app.clone().oneshot(delete_req(&uri)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        body_json(resp).await,
        json!({"deleted": true, "id": id.as_str()})
    );
    assert!(list(&app, "/reminders?status=all").await.is_empty());
    let (kind, desired) = outbox(&store, &id).await;
    assert_eq!(kind, "scheduler.delete");
    assert_eq!(desired, json!({"key": key_of(&id)}));

    // A late delivery for the deleted reminder is acknowledged, not emitted.
    let before = due_events(&sink).len();
    assert_eq!(
        fire(&app, &id, "fire-after-delete").await["status"],
        "unknown_key"
    );
    assert_eq!(due_events(&sink).len(), before);

    let resp = app.clone().oneshot(delete_req(&uri)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

// ---- fired -> reminder.due ----------------------------------------------------

#[tokio::test]
async fn fired_emits_reminder_due_with_the_contract_payload() {
    let (app, sink, _store) = test_app_mounted().await;
    let id = id_of(&one_shot(&app).await);

    let body = fire(&app, &id, "fire-1").await;
    assert_eq!(
        body,
        json!({"status": "recorded", "reminder_id": id.as_str()})
    );

    let events = due_events(&sink);
    assert_eq!(events.len(), 1);
    // Exact equality: the field set is a contract with the Agent24 daemon.
    assert_eq!(
        events[0],
        json!({
            "reminder_id": id.as_str(),
            "title": "给妈妈打电话",
            "note": "问体检结果",
            "repeat": "none",
            "scheduled_for": "2026-12-15T02:00:00Z",
            "fired_at": "2026-12-15T02:00:03Z",
            "fire_id": "fire-1",
        })
    );
}

#[tokio::test]
async fn fired_twice_with_the_same_fire_id_emits_once() {
    let (app, sink, _store) = test_app_mounted().await;
    for id in [id_of(&one_shot(&app).await), id_of(&monthly(&app).await)] {
        let fire_id = format!("fire-{id}");
        assert_eq!(fire(&app, &id, &fire_id).await["status"], "recorded");
        assert_eq!(fire(&app, &id, &fire_id).await["status"], "duplicate");
    }
    assert_eq!(due_events(&sink).len(), 2);
}

#[tokio::test]
async fn one_shot_becomes_done_and_a_repeating_one_stays_active() {
    let (app, sink, _store) = test_app_mounted().await;
    let once = id_of(&one_shot(&app).await);
    let repeating = id_of(&monthly(&app).await);
    fire(&app, &once, "fire-once").await;
    fire(&app, &repeating, "fire-rep-1").await;

    let all = list(&app, "/reminders?status=all").await;
    let by_id = |id: &str| all.iter().find(|r| r["id"] == id).unwrap().clone();
    assert_eq!(by_id(&once)["status"], "done");
    assert_eq!(by_id(&once)["last_fired_at"], "2026-12-15T02:00:03Z");
    assert_eq!(by_id(&repeating)["status"], "active");
    assert_eq!(by_id(&repeating)["last_fired_at"], "2026-12-15T02:00:03Z");

    // The repeating one fires again on its next slot (a new fire_id); the
    // finished one-shot does not.
    assert_eq!(
        fire(&app, &repeating, "fire-rep-2").await["status"],
        "recorded"
    );
    let late = fire(&app, &once, "fire-once-again").await;
    assert_eq!(late["status"], "reminder_inactive");
    assert_eq!(late["reminder_status"], "done");

    let events = due_events(&sink);
    assert_eq!(events.len(), 3);
    assert_eq!(events[1]["note"], Value::Null);
    assert_eq!(events[1]["repeat"], "monthly");
}

#[tokio::test]
async fn cancelled_reminder_does_not_emit() {
    let (app, sink, _store) = test_app_mounted().await;
    let id = id_of(&monthly(&app).await);
    app.clone()
        .oneshot(human_req(
            "PATCH",
            &format!("/reminders/{id}"),
            json!({"status": "cancelled"}),
        ))
        .await
        .unwrap();

    let body = fire(&app, &id, "fire-cancelled").await;
    assert_eq!(body["status"], "reminder_inactive");
    assert_eq!(body["reminder_status"], "cancelled");
    assert!(due_events(&sink).is_empty());
    let all = list(&app, "/reminders?status=all").await;
    assert_eq!(all[0]["last_fired_at"], Value::Null);
}

#[tokio::test]
async fn routine_keys_still_take_the_routine_path() {
    let (app, sink, _store) = test_app_mounted().await;
    let routine = body_json(
        app.clone()
            .oneshot(human_req(
                "POST",
                "/routines",
                json!({"title": "Morning run", "kind": "exercise", "cron": "0 7 * * MON"}),
            ))
            .await
            .unwrap(),
    )
    .await;
    let routine_id = id_of(&routine);
    let resp = app
        .clone()
        .oneshot(fired_req(
            FIRED,
            Some("fire-routine"),
            fired_body(&format!("routine.{routine_id}")),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["status"], "recorded");
    assert_eq!(body["routine_id"], routine_id.as_str());
    assert!(due_events(&sink).is_empty());
    assert!(sink
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|(kind, _)| kind == "routine.fired"));
}
