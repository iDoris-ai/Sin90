//! `/player` routes. Request and response shapes are what the Agent24 desktop expects.
//!
//! Failures use the same `{"error":{"code","message"}}` envelope as the
//! other handlers. A player that cannot open the sound card still returns
//! `200` with `state: stopped` and `error: audio_unavailable`.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;

use crate::player::{CommandError, PlayMode};

use super::state::Sin90State;
use super::{error_response, parse};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LibraryBody {
    dir: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModeBody {
    mode: PlayMode,
}

pub(super) async fn get(State(state): State<Sin90State>) -> Response {
    Json(state.player.snapshot()).into_response()
}

pub(super) async fn library(
    State(state): State<Sin90State>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(response) = require_json(&headers) {
        return response;
    }
    let req: LibraryBody = match parse(&body, "player library") {
        Ok(req) => req,
        Err(response) => return response,
    };
    match state.player.set_library(&req.dir) {
        Ok(snapshot) => Json(snapshot).into_response(),
        Err(err) => library_error(err),
    }
}

pub(super) async fn play(State(state): State<Sin90State>) -> Response {
    match state.player.play() {
        Ok(snapshot) => Json(snapshot).into_response(),
        Err(CommandError::NoLibrary) => error_response(
            StatusCode::CONFLICT,
            "no_library",
            "no music directory has been chosen",
        ),
        Err(err) => library_error(err),
    }
}

pub(super) async fn pause(State(state): State<Sin90State>) -> Response {
    Json(state.player.pause()).into_response()
}

pub(super) async fn next(State(state): State<Sin90State>) -> Response {
    Json(state.player.next()).into_response()
}

pub(super) async fn mode(
    State(state): State<Sin90State>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(response) = require_json(&headers) {
        return response;
    }
    let req: ModeBody = match parse(&body, "player mode") {
        Ok(req) => req,
        Err(response) => return response,
    };
    Json(state.player.set_mode(req.mode)).into_response()
}

/// Standalone pages can post a JSON body as `text/plain`. Player routes that
/// read a body only accept `application/json`.
fn require_json(headers: &HeaderMap) -> Option<Response> {
    let json = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"));
    if json {
        None
    } else {
        Some(error_response(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "content-type must be application/json",
        ))
    }
}

fn library_error(err: CommandError) -> Response {
    match err {
        CommandError::NoLibrary => error_response(
            StatusCode::CONFLICT,
            "no_library",
            "no music directory has been chosen",
        ),
        CommandError::DirUnreadable(detail) => error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "dir_unreadable",
            &format!("cannot read music directory: {detail}"),
        ),
        CommandError::NoTracks => error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "no_tracks",
            "music directory contains no mp3 files",
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::Value;
    use tower::ServiceExt;

    use crate::http::{router, ActorKeys, NullEventSink, Sin90State};
    use crate::store::Sin90Store;

    async fn app() -> axum::Router {
        let store = Sin90Store::open_memory().await.unwrap();
        let state = Sin90State::new(
            store,
            Arc::new(NullEventSink),
            ActorKeys {
                human: "h".into(),
                automation: "a".into(),
            },
        );
        router(state, false)
    }

    async fn json_of(response: axum::response::Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn post(uri: &str, body: Option<Value>) -> Request<Body> {
        let mut builder = Request::builder().method("POST").uri(uri);
        let body = match body {
            Some(value) => {
                builder = builder.header("content-type", "application/json");
                Body::from(value.to_string())
            }
            None => Body::empty(),
        };
        builder.body(body).unwrap()
    }

    #[tokio::test]
    async fn play_without_a_directory_is_409() {
        let app = app().await;
        let response = app
            .clone()
            .oneshot(post("/player/play", None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let body = json_of(response).await;
        assert_eq!(body["error"]["code"], "no_library");
        assert!(body["error"]["message"].is_string());
    }

    #[tokio::test]
    async fn an_unreadable_directory_is_422() {
        let app = app().await;
        let missing =
            std::env::temp_dir().join(format!("sin90-http-missing-{}", crate::core::ulid()));
        let response = app
            .oneshot(post(
                "/player/library",
                Some(serde_json::json!({ "dir": missing })),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = json_of(response).await;
        assert_eq!(body["error"]["code"], "dir_unreadable");
    }

    #[tokio::test]
    async fn a_non_json_content_type_is_415() {
        let app = app().await;
        let request = Request::builder()
            .method("POST")
            .uri("/player/library")
            .header("content-type", "text/plain")
            .body(Body::from(r#"{"dir":"/tmp/music"}"#))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        let body = json_of(response).await;
        assert_eq!(body["error"]["code"], "unsupported_media_type");
    }

    #[tokio::test]
    async fn a_directory_without_mp3_is_422() {
        let app = app().await;
        let empty = std::env::temp_dir().join(format!("sin90-http-empty-{}", crate::core::ulid()));
        std::fs::create_dir_all(&empty).unwrap();
        let response = app
            .oneshot(post(
                "/player/library",
                Some(serde_json::json!({ "dir": empty })),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = json_of(response).await;
        assert_eq!(body["error"]["code"], "no_tracks");
        let _ = std::fs::remove_dir_all(&empty);
    }
}
