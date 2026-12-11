use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::routing::get;
use axum::Router;
use cadri_core::auth::{NoAuth, TokenAuth};
use cadri_core::{db, router, ApiError, AuthFuture, Authenticated, Authenticator, Identity};
use serde_json::{json, Value};
use tower::ServiceExt;

struct OrgHeaderAuth;

impl Authenticator for OrgHeaderAuth {
    fn mode(&self) -> &'static str {
        "test"
    }

    fn authenticate<'a>(&'a self, headers: &'a HeaderMap) -> AuthFuture<'a> {
        Box::pin(async move {
            let org = headers
                .get("x-test-org")
                .and_then(|value| value.to_str().ok())
                .ok_or_else(ApiError::unauthorized)?;
            let user = headers
                .get("x-test-user")
                .and_then(|value| value.to_str().ok())
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("user-{org}"));
            let mut response_headers = HeaderMap::new();
            response_headers.insert(header::SET_COOKIE, HeaderValue::from_static("seen=1"));
            Ok(Authenticated {
                identity: Identity {
                    user_id: user,
                    email: None,
                    org_id: org.to_string(),
                    org_name: None,
                },
                headers: response_headers,
            })
        })
    }
}

fn app(auth: Arc<dyn Authenticator>) -> Router {
    router(db::open_in_memory().unwrap(), auth, None)
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, headers, body)
}

async fn send_text(app: &Router, request: Request<Body>) -> (StatusCode, String) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

fn get_request(path: &str, headers: &[(&str, &str)]) -> Request<Body> {
    let mut builder = Request::builder().uri(path);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(Body::empty()).unwrap()
}

fn post_json(path: &str, body: &Value, headers: &[(&str, &str)]) -> Request<Body> {
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(Body::from(body.to_string())).unwrap()
}

async fn create_team_project(app: &Router, headers: &[(&str, &str)]) -> String {
    let (status, _, body) = send(
        app,
        post_json(
            "/api/projects",
            &json!({"name": "demo", "visibility": "team"}),
            headers,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["project_id"].as_str().expect("project_id").to_string()
}

fn with_project(path: &str, project_id: &str) -> String {
    if path.contains('?') {
        format!("{path}&project={project_id}")
    } else {
        format!("{path}?project={project_id}")
    }
}

fn post_session(session_id: &str, content: &str, headers: &[(&str, &str)]) -> Request<Body> {
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri("/api/sessions")
        .header(header::CONTENT_TYPE, "application/json");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder
        .body(Body::from(
            json!({ "session_id": session_id, "content": content }).to_string(),
        ))
        .unwrap()
}

#[tokio::test]
async fn healthz_reports_ok_without_auth() {
    let app = app(Arc::new(TokenAuth::new("secret")));
    let (status, _, body) = send(&app, get_request("/healthz", &[])).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "status": "ok" }));
}

