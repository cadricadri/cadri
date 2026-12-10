//! HTTP router, auth gate, and request handlers.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{DefaultBodyLimit, Path as UrlPath, Query, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Extension, Json, Router};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::auth::{Authenticator, Identity};
use crate::db::{self, IncomingSession, SessionRecord};
use crate::memory::{
    self, linked_sessions, BlameEntry, Change, CommitDetail, EditRequest, GitHttp, MemoryCommit,
    MemoryService, MemoryStore,
};
use crate::projects::{can_write, CreateProject, Project, ProjectError, UpdateProject};
use crate::transcript;
use crate::ApiError;
use crate::Database;

static MEMORY_ROOTS: AtomicU64 = AtomicU64::new(0);

const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
/// Session posts only. A single agent transcript is one JSON string, and the
/// 32 MiB limit rejected a real 71 MiB upload before the handler could store it.
/// nginx on `/api/sessions` and `/api/transcripts` allows the same size. The
/// transcript is cut down before it is parsed, so the extra room is not stored.
const MAX_SESSION_BODY_BYTES: usize = 96 * 1024 * 1024;

#[derive(Clone)]
struct AppState {
    db: Database,
    auth: Arc<dyn Authenticator>,
    memories: MemoryService,
}

/// Builds the engine router. `extra` is merged outside `require_auth`, e.g. ee's `/auth/*`
/// and billing routes, which authenticate themselves.
pub fn router(db: Connection, auth: Arc<dyn Authenticator>, extra: Option<Router>) -> Router {
    let n = MEMORY_ROOTS.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("cadri-memories-{}-{n}", std::process::id()));
    assemble(db, auth, extra, MemoryService::open_local(root, false))
}

pub fn assemble(
    db: Connection,
    auth: Arc<dyn Authenticator>,
    extra: Option<Router>,
    memories: MemoryService,
) -> Router {
    assemble_db(Database::sqlite(db), auth, extra, memories)
}

fn assemble_db(
    db: Database,
    auth: Arc<dyn Authenticator>,
    extra: Option<Router>,
    memories: MemoryService,
) -> Router {
    crate::telemetry::bind_db(db.clone());
    auth.bind_db(&db);
    let state = AppState { db, auth, memories };
    let protected = Router::new()
        .route("/api/me", get(me))
        .route("/api/projects", get(list_projects).post(create_project))
        .route(
            "/api/projects/{project_id}",
            get(get_project).patch(update_project),
        )
        .route(
            "/api/projects/{project_id}/members",
            post(add_project_member),
        )
        .route(
            "/api/projects/{project_id}/members/{user_id}",
            delete(remove_project_member),
        )
        .route(
            "/api/sessions",
            get(list_sessions)
                .post(post_session)
                .layer(DefaultBodyLimit::max(MAX_SESSION_BODY_BYTES)),
        )
        .route("/api/sessions/{session_id}", get(get_session))
        .route("/api/search/sessions", get(search_sessions))
        // Plugins released before the sessions rename still call these paths.
        .route(
            "/api/transcripts",
            get(list_sessions)
                .post(post_session)
                .layer(DefaultBodyLimit::max(MAX_SESSION_BODY_BYTES)),
        )
        .route("/api/transcripts/{session_id}", get(get_session))
        .route("/api/memories", get(get_memories))
        .route("/api/memories/quiet", get(get_quiet_memories))
        .route("/api/memories/tree", get(get_memory_tree))
        .route("/api/memories/blob/{sha}", get(get_memory_blob))
        .route("/api/memories/tip", get(get_memory_tip))
        .route("/api/memories/log", get(get_memory_log))
        .route("/api/memories/blame", get(get_memory_blame))
        .route("/api/memories/commits", post(post_memories))
        .route("/api/memories/commits/{id}", get(get_memory_commit))
        .route("/git/{book}/{*path}", get(git_http).post(git_http))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_auth));
    let mut app = Router::new()
        .route("/healthz", get(healthz))
        .route("/api/auth/config", get(auth_config))
        .merge(protected)
        .with_state(state)
        .merge(crate::telemetry::routes());
    if let Some(extra) = extra {
        app = app.merge(extra);
    }
    // The metrics middleware is the outer layer so it times every route, including ee
    // routes merged above and the fallback.
    app.fallback(not_found)
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(middleware::from_fn(crate::telemetry::track))
}

