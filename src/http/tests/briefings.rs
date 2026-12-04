//! HTTP contracts for the briefing routes (issue #102, contract 取稿方式 A):
//! `POST /briefings/generate`, `GET /briefings/today`, `POST /briefings/heard`.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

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
        .oneshot(human_req(
            "POST",
            "/briefings/generate",
            generate_body(DATE, vec![item("a")]),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(body_json(resp).await["error"]["code"], "invalid_output");
}

#[tokio::test]
async fn briefing_generate_model_failure_is_502() {
    let (app, _caller) = app_with_model(Err(ModelFailure::Unavailable {
        retryable: true,
        cause: crate::ai::UnavailableCause::NoProvider,
    }))
    .await;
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