#[tokio::test]
async fn metrics_record_http_and_page_load_without_raw_ids() {
    let app = app(Arc::new(TokenAuth::new("secret")));
    let (status, _, _) = send(&app, get_request("/healthz", &[])).await;
    assert_eq!(status, StatusCode::OK);

    let (status, _, _) = send(
        &app,
        post_json(
            "/api/telemetry/page",
            &json!({ "page": "/", "duration_ms": 1500 }),
            &[],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, _, _) = send(
        &app,
        post_json(
            "/api/telemetry/page",
            &json!({ "page": "/team/org_secret/user@example.com", "duration_ms": 20 }),
            &[],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, _, _) = send(&app, get_request("/api/repos/my-repo-name", &[])).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _, _) = send(&app, get_request("/api/memories", &[])).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, body) = send_text(&app, get_request("/metrics", &[])).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("cadri_http_request_duration_seconds_bucket"));
    assert!(body.contains("cadri_http_requests_total"));
    assert!(body.contains("route=\"/healthz\""));
    assert!(body.contains("route=\"/api/memories\""));
    assert!(body.contains("status_class=\"2xx\""));
    assert!(body.contains("status_class=\"4xx\""));
    assert!(body.contains("cadri_page_load_duration_seconds_bucket"));
    assert!(body.contains("page=\"/\""));
    assert!(body.contains("page=\"other\""));
    assert!(!body.contains("my-repo-name"));
    assert!(!body.contains("user@example.com"));
    assert!(!body.contains("org_secret"));

    let (status, _, _) = send(
        &app,
        post_json(
            "/api/telemetry/client",
            &json!({ "path": "/api/sessions/secret-session", "duration_ms": 40 }),
            &[],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = send(
        &app,
        post_json(
            "/api/telemetry/plugin/failure",
            &json!({
                "command": "memory_push",
                "status": 404,
                "error": "client_error",
                "reason": "not-a-real-reason",
                "recovery": "private command"
            }),
            &[],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = send(
        &app,
        post_json(
            "/api/telemetry/client",
            &json!({ "path": "/api/telemetry/page", "duration_ms": 1 }),
            &[],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = send(
        &app,
        post_json(
            "/api/telemetry/plugin",
            &json!({ "command": "memory_push", "duration_ms": 12 }),
            &[],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = send(
        &app,
        post_json(
            "/api/telemetry/plugin",
            &json!({ "command": "user@example.com", "duration_ms": 12 }),
            &[],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = send(
        &app,
        post_json(
            "/api/telemetry/plugin",
            &json!({ "command": "memory_push", "duration_ms": 12 }),
            &[("x-cadri-plugin-version", "0.3.0")],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = send(
        &app,
        post_json(
            "/api/telemetry/plugin",
            &json!({ "command": "memory_push", "duration_ms": 12 }),
            &[("x-cadri-plugin-version", "user@example.com")],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = send(
        &app,
        post_json(
            "/api/telemetry/plugin/failure",
            &json!({ "command": "upload", "status": 401, "error": "unauthorized" }),
            &[("x-cadri-plugin-version", "0.3.0")],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = send(
        &app,
        post_json(
            "/api/telemetry/plugin/failure",
            &json!({ "command": "refresh", "status": null, "error": "user@example.com" }),
            &[("x-cadri-synthetic", "1")],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = send(
        &app,
        post_json(
            "/api/telemetry/plugin/failure",
            &json!({
                "command": "memory_push",
                "status": null,
                "error": "network",
                "reason": "offline_queued",
                "recovery": "automatic_retry"
            }),
            &[("x-cadri-plugin-version", "0.3.1")],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = send(
        &app,
        post_json(
            "/api/telemetry/plugin/failure",
            &json!({ "command": "rm -rf", "status": 500, "error": "server_error" }),
            &[],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, body) = send_text(&app, get_request("/metrics", &[])).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(
        "cadri_plugin_failures_total{command=\"upload\",error=\"unauthorized\",reason=\"other\",status_class=\"4xx\",synthetic=\"false\",version=\"0.3.0\"} 1"
    ));
    assert!(body.contains(
        "cadri_plugin_failures_total{command=\"refresh\",error=\"other\",reason=\"other\",status_class=\"network\",synthetic=\"true\",version=\"unknown\"} 1"
    ));
    assert!(body.contains(
        "cadri_plugin_failures_total{command=\"memory_push\",error=\"client_error\",reason=\"other\",status_class=\"4xx\",synthetic=\"false\",version=\"unknown\"} 1"
    ));
    assert!(body.contains(
        "cadri_plugin_failures_total{command=\"memory_push\",error=\"network\",reason=\"offline_queued\",status_class=\"network\",synthetic=\"false\",version=\"0.3.1\"} 1"
    ));
    assert!(body.contains("cadri_synthetic_upload_last_success_timestamp_seconds 1"));
    assert!(body.contains("cadri_http_in_flight "));
    assert!(body.contains("cadri_client_request_duration_seconds_bucket"));
    assert!(body.contains("route=\"/api/sessions/{session_id}\""));
    assert!(body.contains("cadri_plugin_duration_seconds_bucket"));
    assert!(body.contains("command=\"memory_push\""));
    assert!(body.contains("cadri_plugin_requests_total"));
    assert!(body.contains("version=\"0.3.0\""));
    assert!(body.contains("version=\"unknown\""));
    assert!(body.contains("version=\"other\""));
    assert!(!body.contains("secret-session"));
    assert!(!body.contains("user@example.com"));
    assert!(!body.contains("private command"));
}

#[tokio::test]
async fn auth_config_reports_the_mode() {
    let (_, _, body) = send(&app(Arc::new(NoAuth)), get_request("/api/auth/config", &[])).await;
    assert_eq!(body, json!({ "mode": "none" }));
    let (status, _, body) = send(
        &app(Arc::new(TokenAuth::new("secret"))),
        get_request("/api/auth/config", &[]),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "mode": "token" }));
}

#[tokio::test]
async fn no_auth_uses_the_default_org() {
    let app = app(Arc::new(NoAuth));
    let (status, _, body) = send(&app, get_request("/api/me", &[])).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({ "user_id": "default", "email": null, "org_id": "default", "org_name": null })
    );

    let (status, _, stored) = send(&app, post_session("s1", "hello", &[])).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(stored["session_id"], "s1");
    assert_eq!(stored["preview"], "hello");
    assert!(stored.get("content").is_none());
    assert!(stored["bytes"].as_u64().unwrap() < 128);
    let (_, _, listed) = send(&app, get_request("/api/sessions", &[])).await;
    assert_eq!(listed.as_array().unwrap().len(), 1);
    let (_, _, aliased) = send(&app, get_request("/api/transcripts", &[])).await;
    assert_eq!(aliased, listed);
}

#[tokio::test]
async fn token_auth_rejects_missing_and_wrong_tokens() {
    let app = app(Arc::new(TokenAuth::new("secret")));
    for headers in [
        vec![],
        vec![("authorization", "Bearer wrong")],
        vec![("authorization", "Basic secret")],
    ] {
        for request in [
            get_request("/api/sessions", &headers),
            get_request("/api/me", &headers),
            post_session("s1", "x", &headers),
        ] {
            let (status, _, body) = send(&app, request).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert_eq!(body, json!({ "error": "unauthorized" }));
        }
    }

    let auth = [("authorization", "Bearer secret")];
    let (status, _, _) = send(&app, post_session("s1", "x", &auth)).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, listed) = send(&app, get_request("/api/sessions", &auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed[0]["session_id"], "s1");
    let (_, _, me) = send(&app, get_request("/api/me", &auth)).await;
    assert_eq!(me["org_id"], "default");
}

#[tokio::test]
async fn orgs_cannot_see_each_others_sessions() {
    let app = app(Arc::new(OrgHeaderAuth));
    let a = [("x-test-org", "org-a")];
    let b = [("x-test-org", "org-b")];
    send(&app, post_session("shared", "from a", &a)).await;
    send(&app, post_session("only-a", "a2", &a)).await;
    send(&app, post_session("shared", "from b", &b)).await;

    let (_, _, listed_a) = send(&app, get_request("/api/sessions", &a)).await;
    let (_, _, listed_b) = send(&app, get_request("/api/sessions", &b)).await;
    let ids = |listed: &Value| -> Vec<String> {
        let mut ids: Vec<String> = listed
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                assert!(
                    t.get("content").is_none() || t["content"].is_null(),
                    "list must omit Layer A content: {t}"
                );
                format!("{}={}", t["session_id"], t["preview"])
            })
            .collect();
        // Rows written in the same second share updated_at, so list order is not stable.
        ids.sort();
        ids
    };
    assert_eq!(
        ids(&listed_a),
        vec![r#""only-a"="a2""#, r#""shared"="from a""#]
    );
    assert_eq!(ids(&listed_b), vec![r#""shared"="from b""#]);
}

#[tokio::test]
async fn mid_turn_transcript_uploads_update_one_session() {
    let app = app(Arc::new(NoAuth));
    let init = r#"{"type":"user","message":{"role":"user","content":"fix the login"},"timestamp":"2026-10-07T18:00:00.000Z"}"#;
    let reply = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Reading auth.rs."}]},"timestamp":"2026-10-07T18:01:00.000Z"}"#;
    let finished = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","name":"Read"},{"type":"text","text":"Fixed the session check."}]},"timestamp":"2026-10-07T18:02:00.000Z"}"#;
    let mid = format!("{init}\n{reply}");
    let later = format!("{mid}\n{finished}");

    let upload = |path: &str, body: Value| post_json(path, &body, &[]);
    let (status, _, started) = send(
        &app,
        upload(
            "/api/sessions",
            json!({
                "thread_id": "sess-live",
                "session_id": "sess-live",
                "content": init,
                "hook_event": "SessionStart",
                "harness": "claude_code"
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{started}");
    assert_eq!(started["session_id"], "sess-live");
    assert_eq!(started["user_turns"], 1);
    assert_eq!(started["assistant_turns"], 0);

    let (status, _, detail) = send(&app, get_request("/api/sessions/sess-live", &[])).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(
        detail["messages"],
        json!([{ "role": "user", "text": "fix the login", "at": "2026-10-07T18:00:00.000Z" }])
    );
    assert!(detail.get("content").is_none());

    let (status, _, grown) = send(
        &app,
        upload(
            "/api/sessions",
            json!({
                "session_id": "sess-live",
                "content": mid,
                "hook_event": "Stop",
                "harness": "claude_code"
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{grown}");
    assert_eq!(grown["created_at"], started["created_at"]);
    assert_eq!(grown["assistant_turns"], 1);
    assert_eq!(grown["hook_event"], "Stop");

    let (_, _, listed) = send(&app, get_request("/api/sessions", &[])).await;
    let rows = listed.as_array().unwrap();
    assert_eq!(
        rows.len(),
        1,
        "mid-turn upload must not add a list entry: {listed}"
    );
    assert_eq!(rows[0]["session_id"], "sess-live");
    assert_eq!(rows[0]["created_at"], started["created_at"]);
    assert!(rows[0]["bytes"].as_u64().unwrap() < mid.len() as u64);
    assert_eq!(rows[0]["event_count"], 2);
    assert!(rows[0].get("content").is_none());

    let (status, _, detail) = send(&app, get_request("/api/sessions/sess-live", &[])).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(
        detail["messages"],
        json!([
            { "role": "user", "text": "fix the login", "at": "2026-10-07T18:00:00.000Z" },
            { "role": "assistant", "text": "Reading auth.rs.", "at": "2026-10-07T18:01:00.000Z" }
        ])
    );

    let (status, _, finished_row) = send(
        &app,
        upload(
            "/api/transcripts",
            json!({
                "thread_id": "sess-live",
                "content": later,
                "hook_event": "Stop",
                "harness": "cursor"
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{finished_row}");
    assert_eq!(finished_row["created_at"], started["created_at"]);
    assert_eq!(finished_row["tool_call_count"], 1);
    assert!(finished_row["bytes"].as_u64().unwrap() < later.len() as u64);

    let (_, _, listed) = send(&app, get_request("/api/transcripts", &[])).await;
    assert_eq!(
        listed.as_array().unwrap().len(),
        1,
        "transcript alias must update the same session: {listed}"
    );
    assert_eq!(listed[0]["session_id"], "sess-live");
    assert!(listed[0]["bytes"].as_u64().unwrap() < later.len() as u64);
    assert_eq!(listed[0]["tool_call_count"], 1);
    assert_eq!(listed[0]["prompt"], "fix the login");

    let (status, _, detail) = send(&app, get_request("/api/sessions/sess-live", &[])).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(
        detail["messages"],
        json!([
            { "role": "user", "text": "fix the login", "at": "2026-10-07T18:00:00.000Z" },
            {
                "role": "assistant",
                "text": "Fixed the session check.",
                "notes": ["Reading auth.rs."],
                "at": "2026-10-07T18:01:00.000Z"
            }
        ])
    );
    assert_eq!(
        detail["tool_calls"],
        json!([{ "name": "Read", "at": "2026-10-07T18:02:00.000Z" }])
    );
    assert!(detail.get("content").is_none());

    let (status, _, _) = send(
        &app,
        upload(
            "/api/sessions",
            json!({
                "thread_id": "sess-other",
                "content": r#"{"type":"user","message":{"role":"user","content":"other work"},"timestamp":"2026-10-07T19:00:00.000Z"}"#,
                "hook_event": "Stop",
                "harness": "cursor"
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (_, _, listed) = send(&app, get_request("/api/sessions", &[])).await;
    let mut ids: Vec<_> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["session_id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    assert_eq!(
        ids,
        vec!["sess-live".to_string(), "sess-other".to_string()],
        "a new session is a second list entry; the mid-turn upload is not"
    );
    let live = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["session_id"] == "sess-live")
        .unwrap();
    assert!(live["bytes"].as_u64().unwrap() < later.len() as u64);
    assert_eq!(live["tool_call_count"], 1);

    let (status, _, detail) = send(&app, get_request("/api/sessions/sess-live", &[])).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["messages"][1]["text"], "Fixed the session check.");
}

#[tokio::test]
async fn authenticator_headers_are_added_to_the_response() {
    let app = app(Arc::new(OrgHeaderAuth));
    let (status, headers, body) = send(&app, get_request("/api/me", &[("x-test-org", "o")])).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["user_id"], "user-o");
    assert_eq!(headers.get(header::SET_COOKIE).unwrap(), "seen=1");
}

#[tokio::test]
async fn errors_are_json() {
    let app = app(Arc::new(NoAuth));
    let (status, _, body) = send(&app, get_request("/nope", &[])).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body["error"].is_string());

    let (status, _, body) = send(&app, post_session("", "x", &[])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, json!({ "error": "session_id is required" }));

    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/sessions")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{not json"))
        .unwrap();
    let (status, _, body) = send(&app, request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].is_string());
}

#[tokio::test]
async fn a_session_over_32_mib_is_stored_instead_of_rejected() {
    // nginx used to answer 413 for this size and close the socket. The session
    // route now accepts it and the transcript is cut down before it is parsed.
    let app = app(Arc::new(NoAuth));
    let (status, _, body) = send(&app, post_session("big", &"x".repeat(33 << 20), &[])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["session_id"], "big");
}

#[tokio::test]
async fn extra_routes_are_merged_without_auth() {
    let extra = Router::new().route("/auth/ping", get(|| async { "pong" }));
    let app = router(
        db::open_in_memory().unwrap(),
        Arc::new(TokenAuth::new("secret")),
        Some(extra),
    );
    let response = app.oneshot(get_request("/auth/ping", &[])).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn team_memory_requires_a_project() {
    let app = app(Arc::new(OrgHeaderAuth));
    let a = [("x-test-org", "org-a"), ("x-test-user", "ada")];
    let (status, _, body) = send(&app, get_request("/api/memories", &a)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "project_required");
    let (status, _, body) = send(&app, get_request("/api/memories/tree", &a)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "project_required");
}

#[tokio::test]
async fn sessions_follow_project_visibility() {
    let app = app(Arc::new(OrgHeaderAuth));
    let ada = [("x-test-org", "org-a"), ("x-test-user", "ada")];
    let sam = [("x-test-org", "org-a"), ("x-test-user", "sam")];
    let team = create_team_project(&app, &ada).await;
    let (status, _, private) = send(
        &app,
        post_json(
            "/api/projects",
            &json!({"name": "secret", "visibility": "private"}),
            &ada,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{private}");
    let private_id = private["project_id"].as_str().unwrap();

    let (status, _, _) = send(
        &app,
        post_json(
            "/api/sessions",
            &json!({
                "session_id": "sess-team",
                "content": "team work",
                "project_id": team,
            }),
            &ada,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = send(
        &app,
        post_json(
            "/api/sessions",
            &json!({
                "session_id": "sess-private",
                "content": "private work",
                "project_id": private_id,
            }),
            &ada,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = send(
        &app,
        post_json(
            "/api/sessions",
            &json!({
                "session_id": "sess-unbound",
                "content": "no project yet",
            }),
            &ada,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let ids = |body: &Value| -> Vec<String> {
        body.as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row["session_id"].as_str().map(str::to_string))
            .collect()
    };

    let (_, _, ada_list) = send(&app, get_request("/api/sessions", &ada)).await;
    let ada_ids = ids(&ada_list);
    assert!(ada_ids.contains(&"sess-team".into()), "{ada_list}");
    assert!(ada_ids.contains(&"sess-private".into()), "{ada_list}");
    assert!(ada_ids.contains(&"sess-unbound".into()), "{ada_list}");

    let (_, _, sam_list) = send(&app, get_request("/api/sessions", &sam)).await;
    let sam_ids = ids(&sam_list);
    assert!(sam_ids.contains(&"sess-team".into()), "{sam_list}");
    assert!(
        !sam_ids.contains(&"sess-private".into()),
        "sam saw private project session: {sam_list}"
    );
    assert!(
        !sam_ids.contains(&"sess-unbound".into()),
        "sam saw unbound session owned by ada: {sam_list}"
    );

    let (status, _, _) = send(&app, get_request("/api/sessions/sess-team", &sam)).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, body) = send(&app, get_request("/api/sessions/sess-private", &sam)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, _, body) = send(&app, get_request("/api/sessions/sess-unbound", &sam)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // Inviting sam onto the private project reveals that session.
    let (status, _, _) = send(
        &app,
        post_json(
            &format!("/api/projects/{private_id}/members"),
            &json!({"user_id": "sam", "role": "member"}),
            &ada,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, _, sam_list) = send(&app, get_request("/api/sessions", &sam)).await;
    let sam_ids = ids(&sam_list);
    assert!(sam_ids.contains(&"sess-private".into()), "{sam_list}");
    let (status, _, _) = send(&app, get_request("/api/sessions/sess-private", &sam)).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn private_project_team_book_is_hidden_from_non_members() {
    let app = app(Arc::new(OrgHeaderAuth));
    let owner = [("x-test-org", "org-a"), ("x-test-user", "ada")];
    let other = [("x-test-org", "org-a"), ("x-test-user", "sam")];
    let (status, _, created) = send(
        &app,
        post_json(
            "/api/projects",
            &json!({"name": "secret", "visibility": "private"}),
            &owner,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let project = created["project_id"].as_str().unwrap();
    let path = with_project("/api/memories/commits", project);
    let (status, _, saved) = send(
        &app,
        post_json(
            &path,
            &json!({
                "message": "private note",
                "changes": [{ "op": "write", "path": "secret.md", "content": "nope" }]
            }),
            &owner,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let (status, _, body) = send(
        &app,
        get_request(&with_project("/api/memories", project), &other),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "project_forbidden");
    let (status, _, body) = send(
        &app,
        get_request(&with_project("/api/memories", project), &owner),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["files"][0]["path"], "secret.md");
}

#[tokio::test]
async fn team_visibility_project_book_is_shared_in_the_org() {
    let app = app(Arc::new(OrgHeaderAuth));
    let ada = [("x-test-org", "org-a"), ("x-test-user", "ada")];
    let sam = [("x-test-org", "org-a"), ("x-test-user", "sam")];
    let project = create_team_project(&app, &ada).await;
    let (status, _, _) = send(
        &app,
        post_json(
            &with_project("/api/memories/commits", &project),
            &json!({
                "message": "shared",
                "changes": [{ "op": "write", "path": "README.md", "content": "hi" }]
            }),
            &ada,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, body) = send(
        &app,
        get_request(&with_project("/api/memories", &project), &sam),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["files"][0]["content"], "hi");
}

#[tokio::test]
async fn memories_start_empty_and_stay_inside_the_org() {
    let app = app(Arc::new(OrgHeaderAuth));
    let a = [("x-test-org", "org-a"), ("x-test-user", "ada")];
    let b = [("x-test-org", "org-b"), ("x-test-user", "ada")];
    let project_a = create_team_project(&app, &a).await;
    let project_b = create_team_project(&app, &b).await;
    let (status, _, body) = send(
        &app,
        get_request(&with_project("/api/memories", &project_a), &a),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["files"].as_array().unwrap().len(), 0);
    assert_eq!(body["commits"].as_array().unwrap().len(), 0);

    let (status, _, saved) = send(
        &app,
        post_json(
            &with_project("/api/memories/commits", &project_a),
            &json!({
                "message": "Add a note",
                "changes": [{ "op": "write", "path": "README.md", "content": "hello" }]
            }),
            &a,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["files"][0]["path"], "README.md");
    assert_eq!(saved["files"][0]["content"], "hello");
    assert!(saved["commits"].as_array().unwrap().is_empty());
    let (_, _, blamed) = send(
        &app,
        get_request(
            &with_project("/api/memories/blame?path=README.md", &project_a),
            &a,
        ),
    )
    .await;
    let (_, _, log) = send(
        &app,
        get_request(&with_project("/api/memories/log", &project_a), &a),
    )
    .await;
    assert_eq!(blamed["blame"][0]["author"]["user_id"], "ada");
    assert_eq!(log["commits"][0]["message"], "Add a note");
    assert_eq!(blamed["blame"][0]["commit_id"], log["commits"][0]["id"]);

    let (_, _, again) = send(
        &app,
        get_request(&with_project("/api/memories/log", &project_a), &a),
    )
    .await;
    assert_eq!(again["commits"][0]["message"], "Add a note");
    let (_, _, other) = send(
        &app,
        get_request(&with_project("/api/memories", &project_b), &b),
    )
    .await;
    assert_eq!(other["files"].as_array().unwrap().len(), 0);

    let (status, _, rejected) = send(
        &app,
        post_json(
            &with_project("/api/memories/commits", &project_a),
            &json!({
                "message": "escape",
                "changes": [{ "op": "write", "path": "../secret", "content": "x" }]
            }),
            &a,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(rejected["error"], "invalid memory path");
    let (_, _, kept) = send(
        &app,
        get_request(&with_project("/api/memories", &project_a), &a),
    )
    .await;
    assert_eq!(kept["files"][0]["content"], "hello");
}

async fn commit_files(app: &Router, project_id: &str, files: &[(&str, &str)]) -> Value {
    commit_files_query(app, &format!("?project={project_id}"), files).await
}

async fn commit_files_query(app: &Router, query: &str, files: &[(&str, &str)]) -> Value {
    let changes: Vec<Value> = files
        .iter()
        .map(|(path, content)| json!({ "op": "write", "path": path, "content": content }))
        .collect();
    let (status, _, body) = send(
        app,
        post_json(
            &format!("/api/memories/commits{query}"),
            &json!({ "message": "write", "changes": changes }),
            &[],
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

#[tokio::test]
async fn the_tree_lists_blob_ids_and_opens_one_file() {
    let app = app(Arc::new(NoAuth));
    let project = create_team_project(&app, &[]).await;
    let (status, headers, empty) = send(
        &app,
        get_request(&with_project("/api/memories/tree", &project), &[]),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty["tip"], Value::Null);
    assert!(empty.get("open").is_none());
    assert_eq!(headers[header::ETAG], "\"empty\"");

    commit_files(
        &app,
        &project,
        &[
            ("b.md", "bee\n"),
            ("README.md", "# hi\n"),
            ("a/c.md", "see\n"),
        ],
    )
    .await;
    let (_, headers, tree) = send(
        &app,
        get_request(&with_project("/api/memories/tree", &project), &[]),
    )
    .await;
    let paths: Vec<&str> = tree["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["README.md", "a/c.md", "b.md"]);
    assert_eq!(tree["files"][2]["size"], 4);
    assert_eq!(tree["files"][2]["blob"].as_str().unwrap().len(), 40);
    assert_eq!(tree["open"]["path"], "README.md");
    assert_eq!(tree["open"]["content"], "# hi\n");
    assert_eq!(tree["open"]["blob"], tree["files"][0]["blob"]);
    let tip = tree["tip"].as_str().unwrap();
    assert_eq!(headers[header::ETAG], format!("\"{tip}\"").as_str());
    assert_eq!(headers[header::CACHE_CONTROL], "private, no-cache");

    let (_, _, other) = send(
        &app,
        get_request(&with_project("/api/memories/tree?open=b.md", &project), &[]),
    )
    .await;
    assert_eq!(other["open"]["path"], "b.md");
    assert_eq!(other["open"]["content"], "bee\n");
    let (_, _, missing) = send(
        &app,
        get_request(
            &with_project("/api/memories/tree?open=nope.md", &project),
            &[],
        ),
    )
    .await;
    assert_eq!(missing["open"]["path"], "README.md");
}

#[tokio::test]
async fn the_tree_without_a_readme_opens_the_first_file() {
    let app = app(Arc::new(NoAuth));
    let project = create_team_project(&app, &[]).await;
    commit_files(&app, &project, &[("z.md", "zed\n"), ("m.md", "em\n")]).await;
    let (_, _, tree) = send(
        &app,
        get_request(&with_project("/api/memories/tree", &project), &[]),
    )
    .await;
    assert_eq!(tree["open"]["path"], "m.md");
}

#[tokio::test]
async fn the_tree_and_tip_answer_304_for_a_matching_etag() {
    let app = app(Arc::new(NoAuth));
    let project = create_team_project(&app, &[]).await;
    commit_files(&app, &project, &[("a.md", "a\n")]).await;
    for path in [
        with_project("/api/memories/tree", &project),
        with_project("/api/memories/tip", &project),
    ] {
        let (_, headers, _) = send(&app, get_request(&path, &[])).await;
        let etag = headers[header::ETAG].to_str().unwrap().to_string();
        let (status, headers, body) = send(
            &app,
            get_request(&path, &[("if-none-match", etag.as_str())]),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_MODIFIED, "{path}");
        assert_eq!(body, Value::Null);
        assert_eq!(headers[header::ETAG].to_str().unwrap(), etag);
        let (status, _, _) = send(&app, get_request(&path, &[("if-none-match", "\"old\"")])).await;
        assert_eq!(status, StatusCode::OK, "{path}");
    }
}

#[tokio::test]
async fn a_blob_returns_exact_text_and_is_cacheable_forever() {
    let app = app(Arc::new(NoAuth));
    let project = create_team_project(&app, &[]).await;
    let text = "line one\n\n  caf\u{e9} \u{1f600}\nno newline";
    commit_files(&app, &project, &[("a.md", text)]).await;
    let (_, _, tree) = send(
        &app,
        get_request(&with_project("/api/memories/tree", &project), &[]),
    )
    .await;
    let sha = tree["files"][0]["blob"].as_str().unwrap();
    let response = app
        .clone()
        .oneshot(get_request(
            &with_project(&format!("/api/memories/blob/{sha}"), &project),
            &[],
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers().clone();
    assert_eq!(headers[header::CONTENT_TYPE], "text/plain; charset=utf-8");
    assert_eq!(
        headers[header::CACHE_CONTROL],
        "private, max-age=31536000, immutable"
    );
    assert_eq!(headers[header::ETAG], format!("\"{sha}\"").as_str());
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(bytes.as_ref(), text.as_bytes());
}

#[tokio::test]
async fn a_blob_outside_this_book_or_malformed_is_rejected() {
    let app = app(Arc::new(OrgHeaderAuth));
    let a = [("x-test-org", "org-a"), ("x-test-user", "ada")];
    let b = [("x-test-org", "org-b"), ("x-test-user", "ada")];
    let project = create_team_project(&app, &a).await;
    commit_files_as(&app, &a, &project, &[("a.md", "only in a\n")]).await;
    let (_, _, tree) = send(
        &app,
        get_request(&with_project("/api/memories/tree", &project), &a),
    )
    .await;
    let sha = tree["files"][0]["blob"].as_str().unwrap().to_string();
    let path = with_project(&format!("/api/memories/blob/{sha}"), &project);
    let (status, _) = send_text(&app, get_request(&path, &a)).await;
    assert_eq!(status, StatusCode::OK);
    let project_b = create_team_project(&app, &b).await;
    let (status, _, _) = send(
        &app,
        get_request(
            &with_project(&format!("/api/memories/blob/{sha}"), &project_b),
            &b,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let absent = "0".repeat(40);
    let (status, _, _) = send(
        &app,
        get_request(
            &with_project(&format!("/api/memories/blob/{absent}"), &project),
            &a,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    for bad in ["abc", &sha.to_uppercase(), &format!("{}g", &sha[..39])] {
        let (status, _, _) = send(
            &app,
            get_request(
                &with_project(&format!("/api/memories/blob/{bad}"), &project),
                &a,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }
}

async fn commit_files_as(
    app: &Router,
    headers: &[(&str, &str)],
    project_id: &str,
    files: &[(&str, &str)],
) {
    let changes: Vec<Value> = files
        .iter()
        .map(|(path, content)| json!({ "op": "write", "path": path, "content": content }))
        .collect();
    let (status, _, body) = send(
        app,
        post_json(
            &with_project("/api/memories/commits", project_id),
            &json!({ "message": "write", "changes": changes }),
            headers,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn the_tip_changes_after_a_commit_and_a_tree_view_commit_returns_the_tree() {
    let app = app(Arc::new(NoAuth));
    let project = create_team_project(&app, &[]).await;
    let (_, headers, first) = send(
        &app,
        get_request(&with_project("/api/memories/tip", &project), &[]),
    )
    .await;
    assert_eq!(first["tip"], Value::Null);
    assert_eq!(first["seq"], 0);
    assert_eq!(headers[header::CACHE_CONTROL], "no-cache");

    commit_files(&app, &project, &[("a.md", "one\n")]).await;
    let (_, _, second) = send(
        &app,
        get_request(&with_project("/api/memories/tip", &project), &[]),
    )
    .await;
    let tip = second["tip"].as_str().unwrap().to_string();

    let tree = commit_files_query(
        &app,
        &format!("?project={project}&view=tree"),
        &[("a.md", "two\n")],
    )
    .await;
    assert!(tree.get("commits").is_none());
    assert_eq!(tree["files"][0]["path"], "a.md");
    assert_eq!(tree["files"][0]["size"], 4);
    assert!(tree.get("open").is_none());
    assert_ne!(tree["tip"].as_str().unwrap(), tip);
    let (_, _, third) = send(
        &app,
        get_request(&with_project("/api/memories/tip", &project), &[]),
    )
    .await;
    assert_eq!(third["tip"], tree["tip"]);

    let legacy = commit_files(&app, &project, &[("b.md", "x\n")]).await;
    assert_eq!(legacy["files"][1]["content"], "x\n");
}

#[tokio::test]
async fn personal_memories_are_a_separate_book() {
    let app = app(Arc::new(OrgHeaderAuth));
    let ada = [("x-test-org", "org-a"), ("x-test-user", "ada")];
    let sam = [("x-test-org", "org-a"), ("x-test-user", "sam")];
    let other = [("x-test-org", "org-b"), ("x-test-user", "ada")];

    let (status, _, body) = send(&app, get_request("/api/memories?scope=personal", &ada)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["files"].as_array().unwrap().len(), 0);
    assert_eq!(body["commits"].as_array().unwrap().len(), 0);

    let note = json!({
        "message": "Upload notes.md",
        "changes": [{ "op": "write", "path": "notes.md", "content": "hello" }]
    });
    let (status, _, saved) = send(
        &app,
        post_json("/api/memories/commits?scope=personal", &note, &ada),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["files"][0]["path"], "notes.md");

    let project = create_team_project(&app, &ada).await;
    let (_, _, team) = send(
        &app,
        get_request(&with_project("/api/memories", &project), &ada),
    )
    .await;
    assert_eq!(team["files"].as_array().unwrap().len(), 0);
    let (_, _, team_named) = send(
        &app,
        get_request(&with_project("/api/memories?scope=team", &project), &ada),
    )
    .await;
    assert_eq!(team_named["files"].as_array().unwrap().len(), 0);

    let (_, _, sam_book) = send(&app, get_request("/api/memories?scope=personal", &sam)).await;
    assert_eq!(sam_book["files"].as_array().unwrap().len(), 0);
    let (_, _, ada_again) = send(&app, get_request("/api/memories?scope=personal", &ada)).await;
    assert_eq!(ada_again["files"][0]["content"], "hello");
    let (_, _, other_book) = send(&app, get_request("/api/memories?scope=personal", &other)).await;
    assert_eq!(other_book["files"].as_array().unwrap().len(), 0);

    let (status, _, emptied) = send(
        &app,
        post_json(
            "/api/memories/commits?scope=personal",
            &json!({
                "message": "Remove the note",
                "changes": [{ "op": "delete", "path": "notes.md" }]
            }),
            &sam,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(emptied["error"], "invalid memory path");

    let (status, _, rejected) = send(&app, get_request("/api/memories?scope=nope", &ada)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(rejected["error"], "invalid memory scope");

    let (status, _, rejected) = send(
        &app,
        post_json(
            "/api/memories/commits?scope=personal",
            &json!({
                "message": "escape",
                "changes": [{ "op": "write", "path": "../secret", "content": "x" }]
            }),
            &ada,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(rejected["error"], "invalid memory path");

    let (status, _, defaulted) = send(
        &app,
        post_json(
            "/api/memories/commits?scope=personal",
            &json!({ "changes": [{ "op": "write", "path": "a.md", "content": "x" }] }),
            &ada,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(defaulted["files"][0]["content"], "x");
    let (_, _, log) = send(&app, get_request("/api/memories/log?scope=personal", &ada)).await;
    assert_eq!(log["commits"][0]["message"], "Update memory");
}

async fn post_edit(app: &Router, body: Value, headers: &[(&str, &str)]) -> (StatusCode, Value) {
    let (status, _, reply) = send(
        app,
        post_json(
            "/api/memories/commits?view=tree&scope=personal",
            &body,
            headers,
        ),
    )
    .await;
    (status, reply)
}

#[tokio::test]
async fn an_edit_with_a_stale_base_touching_a_changed_file_is_a_conflict_over_http() {
    let app = app(Arc::new(OrgHeaderAuth));
    let ada = [("x-test-org", "org-a"), ("x-test-user", "ada")];
    let write =
        |path: &str, content: &str| json!({ "op": "write", "path": path, "content": content });
    let (status, seeded) = post_edit(
        &app,
        json!({ "message": "seed", "changes": [write("a.md", "1"), write("b.md", "1")] }),
        &ada,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{seeded}");
    let base = seeded["tip"].as_str().unwrap().to_string();
    assert_eq!(seeded["commit"], seeded["tip"]);
    let (status, moved) = post_edit(
        &app,
        json!({ "message": "teammate", "changes": [write("a.md", "2")], "base": base }),
        &ada,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{moved}");

    let (status, conflict) = post_edit(
        &app,
        json!({
            "message": "stale",
            "changes": [write("a.md", "3"), { "op": "delete", "path": "b.md" }],
            "base": base,
            "agent": "claude-code-7f3a"
        }),
        &ada,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict, json!({ "error": "conflict", "paths": ["a.md"] }));

    let (status, landed) = post_edit(
        &app,
        json!({ "message": "other file", "changes": [write("b.md", "3")], "base": base }),
        &ada,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{landed}");
    assert_eq!(landed["commit"], landed["tip"]);
    assert_ne!(landed["tip"], moved["tip"]);

    let (status, noop) = post_edit(
        &app,
        json!({ "changes": [write("b.md", "3")], "base": landed["tip"] }),
        &ada,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{noop}");
    assert_eq!(noop["commit"], Value::Null);
    assert_eq!(noop["tip"], landed["tip"]);

    let (status, unknown) = post_edit(
        &app,
        json!({ "changes": [write("c.md", "1")], "base": "not-a-commit" }),
        &ada,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(unknown, json!({ "error": "unknown base" }));
}

#[tokio::test]
async fn an_agent_edit_is_authored_as_a_robot_over_http() {
    let app = app(Arc::new(OrgHeaderAuth));
    let ada = [("x-test-org", "org-a"), ("x-test-user", "ada")];
    let note = |agent: &str| {
        json!({
            "message": "agent note",
            "changes": [{ "op": "write", "path": "a.md", "content": "x" }],
            "agent": agent
        })
    };
    let (status, rejected) = post_edit(&app, note("bad agent"), &ada).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(rejected["error"], "invalid agent");

    let (status, saved) = post_edit(&app, note("claude-code-7f3a"), &ada).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let (_, _, log) = send(&app, get_request("/api/memories/log?scope=personal", &ada)).await;
    assert_eq!(log["commits"].as_array().unwrap().len(), 1);
    assert_eq!(
        log["commits"][0]["author"],
        json!({ "kind": "robot", "id": "claude-code-7f3a" })
    );
    assert_eq!(log["commits"][0]["id"], saved["commit"]);
    let (_, _, blame) = send(
        &app,
        get_request("/api/memories/blame?scope=personal&path=a.md", &ada),
    )
    .await;
    assert_eq!(blame["blame"][0]["author"]["kind"], "robot");
    let project = create_team_project(&app, &ada).await;
    let (_, _, team) = send(
        &app,
        get_request(&with_project("/api/memories", &project), &ada),
    )
    .await;
    assert_eq!(team["files"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn memory_commits_link_to_the_session_that_wrote_them() {
    let app = app(Arc::new(OrgHeaderAuth));
    let ada = [("x-test-org", "org-a"), ("x-test-user", "ada")];
    let claude = concat!(
        r#"{"type":"user","message":{"role":"user","content":"write the runbook"},"timestamp":"2026-10-07T18:00:00.000Z"}"#,
        "\n",
        r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","name":"Write"},{"type":"text","text":"Saved it."}]},"timestamp":"2026-10-07T18:01:00.000Z"}"#,
    );
    let (status, _, _) = send(&app, post_session("sess-1", claude, &ada)).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = send(&app, post_session("sess-2", "plain", &ada)).await;
    assert_eq!(status, StatusCode::OK);
    let project = create_team_project(&app, &ada).await;
    let team_commits = with_project("/api/memories/commits?view=tree", &project);

    let write =
        |content: &str| json!([{ "op": "write", "path": "runbook.md", "content": content }]);
    let (status, _, first) = send(
        &app,
        post_json(
            &team_commits,
            &json!({ "message": "Add runbook", "changes": write("one\n"), "agent": "claude-code-1", "session_id": "sess-1" }),
            &ada,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status, _, second) = send(
        &app,
        post_json(
            &team_commits,
            &json!({ "message": "Tweak runbook", "changes": write("one\ntwo\n"), "session_id": "sess-1" }),
            &ada,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    let (status, _, bad) = send(
        &app,
        post_json(
            &team_commits,
            &json!({ "changes": write("x"), "session_id": "no spaces" }),
            &ada,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(bad["error"], "invalid session id");

    let (_, _, list) = send(&app, get_request("/api/sessions", &ada)).await;
    let row = |id: &str| {
        list.as_array()
            .unwrap()
            .iter()
            .find(|row| row["session_id"] == id)
            .unwrap()
            .clone()
    };
    let linked = row("sess-1");
    assert_eq!(linked["prompt"], "write the runbook");
    assert_eq!(linked["has_writes"], true);
    assert_eq!(linked["event_count"], 3);
    assert_eq!(linked["memory_commits"].as_array().unwrap().len(), 2);
    assert_eq!(linked["memory_commits"][0]["book"], "team");
    assert_eq!(linked["memory_commits"][0]["session_id"], "sess-1");
    assert!(linked.get("content").is_none());
    assert_eq!(row("sess-2")["memory_commits"], json!([]));

    let (status, _, detail) = send(&app, get_request("/api/sessions/sess-1", &ada)).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(
        detail["messages"],
        json!([
            { "role": "user", "text": "write the runbook", "at": "2026-10-07T18:00:00.000Z" },
            { "role": "assistant", "text": "Saved it.", "at": "2026-10-07T18:01:00.000Z" }
        ])
    );
    assert_eq!(
        detail["tool_calls"],
        json!([{ "name": "Write", "at": "2026-10-07T18:01:00.000Z" }])
    );
    assert_eq!(detail["plans"], json!([]));
    assert_eq!(detail["canvases"], json!([]));
    assert_eq!(detail["tool_call_count"], 1);
    assert_eq!(detail["memory_commits"].as_array().unwrap().len(), 2);
    assert!(detail.get("content").is_none());
    let (status, _, _) = send(&app, get_request("/api/sessions/nope", &ada)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _, _) = send(&app, post_session("sess-src", "plain", &ada)).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = send(&app, post_session("sess-other", "plain", &ada)).await;
    assert_eq!(status, StatusCode::OK);
    let sourced = "Keep the palette.\n\nSources: cursor:sess-src, claude_code:sess-other\n";
    let (status, _, _) = send(
        &app,
        post_json(
            "/api/memories/commits?view=tree&scope=personal",
            &json!({
                "message": sourced,
                "changes": [{ "op": "write", "path": "palette.md", "content": "mauve\n" }],
                "agent": "cursor-cadri-memory-seed",
                "session_id": "sess-1"
            }),
            &ada,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = send(
        &app,
        post_json(
            "/api/memories/commits?view=tree&scope=personal",
            &json!({
                "message": "The page is one file.\n",
                "changes": [{ "op": "write", "path": "page.md", "content": "one\n" }],
                "agent": "cursor-cadri-memory-seed",
                "session_id": "sess-1"
            }),
            &ada,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, _, linked_list) = send(&app, get_request("/api/sessions", &ada)).await;
    let linked_row = |id: &str| {
        linked_list
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["session_id"] == id)
            .unwrap()
            .clone()
    };
    let on = |id: &str| linked_row(id)["memory_commits"].as_array().unwrap().len();
    assert_eq!(on("sess-src"), 1);
    assert_eq!(on("sess-other"), 1);
    assert_eq!(
        linked_row("sess-src")["memory_commits"][0]["message"],
        "Keep the palette.\n\nSources: cursor:sess-src, claude_code:sess-other"
    );
    assert_eq!(on("sess-1"), 2);
    let (status, _, _) = send(
        &app,
        get_request("/api/sessions/sess-1", &[("x-test-org", "org-b")]),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let commit = second["commit"].as_str().unwrap();
    let (status, _, diff) = send(
        &app,
        get_request(
            &with_project(&format!("/api/memories/commits/{commit}"), &project),
            &ada,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{diff}");
    assert_eq!(diff["book"], "team");
    assert_eq!(diff["session_id"], "sess-1");
    assert_eq!(diff["message"], "Tweak runbook");
    assert_eq!(
        diff["changes"],
        json!([{ "path": "runbook.md", "before": "one\n", "after": "one\ntwo\n" }])
    );
    let first_commit = first["commit"].as_str().unwrap();
    let (_, _, created) = send(
        &app,
        get_request(
            &with_project(&format!("/api/memories/commits/{first_commit}"), &project),
            &ada,
        ),
    )
    .await;
    assert_eq!(created["changes"][0]["before"], Value::Null);
    assert_eq!(created["author"]["kind"], "robot");

    let (status, _, _) = send(
        &app,
        get_request(
            &format!("/api/memories/commits/{commit}?scope=personal"),
            &ada,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = send(&app, get_request("/api/memories/commits/xyz", &ada)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn memory_directories_round_trip_and_cannot_match_a_file() {
    let app = app(Arc::new(OrgHeaderAuth));
    let ada = [("x-test-org", "org-a"), ("x-test-user", "ada")];
    let folder = json!({
        "message": "Create folder notes",
        "changes": [{ "op": "write", "path": "notes/.keep", "content": "" }]
    });
    let (status, _, saved) = send(
        &app,
        post_json("/api/memories/commits?scope=personal", &folder, &ada),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["directories"], json!(["notes"]));
    assert_eq!(saved["files"].as_array().unwrap().len(), 0);

    let (_, _, again) = send(&app, get_request("/api/memories?scope=personal", &ada)).await;
    assert_eq!(again["directories"], json!(["notes"]));

    let (status, _, rejected) = send(
        &app,
        post_json(
            "/api/memories/commits?scope=personal",
            &json!({
                "message": "Clash",
                "changes": [{ "op": "write", "path": "notes", "content": "x" }]
            }),
            &ada,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(rejected["error"], "invalid memory path");

    let (_, _, kept) = send(&app, get_request("/api/memories?scope=personal", &ada)).await;
    assert_eq!(kept["directories"], json!(["notes"]));
}

#[tokio::test]
async fn memories_require_the_api_token() {
    let app = app(Arc::new(TokenAuth::new("secret")));
    let auth = [("authorization", "Bearer secret")];
    let (status, _, _) = send(&app, get_request("/api/memories", &[])).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let project = create_team_project(&app, &auth).await;
    let (status, _, body) = send(
        &app,
        get_request(&with_project("/api/memories", &project), &auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["files"].as_array().unwrap().len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn git_push_keeps_client_shas_and_rejects_a_bad_tree() {
    let app = app(Arc::new(OrgHeaderAuth));
    let headers = [("x-test-org", "org-a"), ("x-test-user", "ada")];
    let project = create_team_project(&app, &headers).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let served = app.clone();
    tokio::spawn(async move {
        axum::serve(listener, served).await.unwrap();
    });
    let root = std::env::temp_dir().join(format!("cadri-git-client-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let repo = root.join("client");
    let config = root.join("gitconfig");
    let url = format!("http://{addr}/git/team.git");
    std::fs::write(
        &config,
        format!(
            "[http]\n\textraHeader = x-test-org: org-a\n\textraHeader = x-test-user: ada\n\textraHeader = X-Cadri-Project: {project}\n[user]\n\tname = Ada\n\temail = ada@example.com\n"
        ),
    )
    .unwrap();
    assert_ok(client(&repo, &config, &["init", "-b", "main"]));
    commit_file(
        &repo, &config, "note.md", "hello\n", "add note", "human", "ada",
    );
    let sha = rev_parse(&repo, &config, "HEAD");
    assert_ok(client(&repo, &config, &["ls-remote", &url]));
    assert_ok(client(
        &repo,
        &config,
        &["push", &url, "HEAD:refs/heads/main"],
    ));
    let (_, _, body) = send(
        &app,
        get_request(&with_project("/api/memories", &project), &headers),
    )
    .await;
    let (_, _, log) = send(
        &app,
        get_request(&with_project("/api/memories/log", &project), &headers),
    )
    .await;
    assert_eq!(log["commits"][0]["id"], sha);
    assert_eq!(body["files"][0]["content"], "hello\n");

    // Team git without a project is rejected; a different org's own project is empty.
    let org_b_missing = root.join("org-b-missing");
    std::fs::write(
        &org_b_missing,
        "[http]\n\textraHeader = x-test-org: org-b\n\textraHeader = x-test-user: ada\n",
    )
    .unwrap();
    let missing = client(&root, &org_b_missing, &["ls-remote", &url]);
    assert!(
        !missing.status.success(),
        "team git without project should fail: {}",
        String::from_utf8_lossy(&missing.stderr)
    );
    let org_b = [("x-test-org", "org-b"), ("x-test-user", "ada")];
    let project_b = create_team_project(&app, &org_b).await;
    let org_b_config = root.join("org-b");
    std::fs::write(
        &org_b_config,
        format!(
            "[http]\n\textraHeader = x-test-org: org-b\n\textraHeader = x-test-user: ada\n\textraHeader = X-Cadri-Project: {project_b}\n"
        ),
    )
    .unwrap();
    let listed = client(&root, &org_b_config, &["ls-remote", &url]);
    assert_ok(listed.clone());
    assert!(
        String::from_utf8_lossy(&listed.stdout).trim().is_empty(),
        "org b saw org a: {}",
        String::from_utf8_lossy(&listed.stderr)
    );
    // Borrowing another org's project id must not open their book.
    let org_b_stolen = root.join("org-b-stolen");
    std::fs::write(
        &org_b_stolen,
        format!(
            "[http]\n\textraHeader = x-test-org: org-b\n\textraHeader = x-test-user: ada\n\textraHeader = X-Cadri-Project: {project}\n"
        ),
    )
    .unwrap();
    let stolen = client(&root, &org_b_stolen, &["ls-remote", &url]);
    assert!(
        !stolen.status.success(),
        "org b used org a project id: {}",
        String::from_utf8_lossy(&stolen.stderr)
    );

    let diverged = root.join("diverged");
    assert_ok(client(&diverged, &config, &["clone", &url, "."]));
    commit_file(
        &repo,
        &config,
        "note.md",
        "from ada\n",
        "ada edit",
        "human",
        "ada",
    );
    commit_file(
        &diverged,
        &config,
        "note.md",
        "from other\n",
        "other edit",
        "human",
        "ada",
    );
    assert_ok(client(
        &repo,
        &config,
        &["push", &url, "HEAD:refs/heads/main"],
    ));
    let rejected = client(&diverged, &config, &["push", &url, "HEAD:refs/heads/main"]);
    assert!(
        !rejected.status.success(),
        "{}",
        String::from_utf8_lossy(&rejected.stderr)
    );
    let remote = rev_parse(&repo, &config, "HEAD");
    let listed = client(&repo, &config, &["ls-remote", &url]);
    assert_ok(listed.clone());
    assert!(String::from_utf8_lossy(&listed.stdout).contains(&remote));

    std::fs::write(repo.join("bad.bin"), [0xff, 0xfe]).unwrap();
    assert_ok(client(&repo, &config, &["add", "bad.bin"]));
    commit_message(&repo, &config, "binary", "human", "ada");
    let binary = client(&repo, &config, &["push", &url, "HEAD:refs/heads/main"]);
    assert!(
        !binary.status.success(),
        "{}",
        String::from_utf8_lossy(&binary.stderr)
    );
    assert_ok(client(&repo, &config, &["reset", "--hard", &remote]));

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("/etc/passwd", repo.join("link")).unwrap();
        assert_ok(client(&repo, &config, &["add", "link"]));
        commit_message(&repo, &config, "symlink", "human", "ada");
        let link = client(&repo, &config, &["push", &url, "HEAD:refs/heads/main"]);
        assert!(
            !link.status.success(),
            "{}",
            String::from_utf8_lossy(&link.stderr)
        );
        assert_ok(client(&repo, &config, &["reset", "--hard", &remote]));
    }

    commit_file(
        &repo,
        &config,
        "robot.md",
        "from an agent\n",
        "robot note",
        "robot",
        "agent-ada",
    );
    assert_ok(client(
        &repo,
        &config,
        &["push", &url, "HEAD:refs/heads/main"],
    ));
    let (_, _, store) = send(
        &app,
        get_request(&with_project("/api/memories/log", &project), &headers),
    )
    .await;
    let robot = store["commits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|commit| commit["message"] == "robot note")
        .unwrap();
    assert_eq!(robot["author"]["kind"], "robot");
    assert_eq!(robot["author"]["id"], "agent-ada");
    let _ = diverged;
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn hosted_refuses_to_start_without_landlock() {
    if cadri_core::memory_jail_available() {
        return;
    }
    let output = Command::new(engine_binary())
        .env("CADRI_MEMORY_JAIL", "required")
        .env("CADRI_BIND", "127.0.0.1:9")
        .env("CADRI_DB", "/tmp/cadri-jail-should-not-open.db")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("landlock"), "{err}");
}

#[derive(Clone)]
struct GitOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn engine_binary() -> std::path::PathBuf {
    let mut path = std::env::current_exe().unwrap();
    path.pop();
    if path.file_name().is_some_and(|name| name == "deps") {
        path.pop();
    }
    path.push("cadri-engine");
    path
}

fn client(dir: &Path, config: &Path, args: &[&str]) -> GitOutput {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    std::fs::create_dir_all(dir).ok();
    let output = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", config)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(args)
        .output()
        .unwrap();
    GitOutput {
        status: output.status,
        stdout: output.stdout,
        stderr: output.stderr,
    }
}

fn assert_ok(output: GitOutput) {
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn rev_parse(dir: &Path, config: &Path, rev: &str) -> String {
    let output = client(dir, config, &["rev-parse", rev]);
    assert_ok(output.clone());
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn commit_file(
    dir: &Path,
    config: &Path,
    name: &str,
    content: &str,
    message: &str,
    kind: &str,
    id: &str,
) {
    std::fs::write(dir.join(name), content).unwrap();
    assert_ok(client(dir, config, &["add", name]));
    commit_message(dir, config, message, kind, id);
}

fn commit_message(dir: &Path, config: &Path, message: &str, kind: &str, id: &str) {
    let path = dir.join("COMMIT_EDITMSG_CADRI");
    std::fs::write(
        &path,
        format!("{message}\n\nCadri-Author-Kind: {kind}\nCadri-Author-Id: {id}\nCadri-Author-Label: {id}\n"),
    )
    .unwrap();
    assert_ok(client(
        dir,
        config,
        &["commit", "-F", "COMMIT_EDITMSG_CADRI"],
    ));
}

#[tokio::test]
async fn no_cors_headers_are_sent() {
    let app = app(Arc::new(NoAuth));
    let (_, headers, _) = send(
        &app,
        get_request("/api/sessions", &[("origin", "https://evil.example")]),
    )
    .await;
    assert!(headers.get("access-control-allow-origin").is_none());
}

fn chat(prompt: &str, reply: &str) -> String {
    let user = json!({
        "type": "user",
        "message": {"role": "user", "content": prompt},
        "timestamp": "2026-10-07T18:00:00.000Z",
    });
    let assistant = json!({
        "type": "assistant",
        "message": {"role": "assistant", "content": [{"type": "text", "text": reply}]},
        "timestamp": "2026-10-07T18:01:00.000Z",
    });
    format!("{user}\n{assistant}")
}

async fn upload(
    app: &Router,
    session_id: &str,
    content: &str,
    project_id: Option<&str>,
    headers: &[(&str, &str)],
) {
    let mut body = json!({ "session_id": session_id, "content": content });
    if let Some(project_id) = project_id {
        body["project_id"] = json!(project_id);
    }
    let (status, _, stored) = send(app, post_json("/api/sessions", &body, headers)).await;
    assert_eq!(status, StatusCode::OK, "{stored}");
}

fn hit_ids(body: &Value) -> Vec<String> {
    body.as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["session_id"].as_str().map(str::to_string))
        .collect()
}

#[tokio::test]
async fn session_search_returns_whole_short_transcripts() {
    let app = app(Arc::new(NoAuth));
    upload(
        &app,
        "sess-cache",
        &chat(
            "why is the cache slow",
            "We dropped Redis because the TTLs drifted.",
        ),
        None,
        &[],
    )
    .await;
    upload(
        &app,
        "sess-login",
        &chat("fix the login", "Fixed the session check."),
        None,
        &[],
    )
    .await;

    let (status, _, body) =
        send(&app, get_request("/api/search/sessions?q=redis%20ttl", &[])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(hit_ids(&body), vec!["sess-cache".to_string()]);
    let hit = &body[0];
    assert_eq!(
        hit["text"],
        "[user]\nwhy is the cache slow\n\n[assistant]\nWe dropped Redis because the TTLs drifted."
    );
    assert_eq!(hit["truncated"], false);
    assert_eq!(hit["prompt"], "why is the cache slow");

    // A later upload of the same session replaces its document.
    upload(
        &app,
        "sess-cache",
        &chat("why is the cache slow", "It was the LRU size."),
        None,
        &[],
    )
    .await;
    let (_, _, body) = send(&app, get_request("/api/search/sessions?q=redis", &[])).await;
    assert!(hit_ids(&body).is_empty(), "{body}");
    let (_, _, body) = send(&app, get_request("/api/search/sessions?q=lru", &[])).await;
    assert_eq!(hit_ids(&body), vec!["sess-cache".to_string()]);

    let (status, _, body) = send(&app, get_request("/api/search/sessions?q=%3F%3F", &[])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn session_search_cuts_long_transcripts_to_the_matches() {
    let app = app(Arc::new(NoAuth));
    let filler = "nothing to see here\n".repeat(1_000);
    let reply = format!("{filler}the deploy freeze is tied to the release cut\n{filler}");
    upload(
        &app,
        "sess-long",
        &chat("when do we deploy", &reply),
        None,
        &[],
    )
    .await;
    let (status, _, body) = send(&app, get_request("/api/search/sessions?q=freeze", &[])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let text = body[0]["text"].as_str().unwrap();
    assert_eq!(body[0]["truncated"], true);
    assert!(
        text.contains("the deploy freeze is tied to the release cut"),
        "{text}"
    );
    assert!(text.len() < 8_100, "{}", text.len());
}

#[tokio::test]
async fn session_search_follows_project_visibility() {
    let app = app(Arc::new(OrgHeaderAuth));
    let ada = [("x-test-org", "org-a"), ("x-test-user", "ada")];
    let sam = [("x-test-org", "org-a"), ("x-test-user", "sam")];
    let other_org = [("x-test-org", "org-b"), ("x-test-user", "eve")];
    let team = create_team_project(&app, &ada).await;
    let (_, _, private) = send(
        &app,
        post_json(
            "/api/projects",
            &json!({"name": "secret", "visibility": "private"}),
            &ada,
        ),
    )
    .await;
    let private_id = private["project_id"].as_str().unwrap().to_string();
    upload(
        &app,
        "sess-team",
        &chat("rotate the webhook secret", "Rotated."),
        Some(&team),
        &ada,
    )
    .await;
    upload(
        &app,
        "sess-private",
        &chat("webhook retries", "Raised the limit."),
        Some(&private_id),
        &ada,
    )
    .await;
    upload(
        &app,
        "sess-unbound",
        &chat("webhook logs", "Read them."),
        None,
        &ada,
    )
    .await;

    let search = "/api/search/sessions?q=webhook&limit=10";
    let (_, _, body) = send(&app, get_request(search, &ada)).await;
    let mut ids = hit_ids(&body);
    ids.sort();
    assert_eq!(ids, vec!["sess-private", "sess-team", "sess-unbound"]);

    let (_, _, body) = send(&app, get_request(search, &sam)).await;
    assert_eq!(hit_ids(&body), vec!["sess-team".to_string()]);

    let (_, _, body) = send(&app, get_request(search, &other_org)).await;
    assert!(hit_ids(&body).is_empty(), "{body}");

    let scoped = format!("{search}&project_id={team}");
    let (_, _, body) = send(&app, get_request(&scoped, &ada)).await;
    assert_eq!(hit_ids(&body), vec!["sess-team".to_string()]);

    let (status, _, _) = send(
        &app,
        post_json(
            &format!("/api/projects/{private_id}/members"),
            &json!({"user_id": "sam", "role": "member"}),
            &ada,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, _, body) = send(&app, get_request(search, &sam)).await;
    let mut ids = hit_ids(&body);
    ids.sort();
    assert_eq!(ids, vec!["sess-private", "sess-team"]);
}

#[tokio::test]
async fn session_search_takes_the_session_list_filters() {
    let app = app(Arc::new(OrgHeaderAuth));
    let ada = [("x-test-org", "org-a"), ("x-test-user", "ada")];
    let sam = [("x-test-org", "org-a"), ("x-test-user", "sam")];
    let team = create_team_project(&app, &ada).await;
    let sessions = [
        ("sess-cursor", "cursor", "gpt-5", &ada),
        ("sess-claude", "claude_code", "opus", &ada),
        ("sess-sam", "cursor", "gpt-5", &sam),
    ];
    for (session_id, harness, model, headers) in sessions {
        let body = json!({
            "session_id": session_id,
            "content": chat("rotate the webhook secret", "Rotated."),
            "harness": harness,
            "model": model,
            "project_id": team,
        });
        let (status, _, stored) = send(&app, post_json("/api/sessions", &body, headers)).await;
        assert_eq!(status, StatusCode::OK, "{stored}");
    }
    upload(
        &app,
        "sess-unbound",
        &chat("webhook logs", "Read them."),
        None,
        &ada,
    )
    .await;

    let found = |query: &str| {
        let app = app.clone();
        let path = format!("/api/search/sessions?q=webhook&limit=10&{query}");
        async move {
            let (status, _, body) = send(&app, get_request(&path, &ada)).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let mut ids = hit_ids(&body);
            ids.sort();
            ids
        }
    };
    assert_eq!(found("harness=claude_code").await, ["sess-claude"]);
    assert_eq!(found("model=gpt-5").await, ["sess-cursor", "sess-sam"]);
    assert_eq!(found("user_id=sam").await, ["sess-sam"]);
    assert_eq!(found("project_id=__unassigned__").await, ["sess-unbound"]);
    assert_eq!(
        found("harness=cursor&user_id=ada&project_id=").await,
        ["sess-cursor"]
    );
    // The chat started 2026-10-07T18:00Z.
    assert_eq!(found("from=2026-10-07T18:00:00Z").await.len(), 4);
    assert!(found("from=2026-10-07T18:00:01Z").await.is_empty());
    assert!(found("to=2026-10-07T18:00:00Z").await.is_empty());
    assert_eq!(found("to=2026-10-07T20:00:00%2B01:00").await.len(), 4);

    let (status, _, body) = send(
        &app,
        get_request("/api/search/sessions?q=webhook&from=yesterday", &ada),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn quiet_memory_paths_follow_shown_versus_opened() {
    let app = app(Arc::new(NoAuth));
    let memory = "/Users/a/.cadri/memory/h/o/p/team/noise.md";
    let shown = format!("[team] {memory}:1: ignore this\n");
    let content = |session: &str, open: bool| {
        let mut lines = vec![
            json!({
                "role": "user",
                "message": {"content": [{"type": "text", "text": format!("<user_query>{session}</user_query>")}]}
            })
            .to_string(),
            json!({
                "role": "assistant",
                "message": {"content": [
                    {"type": "tool_use", "name": "cadri_search", "input": {"query": "noise"}},
                ]}
            })
            .to_string(),
            json!({
                "role": "user",
                "message": {"content": [{"type": "tool_result", "content": shown}]}
            })
            .to_string(),
        ];
        if open {
            lines.push(
                json!({
                    "role": "assistant",
                    "message": {"content": [{"type": "tool_use", "name": "Read", "input": {"path": memory}}]}
                })
                .to_string(),
            );
        }
        lines.join("\n")
    };
    for index in 0..db::QUIET_SHOWN_SESSIONS {
        let (status, _, body) = send(
            &app,
            post_session(
                &format!("show-{index}"),
                &content(&format!("show {index}"), false),
                &[],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, _, body) = send(&app, get_request("/api/memories/quiet", &[])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["paths"], json!(["noise.md"]));

    let (status, _, body) =
        send(&app, post_session("opened", &content("open it", true), &[])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, body) = send(&app, get_request("/api/memories/quiet", &[])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["paths"], json!([]));
}