/// Opens `CADRI_DB`, listens on `CADRI_BIND` and serves until SIGINT/SIGTERM. Exits the
/// process on startup failure.
///
/// `CADRI_TLS_CERT` and `CADRI_TLS_KEY`, both set, serve HTTPS. Both unset serves HTTP.
pub async fn serve(auth: Arc<dyn Authenticator>, extra: Option<Router>) {
    if let Some(job) = memory::jail::job_from_args() {
        memory::jail::confine_and_exec(job);
    }
    let jail_required = std::env::var("CADRI_MEMORY_JAIL").ok().as_deref() == Some("required");
    if jail_required && !memory::jail_available() {
        eprintln!("CADRI_MEMORY_JAIL=required but landlock is unavailable; refusing to serve");
        std::process::exit(1);
    }
    let db_path = std::env::var("CADRI_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("data/transcripts.db"));
    let bind = std::env::var("CADRI_BIND").unwrap_or_else(|_| "127.0.0.1:8080".to_string());
    let tls_cert = std::env::var("CADRI_TLS_CERT")
        .ok()
        .filter(|value| !value.is_empty());
    let tls_key = std::env::var("CADRI_TLS_KEY")
        .ok()
        .filter(|value| !value.is_empty());

    let (database, database_label) = match std::env::var("CADRI_DATABASE_URL") {
        Ok(url) if !url.trim().is_empty() => {
            let database = Database::connect_postgres(url.trim())
                .await
                .unwrap_or_else(|err| {
                    eprintln!("failed to open postgres: {err}");
                    std::process::exit(1);
                });
            (database, "postgres".to_string())
        }
        _ => {
            let connection = db::open(&db_path).unwrap_or_else(|err| {
                eprintln!("failed to open database {}: {err}", db_path.display());
                std::process::exit(1);
            });
            (Database::sqlite(connection), db_path.display().to_string())
        }
    };
    let memories_root = match std::env::var("CADRI_MEMORIES") {
        Ok(value) if !value.is_empty() => PathBuf::from(value),
        _ => db_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .join("memories"),
    };
    let memories = match std::env::var("CADRI_MEMORIES_BUCKET") {
        Ok(bucket) if !bucket.is_empty() => {
            let books = memory::S3Books::from_env(bucket)
                .await
                .unwrap_or_else(|err| {
                    eprintln!("failed to configure memory bucket: {err}");
                    std::process::exit(1);
                });
            MemoryService::open_s3(memories_root, jail_required, books)
        }
        _ => MemoryService::open_local(memories_root, jail_required),
    };
    let app = assemble_db(database, auth.clone(), extra, memories);
    let scheme = if tls_cert.is_some() { "https" } else { "http" };
    eprintln!(
        "cadri engine listening on {scheme}://{bind} (database {database_label}, auth {})",
        auth.mode()
    );

    let result = match (tls_cert, tls_key) {
        (Some(cert), Some(key)) => serve_tls(&bind, &cert, &key, app).await,
        (None, None) => {
            let listener = tokio::net::TcpListener::bind(&bind)
                .await
                .unwrap_or_else(|err| {
                    eprintln!("failed to listen on {bind}: {err}");
                    std::process::exit(1);
                });
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown_signal())
                .await
        }
        _ => {
            eprintln!("CADRI_TLS_CERT and CADRI_TLS_KEY must both be set, or both be unset");
            std::process::exit(1);
        }
    };
    result.unwrap_or_else(|err| {
        eprintln!("server error: {err}");
        std::process::exit(1);
    });
}

