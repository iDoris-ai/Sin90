//! HTTP contracts for briefing generation, progress, playback and storage.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use agent24_os_sdk::testing::{fake_kernel, read_request, respond, FakePeer};
use axum::http::StatusCode;
use serde_json::{json, Value};
use tower::ServiceExt;

use super::{
    automation_req, body_json, get_req, human_req, router, ActorKeys, RecordingSink, Sin90State,
    AUTOMATION, HUMAN,
};
use crate::ai::{ModelFailure, ModelReply, ModelRequest, ServedTier};
use crate::http::ModelCaller;
use crate::store::Sin90Store;

/// A `ModelCaller` returning one canned result and counting calls, so tests
/// can prove "empty items never reaches the model".
struct StubCaller {
    result: Result<ModelReply, ModelFailure>,
    calls: AtomicU32,
}
impl ModelCaller for StubCaller {
    fn complete<'a>(
        &'a self,
        _req: ModelRequest,
    ) -> Pin<Box<dyn Future<Output = Result<ModelReply, ModelFailure>> + Send + 'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let r = self.result.clone();
        Box::pin(async move { r })
    }
}

fn ok_reply(text: &str) -> ModelReply {
    ModelReply {
        text: text.to_string(),
        model_id: Some("test-model".into()),
        tier: ServedTier::Local,
        prompt_tokens: Some(10),
        completion_tokens: Some(5),
    }
}

async fn app_with_model(
    result: Result<ModelReply, ModelFailure>,
) -> (axum::Router, Arc<StubCaller>) {
    let store = Sin90Store::open_memory().await.unwrap();
    let caller = Arc::new(StubCaller {
        result,
        calls: AtomicU32::new(0),
    });
    let mut state = Sin90State::new(
        store,
        Arc::new(RecordingSink::default()),
        ActorKeys {
            human: HUMAN.into(),
            automation: AUTOMATION.into(),
        },
    );
    state.model = Some(caller.clone());
    (router(state, false), caller)
}

fn item(id: &str) -> Value {
    json!({
        "id": id,
        "title": format!("{id} 标题"),
        "description": format!("{id} 摘要"),
        "tags": ["mcp"],
        "category": "Tech-News",
        "pub_date": "2026-12-03T00:00:00.000Z",
        "url": format!("https://blog.mushroom.cv/blog/{id}/"),
    })
}

fn generate_body(date: &str, items: Vec<Value>) -> Value {
    json!({"date": date, "source": "mushroom", "items": items})
}

const DATE: &str = "2026-12-04";

// ---- generate: request validation ------------------------------------------

