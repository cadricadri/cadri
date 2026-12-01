//! Smart HTTP coverage the race suite does not exercise: empty-book clone,
//! shallow clone, and a second org that cannot fetch another team's tip.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::http::HeaderMap;
use axum::Router;

use cadri_core::auth::{AuthFuture, Authenticated, Authenticator, Identity};
use cadri_core::db;
use cadri_core::memory::testing::{assemble, MemoryService};

#[tokio::test(flavor = "multi_thread")]
async fn empty_team_book_clones_with_unborn_head() {
    let root = temp();
    let (addr, app) = serve(&root).await;
    let project = create_team_project(&app, "org-a", "ada").await;
    let config = git_config(&root, "org-a", "ada", &project);
    let clone = root.join("empty-clone");
    let url = format!("http://{addr}/git/team.git");
    assert_ok(git(&clone, &config, &["clone", &url, "."]));
    let listed = git(&clone, &config, &["ls-remote", &url, "refs/heads/main"]);
    assert_ok(listed.clone());
    assert!(
        text(&listed.stdout).trim().is_empty(),
        "empty book has no main tip: {}",
        text(&listed.stdout)
    );
    let _ = fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread")]
async fn shallow_clone_gets_the_tip_tree() {
    let root = temp();
    let (addr, app) = serve(&root).await;
    let project = create_team_project(&app, "org-a", "ada").await;
    let config = git_config(&root, "org-a", "ada", &project);
    let origin = root.join("origin");
    let url = format!("http://{addr}/git/team.git");
    assert_ok(git(&origin, &config, &["init", "-b", "main"]));
    commit_file(&origin, &config, "first.md", "one\n", "first", "ada");
    commit_file(&origin, &config, "second.md", "two\n", "second", "ada");
    assert_ok(git(
        &origin,
        &config,
        &["push", &url, "HEAD:refs/heads/main"],
    ));
    let tip = rev_parse(&origin, &config, "HEAD");

    let shallow = root.join("shallow");
    assert_ok(git(
        &shallow,
        &config,
        &["clone", "--depth", "1", &url, "."],
    ));
    assert_eq!(rev_parse(&shallow, &config, "HEAD"), tip);
    assert_eq!(
        fs::read_to_string(shallow.join("second.md")).unwrap(),
        "two\n"
    );
    let depth = git(&shallow, &config, &["rev-list", "--count", "HEAD"]);
    assert_ok(depth.clone());
    assert_eq!(text(&depth.stdout).trim(), "1");
    let _ = fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread")]
async fn another_org_cannot_fetch_this_team_book() {
    let root = temp();
    let (addr, app) = serve(&root).await;
    let project_a = create_team_project(&app, "org-a", "ada").await;
    let project_b = create_team_project(&app, "org-b", "bob").await;
    let a_config = git_config(&root, "org-a", "ada", &project_a);
    let b_config = git_config(&root, "org-b", "bob", &project_b);
    let origin = root.join("origin");
    let url = format!("http://{addr}/git/team.git");
    assert_ok(git(&origin, &a_config, &["init", "-b", "main"]));
    let tip = commit_file(
        &origin,
        &a_config,
        "secret.md",
        "org-a only\n",
        "secret",
        "ada",
    );
    assert_ok(git(
        &origin,
        &a_config,
        &["push", &url, "HEAD:refs/heads/main"],
    ));

    let a_listed = git(&origin, &a_config, &["ls-remote", &url, "refs/heads/main"]);
    assert_ok(a_listed.clone());
    assert!(
        text(&a_listed.stdout).contains(&tip),
        "owner sees tip: {}",
        text(&a_listed.stdout)
    );

    let b_listed = git(
        &root.join("other"),
        &b_config,
        &["ls-remote", &url, "refs/heads/main"],
    );
    assert_ok(b_listed.clone());
    assert!(
        text(&b_listed.stdout).trim().is_empty(),
        "other org must not see org-a's tip: {}",
        text(&b_listed.stdout)
    );

    let spy = root.join("spy");
    assert_ok(git(&spy, &b_config, &["clone", &url, "."]));
    assert!(!spy.join("secret.md").exists());
    let _ = fs::remove_dir_all(root);
}

/// Git gzips a smart-HTTP POST only when the body exceeds LARGE_PACKET_MAX
/// (65520 bytes). A protocol v2 fetch of these commits is about 1KB and stays
/// uncompressed, which is what CI observed (`Content-Length: 990`, no
/// `Content-Encoding`). Fetch still has to succeed. Gzip decoding is covered
/// by `gzip_upload_pack_request_matches_the_plain_request`.
#[tokio::test(flavor = "multi_thread")]
async fn fetch_with_many_local_commits_succeeds() {
    let root = temp();
    let (addr, app) = serve(&root).await;
    let project = create_team_project(&app, "org-a", "ada").await;
    let config = git_config(&root, "org-a", "ada", &project);
    let url = format!("http://{addr}/git/team.git");
    let origin = root.join("origin");
    assert_ok(git(&origin, &config, &["init", "-b", "main"]));
    commit_file(&origin, &config, "base.md", "base\n", "base", "ada");
    assert_ok(git(
        &origin,
        &config,
        &["push", &url, "HEAD:refs/heads/main"],
    ));
    let local = root.join("local");
    assert_ok(git(&local, &config, &["clone", &url, "."]));
    for n in 0..120 {
        commit_file(
            &local,
            &config,
            &format!("local-{n}.md"),
            "x\n",
            &format!("local {n}"),
            "ada",
        );
    }
    let tip = commit_file(&origin, &config, "remote.md", "remote\n", "remote", "ada");
    assert_ok(git(
        &origin,
        &config,
        &["push", &url, "HEAD:refs/heads/main"],
    ));

    let output = Command::new("git")
        .current_dir(&local)
        .env("GIT_CONFIG_GLOBAL", &config)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_TRACE_CURL", "1")
        .env("GIT_TRACE_CURL_NO_DATA", "1")
        .args(["fetch", "origin"])
        .output()
        .unwrap();
    let trace = text(&output.stderr);
    assert!(output.status.success(), "fetch failed:\n{trace}");
    let lowered = trace.to_ascii_lowercase();
    assert!(
        lowered.contains("post /git/team.git/git-upload-pack"),
        "git did not POST upload-pack:\n{trace}"
    );
    if let Some(header) = lowered
        .lines()
        .find(|line| line.contains("send header: content-encoding:"))
    {
        assert!(
            header.contains("content-encoding: gzip")
                || header.contains("content-encoding: x-gzip"),
            "git used an unexpected content-encoding:\n{trace}"
        );
    }
    assert_eq!(rev_parse(&local, &config, "origin/main"), tip);
    let _ = fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread")]
async fn gzip_upload_pack_request_matches_the_plain_request() {
    let root = temp();
    let app = serve_router(&root);
    let project = create_team_project(&app, "org-a", "ada").await;
    let plain = post_upload_pack(&app, &project, None, upload_pack_body()).await;
    assert_eq!(plain.0, 200);
    let gzipped = post_upload_pack(&app, &project, Some("gzip"), gzip(&upload_pack_body())).await;
    assert_eq!(gzipped.0, 200);
    assert_eq!(gzipped.1, plain.1);
    let identity = post_upload_pack(&app, &project, Some("identity"), upload_pack_body()).await;
    assert_eq!(identity.0, 200);
    let _ = fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread")]
async fn malformed_gzip_body_is_a_bad_request() {
    let root = temp();
    let app = serve_router(&root);
    let project = create_team_project(&app, "org-a", "ada").await;
    let response =
        post_upload_pack(&app, &project, Some("gzip"), b"not gzip at all".to_vec()).await;
    assert_eq!(response.0, 400);
    let mut truncated = gzip(&upload_pack_body());
    truncated.truncate(truncated.len() - 4);
    let response = post_upload_pack(&app, &project, Some("gzip"), truncated).await;
    assert_eq!(response.0, 400);
    let _ = fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread")]
async fn gzip_body_that_expands_past_the_cap_is_rejected() {
    let root = temp();
    let app = serve_router(&root);
    let project = create_team_project(&app, "org-a", "ada").await;
    let bomb = gzip(&vec![0u8; 32 * 1024 * 1024 + 1]);
    assert!(bomb.len() < 1024 * 1024);
    let response = post_upload_pack(&app, &project, Some("gzip"), bomb).await;
    assert_eq!(response.0, 413);
    let _ = fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_content_encoding_is_unsupported() {
    let root = temp();
    let app = serve_router(&root);
    let project = create_team_project(&app, "org-a", "ada").await;
    let response = post_upload_pack(&app, &project, Some("br"), upload_pack_body()).await;
    assert_eq!(response.0, 415);
    let _ = fs::remove_dir_all(root);
}

fn upload_pack_body() -> Vec<u8> {
    b"0000".to_vec()
}

fn gzip(data: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn serve_router(root: &Path) -> Router {
    let memories = MemoryService::open_local(root.join("memories"), false);
    assemble(
        db::open(&root.join("transcripts.db")).unwrap(),
        Arc::new(OrgHeader),
        None,
        memories,
    )
}

async fn post_upload_pack(
    app: &Router,
    project: &str,
    encoding: Option<&str>,
    body: Vec<u8>,
) -> (u16, Vec<u8>) {
    use tower::ServiceExt;
    let mut request = axum::http::Request::builder()
        .method("POST")
        .uri("/git/team.git/git-upload-pack")
        .header("x-cadri-org", "org-a")
        .header("x-cadri-user", "ada")
        .header("x-cadri-project", project)
        .header("git-protocol", "version=2")
        .header("content-type", "application/x-git-upload-pack-request");
    if let Some(encoding) = encoding {
        request = request.header("content-encoding", encoding);
    }
    let response = app
        .clone()
        .oneshot(request.body(axum::body::Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, bytes.to_vec())
}

async fn create_team_project(app: &Router, org: &str, user: &str) -> String {
    use tower::ServiceExt;
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/projects")
                .header("content-type", "application/json")
                .header("x-cadri-org", org)
                .header("x-cadri-user", user)
                .body(axum::body::Body::from(
                    r#"{"name":"demo","visibility":"team"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::CREATED);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    json["project_id"].as_str().expect("project_id").to_string()
}

async fn serve(root: &Path) -> (std::net::SocketAddr, Router) {
    let app = serve_router(root);
    let addr = listen(app.clone()).await;
    (addr, app)
}

async fn listen(app: Router) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

struct OrgHeader;

impl Authenticator for OrgHeader {
    fn mode(&self) -> &'static str {
        "test"
    }

    fn authenticate<'a>(&'a self, headers: &'a HeaderMap) -> AuthFuture<'a> {
        Box::pin(async move {
            let org = header_value(headers, "x-cadri-org").unwrap_or_else(|| "default".into());
            let user = header_value(headers, "x-cadri-user").unwrap_or_else(|| "default".into());
            Ok(Authenticated::from(Identity {
                user_id: user,
                email: None,
                org_id: org,
                org_name: None,
            }))
        })
    }
}

fn header_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn commit_file(
    dir: &Path,
    config: &Path,
    name: &str,
    content: &str,
    message: &str,
    user: &str,
) -> String {
    fs::write(dir.join(name), content).unwrap();
    assert_ok(git(dir, config, &["add", name]));
    let message_path = dir.join("COMMIT_EDITMSG_CADRI");
    fs::write(
        &message_path,
        format!(
            "{message}\n\nCadri-Author-Kind: human\nCadri-Author-Id: {user}\nCadri-Author-Label: {user}\n"
        ),
    )
    .unwrap();
    assert_ok(git(dir, config, &["commit", "-F", "COMMIT_EDITMSG_CADRI"]));
    rev_parse(dir, config, "HEAD")
}

fn rev_parse(dir: &Path, config: &Path, rev: &str) -> String {
    let output = git(dir, config, &["rev-parse", rev]);
    assert_ok(output.clone());
    text(&output.stdout).trim().to_string()
}

fn git_config(root: &Path, org: &str, user: &str, project: &str) -> PathBuf {
    let config = root.join(format!("{org}-{user}.gitconfig"));
    fs::write(
        &config,
        format!(
            "[http]\n\textraHeader = x-cadri-org: {org}\n\textraHeader = x-cadri-user: {user}\n\textraHeader = X-Cadri-Project: {project}\n[user]\n\tname = {user}\n\temail = {user}@cadri.local\n"
        ),
    )
    .unwrap();
    config
}

struct GitOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl Clone for GitOutput {
    fn clone(&self) -> Self {
        Self {
            status: self.status,
            stdout: self.stdout.clone(),
            stderr: self.stderr.clone(),
        }
    }
}

fn git(dir: &Path, config: &Path, args: &[&str]) -> GitOutput {
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent).ok();
    }
    fs::create_dir_all(dir).ok();
    let output = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", config)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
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
        text(&output.stdout),
        text(&output.stderr)
    );
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn temp() -> PathBuf {
    static TEMPS: AtomicU64 = AtomicU64::new(0);
    let n = TEMPS.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "cadri-git-http-{}-{}-{}",
        std::process::id(),
        n,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&path).unwrap();
    path
}