async fn serve_tls(bind: &str, cert: &str, key: &str, app: Router) -> Result<(), std::io::Error> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let config =
        axum_server::tls_rustls::RustlsConfig::from_pem_file(Path::new(cert), Path::new(key))
            .await
            .unwrap_or_else(|err| {
                eprintln!("failed to load TLS certificate {cert}: {err}");
                std::process::exit(1);
            });
    let addr: SocketAddr = bind.parse().unwrap_or_else(|err| {
        eprintln!("CADRI_BIND {bind} is not a socket address: {err}");
        std::process::exit(1);
    });
    let handle = axum_server::Handle::new();
    let shutdown = handle.clone();
    tokio::spawn(async move {
        shutdown_signal().await;
        shutdown.graceful_shutdown(None);
    });
    axum_server::bind_rustls(addr, config)
        .handle(handle)
        .serve(app.into_make_service())
        .await
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

async fn require_auth(State(state): State<AppState>, mut request: Request, next: Next) -> Response {
    let path = request.uri().path().to_string();
    let authenticated = match state.auth.authorize(request.headers(), &path).await {
        Ok(authenticated) => authenticated,
        Err(err) => return err.into_response(),
    };
    request.extensions_mut().insert(authenticated.identity);
    let mut response = next.run(request).await;
    for (name, value) in &authenticated.headers {
        response.headers_mut().append(name, value.clone());
    }
    response
}

fn database_error(err: String) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err)
}

async fn not_found() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "not found")
}

async fn healthz(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let unavailable = || ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "database unavailable");
    state.db.check().await.map_err(|err| {
        crate::telemetry::log_during_request(format!("health check failed: {err}"));
        unavailable()
    })?;
    Ok(Json(json!({ "status": "ok" })))
}

async fn auth_config(State(state): State<AppState>) -> Json<Value> {
    Json(json!({ "mode": state.auth.mode() }))
}

async fn me(Extension(identity): Extension<Identity>) -> Json<Identity> {
    Json(identity)
}

fn project_error(err: ProjectError) -> ApiError {
    let status = match err {
        ProjectError::NotFound => StatusCode::NOT_FOUND,
        ProjectError::Forbidden => StatusCode::FORBIDDEN,
        ProjectError::Limit | ProjectError::RemoteTaken => StatusCode::CONFLICT,
        ProjectError::BadVisibility | ProjectError::BadName => StatusCode::BAD_REQUEST,
    };
    ApiError::new(status, err.code())
}

async fn require_project_write(
    state: &AppState,
    identity: &Identity,
    project_id: &str,
) -> Result<Project, ApiError> {
    let project = state
        .db
        .get_project(&identity.org_id, project_id)
        .await
        .map_err(project_error)?
        .ok_or_else(|| project_error(ProjectError::NotFound))?;
    let member = state
        .db
        .project_member_role(&identity.org_id, project_id, &identity.user_id)
        .await
        .map_err(project_error)?
        .is_some();
    if !can_write(&project, &identity.user_id, member) {
        return Err(project_error(ProjectError::Forbidden));
    }
    Ok(project)
}

async fn create_project(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
    body: Result<Json<CreateProject>, JsonRejection>,
) -> Result<(StatusCode, Json<Project>), ApiError> {
    let Json(body) = body?;
    let project = state
        .db
        .create_project(&identity.org_id, &identity.user_id, &body)
        .await
        .map_err(project_error)?;
    Ok((StatusCode::CREATED, Json(project)))
}

async fn list_projects(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
) -> Result<Json<Vec<Project>>, ApiError> {
    let projects = state
        .db
        .list_projects(&identity.org_id, &identity.user_id)
        .await
        .map_err(project_error)?;
    Ok(Json(projects))
}

async fn get_project(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
    UrlPath(project_id): UrlPath<String>,
) -> Result<Json<Project>, ApiError> {
    let project = state
        .db
        .get_project(&identity.org_id, &project_id)
        .await
        .map_err(project_error)?
        .ok_or_else(|| project_error(ProjectError::NotFound))?;
    let member = state
        .db
        .project_member_role(&identity.org_id, &project_id, &identity.user_id)
        .await
        .map_err(project_error)?
        .is_some();
    if !can_write(&project, &identity.user_id, member) {
        return Err(project_error(ProjectError::Forbidden));
    }
    Ok(Json(project))
}