#[tokio::test]
async fn briefing_generate_rejects_over_50_items_with_400() {
    let (app, caller) = app_with_model(Ok(ok_reply(r#"{"items":[]}"#))).await;
    let items: Vec<Value> = (0..51).map(|i| item(&format!("i{i}"))).collect();
    let resp = app
        .oneshot(human_req(
            "POST",
            "/briefings/generate",
            generate_body(DATE, items),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        caller.calls.load(Ordering::SeqCst),
        0,
        "400 must not call the model"
    );
}

#[tokio::test]
async fn briefing_generate_rejects_missing_required_item_fields_with_400() {
    let (app, _caller) = app_with_model(Ok(ok_reply(r#"{"items":[]}"#))).await;
    // No `url` — required by the contract.
    let mut no_url = item("a");
    no_url.as_object_mut().unwrap().remove("url");
    let resp = app
        .clone()
        .oneshot(human_req(
            "POST",
            "/briefings/generate",
            generate_body(DATE, vec![no_url]),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    // No `id`.
    let mut no_id = item("a");
    no_id.as_object_mut().unwrap().remove("id");
    let resp = app
        .oneshot(human_req(
            "POST",
            "/briefings/generate",
            generate_body(DATE, vec![no_id]),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn briefing_generate_rejects_bad_date_and_unknown_source_with_400() {
    let (app, _caller) = app_with_model(Ok(ok_reply(r#"{"items":[]}"#))).await;
    let resp = app
        .clone()
        .oneshot(human_req(
            "POST",
            "/briefings/generate",
            generate_body("2026-13-40", vec![item("a")]),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = app
        .oneshot(human_req(
            "POST",
            "/briefings/generate",
            json!({"date": DATE, "source": "other", "items": [item("a")]}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn briefing_generate_requires_an_actor_key() {
    let (app, _caller) = app_with_model(Ok(ok_reply(r#"{"items":[]}"#))).await;
    let resp = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/briefings/generate")
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(
                    generate_body(DATE, vec![item("a")]).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

// ---- generate: empty items never calls the model ---------------------------

#[tokio::test]
async fn briefing_generate_empty_items_returns_no_new_items_without_calling_the_model() {
    let (app, caller) = app_with_model(Ok(ok_reply(r#"{"items":[]}"#))).await;
    let resp = app
        .clone()
        .oneshot(human_req(
            "POST",
            "/briefings/generate",
            generate_body(DATE, vec![]),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        caller.calls.load(Ordering::SeqCst),
        0,
        "empty items must not reach the model"
    );
    let body = body_json(resp).await;
    assert_eq!(body["date"], DATE);
    assert_eq!(body["opening"], "12 月 4 日，今天 0 条。");
    assert_eq!(body["items"], json!([]));
    assert_eq!(body["reason"], "no_new_items");

    // And `today` serves the same stored empty briefing (not 404).
    let resp = app
        .oneshot(get_req(&format!("/briefings/today?date={DATE}")))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await["reason"], "no_new_items");
}

// ---- generate: happy path + nothing_matched + model errors ------------------

#[tokio::test]
async fn briefing_generate_happy_path_stores_and_returns_briefing() {
    let reply = r#"{"items":[{"id":"b","sentence":"乙一句话。"},{"id":"a","sentence":"甲一句话。"},{"id":"ghost","sentence":"不存在。"}]}"#;
    let (app, caller) = app_with_model(Ok(ok_reply(reply))).await;
    let resp = app
        .clone()
        .oneshot(human_req(
            "POST",
            "/briefings/generate",
            generate_body(DATE, vec![item("a"), item("b")]),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(caller.calls.load(Ordering::SeqCst), 1);
    let body = body_json(resp).await;
    assert_eq!(body["opening"], "12 月 4 日，今天 2 条。");
    assert_eq!(body["model"], "test-model");
    assert_eq!(body["reason"], Value::Null);
    assert!(body["generated_at"].as_str().is_some());
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "unknown id dropped");
    assert_eq!(items[0]["id"], "b", "model's importance order kept");
    assert_eq!(items[0]["sentence"], "乙一句话。");
    assert_eq!(items[0]["title"], "b 标题");
    assert_eq!(items[0]["url"], "https://blog.mushroom.cv/blog/b/");
    assert_eq!(items[0]["heard"], false);

    // `today` returns the same object.
    let resp = app
        .oneshot(get_req(&format!("/briefings/today?date={DATE}")))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await, body);
}

#[tokio::test]
async fn briefing_generate_nothing_matched_when_model_selects_nothing_surviving() {
    let (app, _caller) = app_with_model(Ok(ok_reply(
        r#"{"items":[{"id":"ghost","sentence":"不存在。"}]}"#,
    )))
    .await;
    let resp = app
        .oneshot(human_req(
            "POST",
            "/briefings/generate",
            generate_body(DATE, vec![item("a")]),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["items"], json!([]));
    assert_eq!(body["reason"], "nothing_matched");
}

#[tokio::test]
async fn briefing_generate_invalid_model_json_is_502_not_a_fallback() {
    let (app, _caller) = app_with_model(Ok(ok_reply("不是 JSON。"))).await;
    let resp = app
        .clone()
        .oneshot(human_req(
            "POST",
            "/briefings/generate",
            generate_body(DATE, vec![item("a")]),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(body_json(resp).await["error"]["code"], "invalid_output");
    assert_eq!(progress(&app).await["error"], "invalid_output");
}

#[tokio::test]
async fn briefing_generate_model_failure_is_502() {
    let (app, _caller) = app_with_model(Err(ModelFailure::Unavailable {
        retryable: true,
        cause: crate::ai::UnavailableCause::NoProvider,
    }))
    .await;
    let resp = app
        .clone()
        .oneshot(human_req(
            "POST",
            "/briefings/generate",
            generate_body(DATE, vec![item("a")]),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(body_json(resp).await["error"]["code"], "model_unavailable");
    assert_eq!(progress(&app).await["error"], "model_unavailable");
}

#[tokio::test]
async fn briefing_generate_without_model_port_is_502() {
    // Standalone shape: no model wired.
    let store = Sin90Store::open_memory().await.unwrap();
    let state = Sin90State::new(
        store,
        Arc::new(RecordingSink::default()),
        ActorKeys {
            human: HUMAN.into(),
            automation: AUTOMATION.into(),
        },
    );
    let app = router(state, false);
    let resp = app
        .oneshot(human_req(
            "POST",
            "/briefings/generate",
            generate_body(DATE, vec![item("a")]),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(body_json(resp).await["error"]["code"], "model_unavailable");
}

// ---- regenerate overwrites and resets heard ---------------------------------

#[tokio::test]
async fn briefing_regenerate_same_day_overwrites_and_resets_heard() {
    let (app, _caller) =
        app_with_model(Ok(ok_reply(r#"{"items":[{"id":"a","sentence":"甲。"}]}"#))).await;
    let resp = app
        .clone()
        .oneshot(human_req(
            "POST",
            "/briefings/generate",
            generate_body(DATE, vec![item("a")]),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = app
        .clone()
        .oneshot(human_req(
            "POST",
            "/briefings/heard",
            json!({"date": DATE, "ids": ["a"]}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await["items"][0]["heard"], true);

    // Regenerate the same day on the SAME app/store — heard resets to false.
    let resp = app
        .oneshot(human_req(
            "POST",
            "/briefings/generate",
            generate_body(DATE, vec![item("a")]),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["items"][0]["heard"], false, "regenerate resets heard");
    assert_eq!(body["items"][0]["sentence"], "甲。");
}

// ---- heard -------------------------------------------------------------------

#[tokio::test]
async fn briefing_heard_marks_known_ids_and_ignores_unknown_ones() {
    let (app, _caller) = app_with_model(Ok(ok_reply(
        r#"{"items":[{"id":"a","sentence":"甲。"},{"id":"b","sentence":"乙。"}]}"#,
    )))
    .await;
    app.clone()
        .oneshot(human_req(
            "POST",
            "/briefings/generate",
            generate_body(DATE, vec![item("a"), item("b")]),
        ))
        .await
        .unwrap();
    let resp = app
        .oneshot(human_req(
            "POST",
            "/briefings/heard",
            json!({"date": DATE, "ids": ["a", "no-such-id"]}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["items"][0]["heard"], true);
    assert_eq!(body["items"][1]["heard"], false);
}

#[tokio::test]
async fn briefing_heard_on_missing_date_is_404_no_briefing() {
    let (app, _caller) = app_with_model(Ok(ok_reply(r#"{"items":[]}"#))).await;
    let resp = app
        .oneshot(human_req(
            "POST",
            "/briefings/heard",
            json!({"date": DATE, "ids": ["a"]}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body_json(resp).await,
        json!({"error": "no_briefing", "date": DATE})
    );
}

// ---- today -------------------------------------------------------------------

#[tokio::test]
async fn briefing_today_404_when_no_briefing_and_400_on_bad_or_missing_date() {
    let (app, _caller) = app_with_model(Ok(ok_reply(r#"{"items":[]}"#))).await;
    let resp = app
        .clone()
        .oneshot(get_req(&format!("/briefings/today?date={DATE}")))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body_json(resp).await,
        json!({"error": "no_briefing", "date": DATE})
    );

    let resp = app
        .clone()
        .oneshot(get_req("/briefings/today?date=not-a-date"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    let resp = app.oneshot(get_req("/briefings/today")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "date is required");
}

// ---- actor 门：generate/heard 必须 human key，automation 同样 403 ----------

#[tokio::test]
async fn briefing_generate_and_heard_reject_the_automation_key_with_403() {
    let (app, caller) = app_with_model(Ok(ok_reply(r#"{"items":[]}"#))).await;
    let resp = app
        .clone()
        .oneshot(automation_req(
            "POST",
            "/briefings/generate",
            generate_body(DATE, vec![item("a")]),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(body_json(resp).await["error"]["code"], "forbidden");
    assert_eq!(
        caller.calls.load(Ordering::SeqCst),
        0,
        "403 must not call the model"
    );

    let resp = app
        .oneshot(automation_req(
            "POST",
            "/briefings/heard",
            json!({"date": DATE, "ids": ["a"]}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(body_json(resp).await["error"]["code"], "forbidden");
}

// ---- confidence 校验 ---------------------------------------------------------

#[tokio::test]
async fn briefing_generate_rejects_invalid_confidence_with_400() {
    let (app, caller) = app_with_model(Ok(ok_reply(r#"{"items":[]}"#))).await;
    let mut bad = item("a");
    bad["confidence"] = json!("guessed");
    let resp = app
        .clone()
        .oneshot(human_req(
            "POST",
            "/briefings/generate",
            generate_body(DATE, vec![bad]),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(resp).await["error"]["code"], "invalid_request");
    assert_eq!(caller.calls.load(Ordering::SeqCst), 0);

    // The two legal values pass validation (model path runs).
    for c in ["verified", "reported"] {
        let mut ok_item = item("a");
        ok_item["confidence"] = json!(c);
        let resp = app
            .clone()
            .oneshot(human_req(
                "POST",
                "/briefings/generate",
                generate_body(DATE, vec![ok_item]),
            ))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "confidence {c} must be accepted"
        );
    }
}

// ---- 不萃取模式（带 general：不调模型，按 general 顺序用 one_liner）----------

fn item_full(id: &str, one_liner: Option<&str>, domain: Option<&str>) -> Value {
    let mut v = item(id);
    if let Some(o) = one_liner {
        v["one_liner"] = json!(o);
    }
    if let Some(d) = domain {
        v["domain"] = json!(d);
    }
    v
}

#[tokio::test]
async fn briefing_generate_with_general_does_not_call_the_model_and_keeps_general_order() {
    let (app, caller) = app_with_model(Ok(ok_reply(r#"{"items":[]}"#))).await;
    let items = vec![
        item_full("a", Some("甲的一句话。"), None),
        item_full("b", Some("乙的一句话。"), Some("world")),
        item_full("c", Some("丙的一句话。"), None),
        item_full("no-liner", None, None),
    ];
    let body = json!({
        "date": DATE,
        "source": "mushroom",
        "items": items,
        "general": ["ghost", "c", "no-liner", "b", "a", "b"],
    });
    let resp = app
        .clone()
        .oneshot(human_req("POST", "/briefings/generate", body))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        caller.calls.load(Ordering::SeqCst),
        0,
        "no-extract mode must not call the model"
    );
    let body = body_json(resp).await;
    assert_eq!(body["model"], "none");
    assert_eq!(body["reason"], Value::Null);
    assert_eq!(body["opening"], "12 月 4 日，今天 3 条。");
    let items = body["items"].as_array().unwrap();
    let ids: Vec<&str> = items.iter().map(|i| i["id"].as_str().unwrap()).collect();
    // general 顺序；未知 id、缺 one_liner、重复 id 跳过。
    assert_eq!(ids, vec!["c", "b", "a"]);
    assert_eq!(items[0]["sentence"], "丙的一句话。");
    assert_eq!(items[1]["domain"], "world", "domain carried through");
    assert_eq!(items[0]["domain"], Value::Null);

    // today 原样返回（含 domain）。
    let resp = app
        .oneshot(get_req(&format!("/briefings/today?date={DATE}")))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let today = body_json(resp).await;
    assert_eq!(today["model"], "none");
    assert_eq!(today["items"][1]["domain"], "world");
}

#[tokio::test]
async fn briefing_generate_with_general_all_skipped_is_nothing_matched_without_model_call() {
    let (app, caller) = app_with_model(Ok(ok_reply(r#"{"items":[]}"#))).await;
    let body = json!({
        "date": DATE,
        "source": "mushroom",
        "items": [item_full("a", None, None)],
        "general": ["a", "ghost"],
    });
    let resp = app
        .oneshot(human_req("POST", "/briefings/generate", body))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(caller.calls.load(Ordering::SeqCst), 0);
    let body = body_json(resp).await;
    assert_eq!(body["items"], json!([]));
    assert_eq!(body["reason"], "nothing_matched");
    assert_eq!(body["model"], "none");
}

#[tokio::test]
async fn briefing_generate_no_extract_mode_enforces_world_30_char_cap() {
    let (app, caller) = app_with_model(Ok(ok_reply(r#"{"items":[]}"#))).await;
    let long_world = "界".repeat(31);
    let at_limit_world = "闻".repeat(30);
    let items = vec![
        item_full("w1", Some(&long_world), Some("world")),
        item_full("w2", Some(&at_limit_world), Some("world")),
        item_full("o1", Some(&"普".repeat(51)), None),
        item_full("o2", Some(&"通".repeat(50)), None),
    ];
    let body = json!({
        "date": DATE,
        "source": "mushroom",
        "items": items,
        "general": ["w1", "w2", "o1", "o2"],
    });
    let resp = app
        .oneshot(human_req("POST", "/briefings/generate", body))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(caller.calls.load(Ordering::SeqCst), 0);
    let body = body_json(resp).await;
    let ids: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec!["w2", "o2"],
        "over-long sentences dropped whole, not truncated"
    );
}

#[tokio::test]
async fn briefing_generate_model_path_also_enforces_the_new_caps() {
    // 模型路径（不带 general）：world 句超 30 字被整条丢弃，返回同样过上限。
    let long_world = "界".repeat(31);
    let reply = json!({
        "items": [
            {"id": "w", "sentence": long_world},
            {"id": "a", "sentence": "甲一句话。"}
        ]
    })
    .to_string();
    let (app, _caller) = app_with_model(Ok(ok_reply(&reply))).await;
    let mut w = item("w");
    w["domain"] = json!("world");
    let resp = app
        .oneshot(human_req(
            "POST",
            "/briefings/generate",
            generate_body(DATE, vec![w, item("a")]),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let ids: Vec<&str> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["a"]);
}

// ---- Kernel-mediated daily feed and observable progress --------------------

async fn app_with_kernel() -> (axum::Router, FakePeer) {
    use crate::adapter_agent24::clients::{ModelClient, NetClient};

    let (conn, peer) = fake_kernel(vec!["_a24/net/".into(), "_a24/model/".into()]).await;
    let mut state = Sin90State::new(
        Sin90Store::open_memory().await.unwrap(),
        Arc::new(RecordingSink::default()),
        ActorKeys {
            human: HUMAN.into(),
            automation: AUTOMATION.into(),
        },
    );
    state.net = Some(Arc::new(NetClient::new(&conn).unwrap()));
    state.model = Some(Arc::new(ModelClient::new(&conn).unwrap()));
    (router(state, false), peer)
}

async fn progress(app: &axum::Router) -> Value {
    let resp = app
        .clone()
        .oneshot(get_req("/briefings/progress"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await["progress"].take()
}

fn start_generate(
    app: &axum::Router,
    body: Value,
) -> tokio::task::JoinHandle<axum::response::Response> {
    let request = app
        .clone()
        .oneshot(human_req("POST", "/briefings/generate", body));
    tokio::spawn(async move { request.await.unwrap() })
}

async fn submit(app: &axum::Router, body: Value) -> Value {
    // Leave the kernel request unanswered until the entire 202 has arrived.
    tokio::time::timeout(Duration::from_secs(1), async {
        let resp = app
            .clone()
            .oneshot(human_req("POST", "/briefings/generate", body))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        body_json(resp).await
    })
    .await
    .expect("generate waited for the kernel")
}

async fn start(app: &axum::Router) {
    assert_eq!(
        submit(app, json!({"date": DATE})).await,
        json!({"date":DATE, "status":"started"})
    );
}

async fn terminal(app: &axum::Router, date: &str, expected: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let resp = app
                .clone()
                .oneshot(get_req(&format!("/briefings/progress?date={date}")))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let p = body_json(resp).await["progress"].take();
            assert_eq!(p["date"], date);
            if !matches!(p["stage"].as_str(), Some("fetching" | "distilling")) {
                assert_eq!(p["stage"], expected, "{p}");
                return p;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("generation did not finish")
}

async fn cancel(app: &axum::Router, date: &str, expected: &str) {
    let resp = app
        .clone()
        .oneshot(human_req("POST", "/briefings/cancel", json!({"date":date})))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        body_json(resp).await,
        json!({"date":date, "status":expected})
    );
}

async fn today(app: &axum::Router) -> Value {
    let resp = app
        .clone()
        .oneshot(get_req(&format!("/briefings/today?date={DATE}")))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await
}

async fn next_call(peer: &mut FakePeer, method: &str) -> Value {
    let call = tokio::time::timeout(std::time::Duration::from_secs(5), read_request(peer))
        .await
        .expect("expected a kernel call");
    assert_eq!(call["method"], method);
    call
}

fn issue(items: Value, missing: Value) -> String {
    let text = json!({"date": DATE, "items": items, "missing": missing, "general": ["w1"]});
    json!({"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":text.to_string()}]}})
        .to_string()
}

fn feed_item(id: &str, domain: &str) -> Value {
    json!({
        "id": id, "title": "标题", "domain": domain, "one_liner": "原句",
        "detail": "详情", "source_url": format!("https://example.com/{id}"),
        "published_at":"2026-01-02T00:00:00Z", "tags":["news"], "confidence":"verified",
        "ignored_field":true
    })
}

async fn reply_to_model(peer: &mut FakePeer, call: &Value) {
    respond(peer, call, json!({
        "text": r#"{"items":[{"id":"w1","sentence":"提炼。"}]}"#,
        "model_id":"test-model", "tier":"local", "usage":{"prompt_tokens":10,"completion_tokens":5}
    })).await;
}

#[tokio::test]
async fn generate_without_items_fetches_through_the_kernel() {
    let (app, mut peer) = app_with_kernel().await;
    start(&app).await;
    let fetch = next_call(&mut peer, "_a24/net/fetch").await;
    let params = &fetch["params"];
    assert_eq!(params["url"], "https://blog.mushroom.cv/api/mcp");
    assert_eq!(params["method"], "POST");
    assert_eq!(
        params["headers"],
        json!({"content-type":"application/json"})
    );
    let body: Value = serde_json::from_str(params["body"].as_str().unwrap()).unwrap();
    assert_eq!(
        body,
        json!({
            "jsonrpc":"2.0", "id":1, "method":"tools/call",
            "params":{"name":"get_daily_briefing","arguments":{"date":DATE}}
        })
    );
    let items = json!([
        feed_item("w1","world"), feed_item("w1","dup"),
        {"id":"bad","title":"bad","source_url":"/relative"}, {}
    ]);
    respond(
        &mut peer,
        &fetch,
        json!({"status":200,"body":issue(items, json!([]))}),
    )
    .await;
    let model = next_call(&mut peer, "_a24/model/complete").await;
    let input: Value =
        serde_json::from_str(model["params"]["messages"][1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(
        input["items"],
        json!([{
            "id":"w1", "title":"标题", "domain":"world", "description":"详情", "tags":["news"]
        }])
    );
    reply_to_model(&mut peer, &model).await;
    terminal(&app, DATE, "done").await;
    let body = today(&app).await;
    assert_eq!(body["items"][0]["sentence"], "提炼。");
    assert_eq!(body["items"][0]["url"], "https://example.com/w1");
}

#[tokio::test]
async fn generate_with_items_still_works() {
    let (app, mut peer) = app_with_kernel().await;
    let job = start_generate(&app, generate_body(DATE, vec![item("w1")]));
    let model = next_call(&mut peer, "_a24/model/complete").await;
    reply_to_model(&mut peer, &model).await;
    let resp = job.await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await["items"][0]["title"], "w1 标题");
    assert_eq!(progress(&app).await["stage"], "done");
}

#[tokio::test]
async fn progress_reports_the_stages() {
    let (app, mut peer) = app_with_kernel().await;
    assert!(progress(&app).await.is_null());
    assert_eq!(
        submit(&app, json!({"date":DATE, "source":"mushroom"})).await["status"],
        "started"
    );
    let fetch = next_call(&mut peer, "_a24/net/fetch").await;
    let p = progress(&app).await;
    assert_eq!(p["stage"], "fetching");
    assert_eq!(p["date"], DATE);
    assert!(p["total"].is_null());
    assert!(p["elapsed_ms"].is_u64() && p["stage_elapsed_ms"].is_u64());
    let items = json!([
        feed_item("w1", "world"),
        feed_item("blank", " "),
        feed_item("eth", "ethereum"),
        feed_item("w2", "world")
    ]);
    let missing = json!([{"domain":"markets"},{"domain":" "},"world",7]);
    respond(
        &mut peer,
        &fetch,
        json!({"status":200,"body":issue(items, missing)}),
    )
    .await;
    let model = next_call(&mut peer, "_a24/model/complete").await;
    let p = progress(&app).await;
    assert_eq!(p["stage"], "distilling");
    assert_eq!(p["total"], 4);
    assert_eq!(
        p["by_domain"],
        json!([
            {"domain":"world","count":2}, {"domain":"other","count":1}, {"domain":"ethereum","count":1}
        ])
    );
    assert_eq!(p["missing"], json!(["markets", "world"]));
    reply_to_model(&mut peer, &model).await;
    let p = terminal(&app, DATE, "done").await;
    assert_eq!(p["stage"], "done");
    assert!(p["error"].is_null());
    assert_eq!(p["total"], 4);
}

#[tokio::test]
async fn missing_net_handle_returns_feed_unavailable() {
    let (app, caller) = app_with_model(Ok(ok_reply("{}"))).await;
    start(&app).await;
    let p = terminal(&app, DATE, "failed").await;
    assert_eq!(p["error"], "feed_unavailable");
    assert_eq!(caller.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_day_without_items_is_empty_but_feed_errors_do_not_overwrite_it() {
    let (app, mut peer) = app_with_kernel().await;
    start(&app).await;
    let fetch = next_call(&mut peer, "_a24/net/fetch").await;
    respond(
        &mut peer,
        &fetch,
        json!({"status":200,"body":issue(json!([]), Value::Null)}),
    )
    .await;
    terminal(&app, DATE, "done").await;
    let empty = today(&app).await;
    assert_eq!(empty["reason"], "no_new_items");
    for reply in [
        json!({"status":503,"body":"unavailable"}),
        json!({"status":200,"body":"not JSON"}),
        json!({"status":200,"body":r#"{"result":{"isError":true,"content":[{"text":"{}"}]}}"#}),
        json!({"status":200,"body":r#"{"result":{"content":[]}}"#}),
        json!({"status":200,"body":r#"{"result":{"content":[{"text":"invalid"}]}}"#}),
    ] {
        start(&app).await;
        let fetch = next_call(&mut peer, "_a24/net/fetch").await;
        respond(&mut peer, &fetch, reply).await;
        assert_eq!(
            terminal(&app, DATE, "failed").await["error"],
            "feed_unavailable"
        );
    }
    assert_eq!(today(&app).await, empty);
}

#[tokio::test]
async fn invalid_or_unauthorized_generate_does_not_start_fetching() {
    let (app, _) = app_with_model(Ok(ok_reply("{}"))).await;
    for body in [
        json!({"date":"2026-02-30"}),
        json!({"date":DATE,"source":"bad"}),
        json!({"date":DATE,"source":"mushroom","items":null}),
        json!({"items":[]}),
    ] {
        let resp = start_generate(&app, body).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
    let resp = app
        .clone()
        .oneshot(automation_req(
            "POST",
            "/briefings/generate",
            json!({"date":DATE}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(progress(&app).await.is_null());
}

#[tokio::test]
async fn earlier_fetch_cannot_overwrite_newer_progress() {
    let (app, mut peer) = app_with_kernel().await;
    start(&app).await;
    let fetch = next_call(&mut peer, "_a24/net/fetch").await;
    let newer = start_generate(&app, generate_body("2026-12-05", vec![]))
        .await
        .unwrap();
    assert_eq!(newer.status(), StatusCode::OK);
    respond(&mut peer, &fetch, json!({"status":500, "body":""})).await;
    terminal(&app, DATE, "failed").await;
    let p = progress(&app).await;
    assert_eq!(p["date"], "2026-12-05");
    assert_eq!(p["stage"], "done");
}

#[tokio::test]
async fn kernel_rejection_is_feed_unavailable_without_exposing_rpc_details() {
    let (app, mut peer) = app_with_kernel().await;
    let before = jiff::Zoned::now().date().to_string();
    let ack = submit(&app, json!({})).await;
    let fetch = next_call(&mut peer, "_a24/net/fetch").await;
    let after = jiff::Zoned::now().date().to_string();
    let body: Value = serde_json::from_str(fetch["params"]["body"].as_str().unwrap()).unwrap();
    let date = &body["params"]["arguments"]["date"];
    assert!(date == &before || date == &after);
    agent24_os_sdk::testing::respond_error(
        &mut peer,
        &fetch,
        -32003,
        "forbidden",
        "private detail",
    )
    .await;
    assert_eq!(&ack["date"], date);
    let error = terminal(&app, date.as_str().unwrap(), "failed").await;
    assert_eq!(error["error"], "feed_unavailable");
    assert!(!error.to_string().contains("private detail"));
}

#[tokio::test]
async fn duplicate_requests_share_one_fetch_and_one_model_call() {
    let (app, mut peer) = app_with_kernel().await;
    let (a, b) = tokio::join!(
        submit(&app, json!({"date":DATE})),
        submit(&app, json!({"date":DATE}))
    );
    let mut statuses = [a["status"].as_str().unwrap(), b["status"].as_str().unwrap()];
    statuses.sort();
    assert_eq!(statuses, ["running", "started"]);
    let fetch = next_call(&mut peer, "_a24/net/fetch").await;
    respond(
        &mut peer,
        &fetch,
        json!({"status":200,"body":issue(json!([feed_item("w1","world")]), json!([]))}),
    )
    .await;
    let model = next_call(&mut peer, "_a24/model/complete").await;
    assert_eq!(
        submit(&app, json!({"date":DATE})).await,
        json!({"date":DATE,"status":"running"})
    );
    reply_to_model(&mut peer, &model).await;
    terminal(&app, DATE, "done").await;
    cancel(&app, DATE, "not_running").await;
    assert_eq!(progress(&app).await["stage"], "done");
}

#[tokio::test]
async fn async_model_failure_preserves_original_error_code() {
    let (app, mut peer) = app_with_kernel().await;
    start(&app).await;
    let fetch = next_call(&mut peer, "_a24/net/fetch").await;
    respond(
        &mut peer,
        &fetch,
        json!({"status":200,"body":issue(json!([feed_item("w1","world")]), json!([]))}),
    )
    .await;
    let model = next_call(&mut peer, "_a24/model/complete").await;
    agent24_os_sdk::testing::respond_error(
        &mut peer,
        &model,
        -32003,
        "forbidden",
        "private detail",
    )
    .await;
    let p = terminal(&app, DATE, "failed").await;
    assert_eq!(p["error"], "model_unavailable");
    assert!(!p.to_string().contains("private detail"));
}

#[tokio::test]
async fn cancel_is_date_scoped_human_only_and_idempotent() {
    let (app, mut peer) = app_with_kernel().await;
    start(&app).await;
    next_call(&mut peer, "_a24/net/fetch").await;
    let denied = app
        .clone()
        .oneshot(automation_req(
            "POST",
            "/briefings/cancel",
            json!({"date":DATE}),
        ))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    for body in [json!({}), json!({"date":"2026-02-30"})] {
        let resp = app
            .clone()
            .oneshot(human_req("POST", "/briefings/cancel", body))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
    cancel(&app, "2026-12-05", "not_running").await;
    assert_eq!(progress(&app).await["stage"], "fetching");
    cancel(&app, DATE, "cancelled").await;
    cancel(&app, DATE, "not_running").await;
    assert_eq!(
        terminal(&app, DATE, "cancelled").await["error"],
        "cancelled"
    );
    let resp = app
        .clone()
        .oneshot(get_req(&format!("/briefings/today?date={DATE}")))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let retry = start_generate(&app, generate_body(DATE, vec![]))
        .await
        .unwrap();
    assert_eq!(retry.status(), StatusCode::OK);
    assert_eq!(progress(&app).await["stage"], "done");
}

#[tokio::test]
async fn cancel_during_distillation_keeps_the_previous_issue() {
    let (app, mut peer) = app_with_kernel().await;
    let original = body_json(
        start_generate(&app, generate_body(DATE, vec![]))
            .await
            .unwrap(),
    )
    .await;
    start(&app).await;
    let fetch = next_call(&mut peer, "_a24/net/fetch").await;
    respond(
        &mut peer,
        &fetch,
        json!({"status":200,"body":issue(json!([feed_item("w1","world")]), json!([]))}),
    )
    .await;
    let model = next_call(&mut peer, "_a24/model/complete").await;
    cancel(&app, DATE, "cancelled").await;
    reply_to_model(&mut peer, &model).await;
    terminal(&app, DATE, "cancelled").await;
    assert_eq!(today(&app).await, original);
}

#[tokio::test]
async fn startup_cancels_interrupted_runs_and_fences_late_saves() {
    let store = Sin90Store::open_memory().await.unwrap();
    assert!(store.begin_briefing(DATE, "old").await.unwrap());
    assert!(store.distilling_briefing("old", 0, &[], &[]).await.unwrap());
    assert!(store.begin_briefing("2026-12-05", "fetch").await.unwrap());
    store.initialize_data().await.unwrap();
    let state = Sin90State::new(
        store.clone(),
        Arc::new(RecordingSink::default()),
        ActorKeys {
            human: HUMAN.into(),
            automation: AUTOMATION.into(),
        },
    );
    let app = router(state, false);
    terminal(&app, DATE, "cancelled").await;
    terminal(&app, "2026-12-05", "cancelled").await;
    let retry = start_generate(&app, generate_body(DATE, vec![]))
        .await
        .unwrap();
    let b = serde_json::from_value(body_json(retry).await).unwrap();
    assert!(!store.finish_briefing("old", &b).await.unwrap());
    assert_eq!(progress(&app).await["stage"], "done");
}