async fn update_project(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
    UrlPath(project_id): UrlPath<String>,
    body: Result<Json<UpdateProject>, JsonRejection>,
) -> Result<Json<Project>, ApiError> {
    let Json(body) = body?;
    let project = state
        .db
        .update_project(&identity.org_id, &project_id, &identity.user_id, &body)
        .await
        .map_err(project_error)?;
    Ok(Json(project))
}

#[derive(Debug, Deserialize)]
struct MemberBody {
    user_id: String,
    #[serde(default = "default_member_role")]
    role: String,
}

fn default_member_role() -> String {
    "member".into()
}

async fn add_project_member(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
    UrlPath(project_id): UrlPath<String>,
    body: Result<Json<MemberBody>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    let Json(body) = body?;
    state
        .db
        .add_project_member(
            &identity.org_id,
            &project_id,
            &identity.user_id,
            &body.user_id,
            &body.role,
        )
        .await
        .map_err(project_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn remove_project_member(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
    UrlPath((project_id, user_id)): UrlPath<(String, String)>,
) -> Result<StatusCode, ApiError> {
    state
        .db
        .remove_project_member(&identity.org_id, &project_id, &identity.user_id, &user_id)
        .await
        .map_err(project_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn post_session(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
    body: Result<Json<IncomingSession>, JsonRejection>,
) -> Result<Json<SessionRecord>, ApiError> {
    let Json(incoming) = body?;
    if incoming.thread_id().is_none() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "session_id is required",
        ));
    }
    if !incoming.has_body() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "session body is required",
        ));
    }
    if let Some(project_id) = incoming
        .project_id
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        require_project_write(&state, &identity, project_id).await?;
    }
    let stored = state
        .db
        .upsert(&identity.org_id, &identity.user_id, &incoming)
        .await
        .map_err(database_error)?;
    Ok(Json(stored))
}

#[derive(Debug, Deserialize)]
struct MemoryQuery {
    scope: Option<String>,
    /// Required for team scope (project-scoped team books).
    project: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TreeQuery {
    scope: Option<String>,
    project: Option<String>,
    open: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CommitQuery {
    scope: Option<String>,
    project: Option<String>,
    view: Option<String>,
}

#[derive(Debug, Deserialize)]
struct BlameQuery {
    scope: Option<String>,
    project: Option<String>,
    path: String,
}

#[derive(Debug, Deserialize)]
struct SessionListQuery {
    project_id: Option<String>,
}

#[derive(Serialize)]
struct MemoryLogBody {
    commits: Vec<MemoryCommit>,
}

#[derive(Serialize)]
struct MemoryBlameBody {
    path: String,
    blame: Vec<BlameEntry>,
}

#[derive(Debug, Deserialize)]
struct CommitRequest {
    #[serde(default)]
    message: String,
    #[serde(default)]
    changes: Vec<Change>,
    #[serde(default)]
    base: Option<String>,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
}

fn memory_book(
    identity: &Identity,
    scope: Option<&str>,
) -> Result<(&'static str, String), ApiError> {
    match scope {
        None | Some("team") => Ok(("team", String::new())),
        // `user` is the previous name of the personal book.
        Some("personal") | Some("user") => Ok(("personal", identity.user_id.clone())),
        Some(_) => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid memory scope",
        )),
    }
}

fn git_book(book: &str, identity: &Identity) -> Result<(&'static str, String), ApiError> {
    match book {
        "team.git" => Ok(("team", String::new())),
        "personal.git" | "user.git" => Ok(("personal", identity.user_id.clone())),
        _ => Err(ApiError::new(StatusCode::NOT_FOUND, "not found")),
    }
}

fn memory_repo(
    org_id: &str,
    scope: &str,
    user_id: &str,
    project_id: Option<&str>,
) -> Result<String, ApiError> {
    memory::memory_repo_id(org_id, scope, user_id, project_id).ok_or_else(|| {
        if scope == "team" && project_id.filter(|value| !value.is_empty()).is_none() {
            ApiError::new(StatusCode::BAD_REQUEST, "project_required")
        } else {
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "invalid memory repo")
        }
    })
}

async fn resolve_memory_repo(
    state: &AppState,
    identity: &Identity,
    scope: &str,
    user_id: &str,
    project_id: Option<&str>,
) -> Result<String, ApiError> {
    if scope == "team" {
        let Some(project_id) = project_id.filter(|value| !value.is_empty()) else {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, "project_required"));
        };
        require_project_write(state, identity, project_id).await?;
        return memory_repo(&identity.org_id, "team", "", Some(project_id));
    }
    memory_repo(&identity.org_id, scope, user_id, None)
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "memory task failed"))?
}

async fn get_memories(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
    query: Result<Query<MemoryQuery>, QueryRejection>,
) -> Result<Json<MemoryStore>, ApiError> {
    let Query(query) = query?;
    let (scope, user_id) = memory_book(&identity, query.scope.as_deref())?;
    let repo_id =
        resolve_memory_repo(&state, &identity, scope, &user_id, query.project.as_deref()).await?;
    let service = state.memories.clone();
    let store = blocking(move || service.read_store(&repo_id)).await?;
    Ok(Json(store))
}

/// Book-relative paths shown often and never opened. Prompt-time recall skips them.
async fn get_quiet_memories(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
) -> Result<Json<Value>, ApiError> {
    let paths = state
        .db
        .quiet_memory_paths(&identity.org_id)
        .await
        .map_err(database_error)?;
    Ok(Json(json!({ "paths": paths })))
}

fn tip_etag(tip: Option<&str>) -> String {
    format!("\"{}\"", tip.unwrap_or("empty"))
}

fn matches_etag(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.split(',').any(|tag| tag.trim() == etag))
}

fn validated_json(
    headers: &HeaderMap,
    etag: String,
    cache: &'static str,
    body: &impl Serialize,
) -> Response {
    let mut response = if matches_etag(headers, &etag) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        Json(body).into_response()
    };
    let map = response.headers_mut();
    if let Ok(value) = header::HeaderValue::from_str(&etag) {
        map.insert(header::ETAG, value);
    }
    map.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static(cache),
    );
    response
}

async fn get_memory_tree(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
    headers: HeaderMap,
    query: Result<Query<TreeQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query?;
    let (scope, user_id) = memory_book(&identity, query.scope.as_deref())?;
    let repo_id =
        resolve_memory_repo(&state, &identity, scope, &user_id, query.project.as_deref()).await?;
    let service = state.memories.clone();
    let open = query.open;
    let tree = blocking(move || service.read_tree(&repo_id, open.as_deref())).await?;
    Ok(validated_json(
        &headers,
        tip_etag(tree.tip.as_deref()),
        "private, no-cache",
        &tree,
    ))
}

async fn get_memory_blob(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
    UrlPath(sha): UrlPath<String>,
    query: Result<Query<MemoryQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query?;
    let (scope, user_id) = memory_book(&identity, query.scope.as_deref())?;
    let repo_id =
        resolve_memory_repo(&state, &identity, scope, &user_id, query.project.as_deref()).await?;
    let service = state.memories.clone();
    let etag = format!("\"{sha}\"");
    let text = blocking(move || service.read_blob(&repo_id, &sha)).await?;
    let mut response = text.to_string().into_response();
    let map = response.headers_mut();
    map.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    map.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, max-age=31536000, immutable"),
    );
    if let Ok(value) = header::HeaderValue::from_str(&etag) {
        map.insert(header::ETAG, value);
    }
    Ok(response)
}

async fn get_memory_tip(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
    headers: HeaderMap,
    query: Result<Query<MemoryQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query?;
    let (scope, user_id) = memory_book(&identity, query.scope.as_deref())?;
    let repo_id =
        resolve_memory_repo(&state, &identity, scope, &user_id, query.project.as_deref()).await?;
    let service = state.memories.clone();
    let (tip, seq) = blocking(move || service.read_tip(&repo_id)).await?;
    Ok(validated_json(
        &headers,
        tip_etag(tip.as_deref()),
        "no-cache",
        &json!({ "tip": tip, "seq": seq }),
    ))
}

async fn get_memory_log(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
    query: Result<Query<MemoryQuery>, QueryRejection>,
) -> Result<Json<MemoryLogBody>, ApiError> {
    let Query(query) = query?;
    let (scope, user_id) = memory_book(&identity, query.scope.as_deref())?;
    let repo_id =
        resolve_memory_repo(&state, &identity, scope, &user_id, query.project.as_deref()).await?;
    let service = state.memories.clone();
    let commits = blocking(move || service.read_log(&repo_id)).await?;
    Ok(Json(MemoryLogBody { commits }))
}

async fn get_memory_blame(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
    query: Result<Query<BlameQuery>, QueryRejection>,
) -> Result<Json<MemoryBlameBody>, ApiError> {
    let Query(query) = query?;
    let (scope, user_id) = memory_book(&identity, query.scope.as_deref())?;
    let repo_id =
        resolve_memory_repo(&state, &identity, scope, &user_id, query.project.as_deref()).await?;
    let service = state.memories.clone();
    let path = query.path;
    let blame_path = path.clone();
    let blame = blocking(move || service.read_blame(&repo_id, &blame_path)).await?;
    Ok(Json(MemoryBlameBody { path, blame }))
}

async fn post_memories(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
    query: Result<Query<CommitQuery>, QueryRejection>,
    body: Result<Json<CommitRequest>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query?;
    let Json(request) = body?;
    let (scope, user_id) = memory_book(&identity, query.scope.as_deref())?;
    let repo_id =
        resolve_memory_repo(&state, &identity, scope, &user_id, query.project.as_deref()).await?;
    let service = state.memories.clone();
    let edit = EditRequest {
        user_id: identity.user_id.clone(),
        label: identity
            .email
            .clone()
            .unwrap_or_else(|| identity.user_id.clone()),
        message: request.message,
        changes: request.changes,
        base: request.base,
        agent: request.agent,
        session_id: request.session_id.filter(|session| !session.is_empty()),
    };
    let outcome = blocking(move || service.edit(&repo_id, edit)).await?;
    if query.view.as_deref() == Some("tree") {
        return Ok(Json(outcome.tree()).into_response());
    }
    Ok(Json(outcome.store()).into_response())
}

async fn git_http(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
    UrlPath((book, path)): UrlPath<(String, String)>,
    request: Request,
) -> Result<Response, ApiError> {
    let (scope, user_id) = git_book(&book, &identity)?;
    let is_post = request.method() == Method::POST;
    let query = request.uri().query().unwrap_or("");
    let service_name = query_param(query, "service");
    // Prefer the header: git cannot append /info/refs onto remotes that already
    // carry ?project=. Query still works for non-git clients.
    let project = request
        .headers()
        .get("x-cadri-project")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| query_param(query, "project"));
    let gzip = request_is_gzip(request.headers())?;
    let body = axum::body::to_bytes(request.into_body(), MAX_BODY_BYTES)
        .await
        .map_err(|_| ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "memory push is too large"))?;
    let repo_id =
        resolve_memory_repo(&state, &identity, scope, &user_id, project.as_deref()).await?;
    let actor = identity.user_id.clone();
    let service = state.memories.clone();
    let reply = blocking(move || {
        let payload = if gzip {
            gunzip_capped(&body)?
        } else {
            body.to_vec()
        };
        service.serve_git(
            &repo_id,
            &path,
            is_post,
            service_name.as_deref(),
            &payload,
            &actor,
        )
    })
    .await?;
    let GitHttp::Ready { content_type, body } = reply;
    Ok(git_response(content_type, body))
}

fn request_is_gzip(headers: &HeaderMap) -> Result<bool, ApiError> {
    let Some(value) = headers.get(header::CONTENT_ENCODING) else {
        return Ok(false);
    };
    let encoding = value.to_str().unwrap_or("").trim().to_ascii_lowercase();
    match encoding.as_str() {
        "gzip" | "x-gzip" => Ok(true),
        "" | "identity" => Ok(false),
        _ => Err(ApiError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported content encoding",
        )),
    }
}

fn gunzip_capped(body: &[u8]) -> Result<Vec<u8>, ApiError> {
    use std::io::Read;
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(body)
        .take(MAX_BODY_BYTES as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "malformed gzip request body"))?;
    if out.len() > MAX_BODY_BYTES {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "decompressed request body is too large",
        ));
    }
    Ok(out)
}

fn query_param(query: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}=");
    query.split('&').find_map(|pair| {
        pair.strip_prefix(&prefix).and_then(|value| {
            // `git` appends a trailing slash to remotes that already carry a query
            // string (`…?project=proj_x` → `…?project=proj_x/`), so trim it.
            let value = value.trim_end_matches('/').to_string();
            (!value.is_empty()).then_some(value)
        })
    })
}

fn git_response(content_type: &'static str, body: Vec<u8>) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
        .into_response()
}

/// A memory commit as listed on a session, with the book it lives in.
#[derive(Serialize)]
struct LinkedCommit {
    book: &'static str,
    #[serde(flatten)]
    commit: MemoryCommit,
}

#[derive(Serialize)]
struct SessionRow {
    #[serde(flatten)]
    session: SessionRecord,
    memory_commits: Vec<LinkedCommit>,
}

#[derive(Serialize)]
struct SessionDetail {
    #[serde(flatten)]
    session: SessionRecord,
    messages: Vec<transcript::Message>,
    tool_calls: Vec<transcript::ToolCall>,
    plans: Vec<transcript::Plan>,
    canvases: Vec<transcript::Canvas>,
    memory_commits: Vec<LinkedCommit>,
}

#[derive(Serialize)]
struct CommitDetailBody {
    book: &'static str,
    #[serde(flatten)]
    detail: CommitDetail,
}

/// Commits from the personal book and each project team book the caller can see
/// that name a session.
async fn commits_by_session(
    state: &AppState,
    identity: &Identity,
) -> HashMap<String, Vec<LinkedCommit>> {
    let mut by_session: HashMap<String, Vec<LinkedCommit>> = HashMap::new();
    let mut books: Vec<(&'static str, String)> = Vec::new();
    if let Ok(projects) = state
        .db
        .list_projects(&identity.org_id, &identity.user_id)
        .await
    {
        for project in projects {
            if let Ok(repo_id) =
                memory_repo(&identity.org_id, "team", "", Some(&project.project_id))
            {
                books.push(("team", repo_id));
            }
        }
    }
    if let Ok(repo_id) = memory_repo(&identity.org_id, "personal", &identity.user_id, None) {
        books.push(("personal", repo_id));
    }
    for (book, repo_id) in books {
        let service = state.memories.clone();
        let commits = match blocking(move || service.read_log(&repo_id)).await {
            Ok(commits) => commits,
            Err(err) => {
                crate::telemetry::log_during_request(format!(
                    "memory log for {book} unavailable: {}",
                    err.message
                ));
                continue;
            }
        };
        for commit in commits {
            for session in linked_sessions(
                &commit.message,
                commit.session_id.as_deref(),
                &commit.author,
            ) {
                by_session.entry(session).or_default().push(LinkedCommit {
                    book,
                    commit: commit.clone(),
                });
            }
        }
    }
    by_session
}

async fn list_sessions(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
    query: Result<Query<SessionListQuery>, QueryRejection>,
) -> Result<Json<Vec<SessionRow>>, ApiError> {
    let Query(query) = query?;
    let sessions = state
        .db
        .list(&identity.org_id)
        .await
        .map_err(database_error)?;
    let mut visible = Vec::new();
    for session in sessions {
        if let Some(filter) = query.project_id.as_deref() {
            if session.project_id.as_deref() != Some(filter) {
                continue;
            }
        }
        let ok = state
            .db
            .session_visible(
                &identity.org_id,
                &identity.user_id,
                session.project_id.as_deref(),
                session.user_id.as_deref(),
            )
            .await
            .map_err(project_error)?;
        if ok {
            visible.push(session);
        }
    }
    let mut by_session = commits_by_session(&state, &identity).await;
    let rows = visible
        .into_iter()
        .map(|session| SessionRow {
            memory_commits: by_session.remove(&session.session_id).unwrap_or_default(),
            session,
        })
        .collect();
    Ok(Json(rows))
}

async fn get_session(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
    UrlPath(session_id): UrlPath<String>,
) -> Result<Json<SessionDetail>, ApiError> {
    let found = state
        .db
        .get(&identity.org_id, &session_id)
        .await
        .map_err(database_error)?;
    let stored = found.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "session not found"))?;
    let ok = state
        .db
        .session_visible(
            &identity.org_id,
            &identity.user_id,
            stored.session.project_id.as_deref(),
            stored.session.user_id.as_deref(),
        )
        .await
        .map_err(project_error)?;
    if !ok {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "session not found"));
    }
    let memory_commits = commits_by_session(&state, &identity)
        .await
        .remove(&session_id)
        .unwrap_or_default();
    Ok(Json(SessionDetail {
        session: stored.session,
        messages: stored.view.messages,
        tool_calls: stored.view.tool_calls,
        plans: stored.view.plans,
        canvases: stored.view.canvases,
        memory_commits,
    }))
}

/// `q` plus the session list's filters. `project_id=__unassigned__` means no project;
/// `from` and `to` are RFC 3339 and bound when the session started, `[from, to)`.
#[derive(Debug, Deserialize)]
struct SessionSearchQuery {
    q: Option<String>,
    limit: Option<usize>,
    project_id: Option<String>,
    harness: Option<String>,
    model: Option<String>,
    user_id: Option<String>,
    from: Option<String>,
    to: Option<String>,
}

/// One matching session: its metadata and its text, whole or cut to the best window.
#[derive(Serialize)]
struct SessionHit {
    #[serde(flatten)]
    session: SessionRecord,
    text: String,
    truncated: bool,
}

const SEARCH_LIMIT: usize = 3;
const SEARCH_MAX_LIMIT: usize = 10;

async fn search_sessions(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
    query: Result<Query<SessionSearchQuery>, QueryRejection>,
) -> Result<Json<Vec<SessionHit>>, ApiError> {
    let Query(query) = query?;
    let terms = crate::search::terms(query.q.as_deref().unwrap_or(""));
    if terms.is_empty() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "q is required"));
    }
    let limit = query
        .limit
        .unwrap_or(SEARCH_LIMIT)
        .clamp(1, SEARCH_MAX_LIMIT);
    let filter = |value: Option<String>| value.filter(|value| !value.is_empty());
    let time = |name: &str, value: Option<String>| match filter(value) {
        None => Ok(None),
        Some(value) => db::normalize_time(&value).map(Some).ok_or_else(|| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                format!("{name} must be an RFC 3339 time"),
            )
        }),
    };
    let filters = db::SessionSearch {
        user_id: identity.user_id.clone(),
        project_id: filter(query.project_id),
        harness: filter(query.harness),
        model: filter(query.model),
        owner: filter(query.user_id),
        from: time("from", query.from)?,
        to: time("to", query.to)?,
    };
    let found = state
        .db
        .search_sessions(&identity.org_id, &terms, &filters, limit)
        .await
        .map_err(database_error)?;
    let hits = found
        .into_iter()
        .map(|stored| {
            let (text, truncated) =
                crate::search::window(&crate::search::document(&stored.view), &terms);
            SessionHit {
                session: stored.session,
                text,
                truncated,
            }
        })
        .collect();
    Ok(Json(hits))
}

async fn get_memory_commit(
    State(state): State<AppState>,
    Extension(identity): Extension<Identity>,
    UrlPath(id): UrlPath<String>,
    query: Result<Query<MemoryQuery>, QueryRejection>,
) -> Result<Json<CommitDetailBody>, ApiError> {
    let Query(query) = query?;
    let (book, user_id) = memory_book(&identity, query.scope.as_deref())?;
    let repo_id =
        resolve_memory_repo(&state, &identity, book, &user_id, query.project.as_deref()).await?;
    let service = state.memories.clone();
    let detail = blocking(move || service.read_commit(&repo_id, &id)).await?;
    Ok(Json(CommitDetailBody { book, detail }))
}
