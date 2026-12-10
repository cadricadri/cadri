//! Postgres session store. Used when `CADRI_DATABASE_URL` is set.
//!
//! Schema changes are forward-only. A database written by a newer engine is
//! refused rather than migrated or emptied.

use std::time::Duration;

use sqlx::postgres::PgPoolOptions;
use sqlx::postgres::PgRow;
use sqlx::{Connection, PgPool, Row};

use crate::db::{self, IncomingSession, SessionFields, SessionRecord, SessionView, StoredSession};
use crate::schema::{self, Dialect};

pub(crate) const LATEST: i64 = 6;

/// Sessions read per batch when migration 4 fills `search_document`.
const REINDEX_BATCH: i64 = 200;

const LOCK_KEY: i64 = 4_102_186;

pub(crate) fn reject_future_schema(current: i64) -> Result<(), String> {
    if current > LATEST {
        Err(format!(
            "database schema version {current} is newer than this engine ({LATEST}); refusing to start"
        ))
    } else {
        Ok(())
    }
}

pub(crate) async fn connect(url: &str) -> Result<PgPool, String> {
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .acquire_timeout(Duration::from_secs(2))
        .connect(url)
        .await
        .map_err(|err| format!("failed to connect to postgres: {err}"))?;
    migrate(&pool).await?;
    schema::check_postgres(&pool).await?;
    Ok(pool)
}

pub(crate) async fn migrate(pool: &PgPool) -> Result<(), String> {
    let mut connection = pool
        .acquire()
        .await
        .map_err(|err| format!("failed to acquire postgres connection: {err}"))?;
    crate::telemetry::time_postgres(
        "migrate",
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(LOCK_KEY)
            .execute(&mut *connection),
    )
    .await
    .map_err(|err| format!("failed to lock schema migration: {err}"))?;
    let result = migrate_locked(&mut connection).await;
    let unlock = crate::telemetry::time_postgres(
        "migrate",
        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(LOCK_KEY)
            .execute(&mut *connection),
    )
    .await;
    result?;
    unlock.map_err(|err| format!("failed to unlock schema migration: {err}"))?;
    Ok(())
}

async fn migrate_locked(
    connection: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
) -> Result<(), String> {
    crate::telemetry::time_postgres(
        "migrate",
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                version INTEGER PRIMARY KEY,
                applied_at TEXT NOT NULL
            )",
        )
        .execute(&mut **connection),
    )
    .await
    .map_err(|err| format!("failed to create schema_migrations: {err}"))?;
    let current: i32 = crate::telemetry::time_postgres(
        "migrate",
        sqlx::query_scalar("SELECT COALESCE(MAX(version), 0) FROM schema_migrations")
            .fetch_one(&mut **connection),
    )
    .await
    .map_err(|err| format!("failed to read schema version: {err}"))?;
    reject_future_schema(i64::from(current))?;
    for version in (current + 1)..=i32::try_from(LATEST).expect("schema version fits in i32") {
        let mut transaction = crate::telemetry::time_postgres("migrate", connection.begin())
            .await
            .map_err(|err| format!("failed to start migration {version}: {err}"))?;
        for statement in migration_sql(i64::from(version)) {
            crate::telemetry::time_postgres(
                "migrate",
                sqlx::query(&statement).execute(&mut *transaction),
            )
            .await
            .map_err(|err| format!("migration {version} failed: {err}"))?;
        }
        if version == 4 {
            reindex_all(&mut transaction)
                .await
                .map_err(|err| format!("migration {version} failed: {err}"))?;
            // One GIN build after the fill is cheaper than updating the index row by row.
            crate::telemetry::time_postgres(
                "migrate",
                sqlx::query("CREATE INDEX sessions_search ON sessions USING GIN (search_document)")
                    .execute(&mut *transaction),
            )
            .await
            .map_err(|err| format!("migration {version} failed: {err}"))?;
        }
        crate::telemetry::time_postgres(
            "migrate",
            sqlx::query("INSERT INTO schema_migrations (version, applied_at) VALUES ($1, $2)")
                .bind(version)
                .bind(db::now())
                .execute(&mut *transaction),
        )
        .await
        .map_err(|err| format!("failed to record migration {version}: {err}"))?;
        transaction
            .commit()
            .await
            .map_err(|err| format!("failed to commit migration {version}: {err}"))?;
    }
    Ok(())
}

fn migration_sql(version: i64) -> Vec<String> {
    match version {
        1 => schema::create_statements(&schema::SESSIONS_V1, Dialect::Postgres, false),
        2 => [
            &schema::BILLING,
            &schema::BILLING_EVENTS,
            &schema::SEEN_USERS,
        ]
        .into_iter()
        .flat_map(|table| schema::create_statements(table, Dialect::Postgres, false))
        .collect(),
        3 => {
            let mut statements = vec![
                "ALTER TABLE sessions ADD COLUMN project_id TEXT".into(),
                "ALTER TABLE sessions ADD COLUMN cwd TEXT".into(),
                "ALTER TABLE sessions ADD COLUMN git_remote TEXT".into(),
                "ALTER TABLE sessions ADD COLUMN git_root TEXT".into(),
                "CREATE INDEX sessions_org_project ON sessions (org_id, project_id)".into(),
            ];
            statements.extend(schema::create_statements(
                &schema::PROJECTS,
                Dialect::Postgres,
                false,
            ));
            statements.extend(schema::create_statements(
                &schema::PROJECT_MEMBERS,
                Dialect::Postgres,
                false,
            ));
            statements
        }
        // Tokens only; a hit's text is rebuilt from `view`. The GIN index follows the fill.
        4 => vec!["ALTER TABLE sessions ADD COLUMN search_document TSVECTOR".into()],
        // Shipped. Staging and production already recorded version 5 for this table.
        5 => schema::create_statements(&schema::PROVISIONED_ORGS, Dialect::Postgres, false),
        6 => schema::create_statements(&schema::MEMORY_FILE_EVENTS, Dialect::Postgres, false),
        _ => Vec::new(),
    }
}

/// Fill `search_document` for every stored session, in batches so a large table is not
/// read at once.
async fn reindex_all(transaction: &mut sqlx::PgConnection) -> Result<(), String> {
    let mut after = (String::new(), String::new());
    loop {
        let rows = sqlx::query(
            "SELECT org_id, session_id, view FROM sessions
             WHERE (org_id, session_id) > ($1, $2)
             ORDER BY org_id, session_id
             LIMIT $3",
        )
        .bind(&after.0)
        .bind(&after.1)
        .bind(REINDEX_BATCH)
        .fetch_all(&mut *transaction)
        .await
        .map_err(|err| err.to_string())?;
        let Some(last) = rows.last() else {
            return Ok(());
        };
        after = (
            last.try_get("org_id").map_err(|err| err.to_string())?,
            last.try_get("session_id").map_err(|err| err.to_string())?,
        );
        for row in &rows {
            let org_id: String = row.try_get("org_id").map_err(|err| err.to_string())?;
            let session_id: String = row.try_get("session_id").map_err(|err| err.to_string())?;
            let view: String = row.try_get("view").map_err(|err| err.to_string())?;
            let view: SessionView = serde_json::from_str(&view).unwrap_or_default();
            sqlx::query(
                "UPDATE sessions SET search_document = to_tsvector('english', $3)
                 WHERE org_id = $1 AND session_id = $2",
            )
            .bind(&org_id)
            .bind(&session_id)
            .bind(crate::search::index_text(&view))
            .execute(&mut *transaction)
            .await
            .map_err(|err| err.to_string())?;
        }
    }
}

/// Sessions in `org_id` the caller may see that match any of `terms`, best first.
pub(crate) async fn search(
    pool: &PgPool,
    org_id: &str,
    terms: &[String],
    filters: &db::SessionSearch,
    limit: usize,
) -> Result<Vec<StoredSession>, String> {
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let sql = schema::render(
        &format!(
            "SELECT {columns}, view
             FROM sessions, to_tsquery('english', ?1) query
             WHERE sessions.org_id = ?2 AND search_document @@ query {filters}
             ORDER BY ts_rank_cd(search_document, query) DESC
             LIMIT ?10",
            columns = schema::SESSION_COLUMNS,
            filters = schema::SESSION_SEARCH_FILTERS,
        ),
        Dialect::Postgres,
    );
    let rows = crate::telemetry::time_postgres(
        "session_search",
        sqlx::query(&sql)
            .bind(crate::search::tsquery(terms))
            .bind(org_id)
            .bind(&filters.user_id)
            .bind(&filters.project_id)
            .bind(&filters.harness)
            .bind(&filters.model)
            .bind(&filters.owner)
            .bind(&filters.from)
            .bind(&filters.to)
            .bind(limit as i64)
            .fetch_all(pool),
    )
    .await
    .map_err(|err| format!("failed to search sessions: {err}"))?;
    rows.iter().map(stored_from_row).collect()
}

pub(crate) async fn check(pool: &PgPool) -> Result<(), String> {
    crate::telemetry::time_postgres("check", sqlx::query("SELECT 1").execute(pool))
        .await
        .map(|_| ())
        .map_err(|err| err.to_string())
}

fn search_index_rejected(err: &sqlx::Error) -> bool {
    let text = err.to_string();
    text.contains("tsvector") || text.contains("string is too long")
}

pub(crate) async fn upsert(
    pool: &PgPool,
    org_id: &str,
    user_id: &str,
    incoming: &IncomingSession,
) -> Result<SessionRecord, String> {
    let write = db::session_write(incoming);
    let exists = schema::render(
        "SELECT 1 FROM sessions WHERE org_id = ?1 AND session_id = ?2",
        Dialect::Postgres,
    );
    let inserted = crate::telemetry::time_postgres(
        "session_read",
        sqlx::query_scalar::<_, i32>(&exists)
            .bind(org_id)
            .bind(&write.thread_id)
            .fetch_optional(pool),
    )
    .await
    .map_err(|err| err.to_string())?
    .is_none();
    let timestamp = db::now();
    let upsert_sql = schema::session_upsert(Dialect::Postgres);
    // Search indexing must not fail the upload. A tsvector limit is the same
    // class of failure as an oversized transcript: the session is the record.
    let searches = [write.search_text.as_str(), ""];
    for (attempt, search) in searches.into_iter().enumerate() {
        match crate::telemetry::time_postgres(
            "session_upsert",
            sqlx::query(&upsert_sql)
                .bind(org_id)
                .bind(&write.thread_id)
                .bind(&incoming.hook_event)
                .bind(&timestamp)
                .bind(user_id)
                .bind(&incoming.harness)
                .bind(&incoming.harness_version)
                .bind(&incoming.model)
                .bind(&incoming.model_version)
                .bind(&incoming.timestamp)
                .bind(&write.preview)
                .bind(write.bytes)
                .bind(&write.view_json)
                .bind(&write.prompt)
                .bind(&write.started_at)
                .bind(&write.ended_at)
                .bind(write.user_turns)
                .bind(&write.summary_model)
                .bind(write.assistant_turns)
                .bind(write.tool_calls)
                .bind(&write.tool_counts)
                .bind(write.has_writes)
                .bind(&incoming.project_id)
                .bind(&incoming.cwd)
                .bind(&incoming.git_remote)
                .bind(&incoming.git_root)
                .bind(search)
                .execute(pool),
        )
        .await
        {
            Ok(_) => break,
            Err(err) if attempt == 0 && search_index_rejected(&err) => {
                eprintln!(
                    "session {} stored without a search index: {err}",
                    write.thread_id
                );
            }
            Err(err) => return Err(format!("failed to store session: {err}")),
        }
    }
    if let Err(err) = record_memory_events(
        pool,
        org_id,
        &write.thread_id,
        &write.memory_shown,
        &write.memory_opened,
    )
    .await
    {
        eprintln!(
            "failed to record memory events for {}: {err}",
            write.thread_id
        );
    }
    if inserted {
        crate::telemetry::observe_session(write.bytes as u64);
    }
    load_record(pool, org_id, &write.thread_id)
        .await?
        .ok_or_else(|| "stored session was not readable".to_string())
}

async fn record_memory_events(
    pool: &PgPool,
    org_id: &str,
    session_id: &str,
    shown: &[String],
    opened: &[String],
) -> Result<(), String> {
    let delete = schema::render(
        "DELETE FROM memory_file_events WHERE org_id = ?1 AND session_id = ?2",
        Dialect::Postgres,
    );
    crate::telemetry::time_postgres(
        "memory_events",
        sqlx::query(&delete)
            .bind(org_id)
            .bind(session_id)
            .execute(pool),
    )
    .await
    .map_err(|err| err.to_string())?;
    let mut paths: std::collections::BTreeMap<String, (bool, bool)> =
        std::collections::BTreeMap::new();
    for path in shown {
        if !path.is_empty() {
            paths.entry(path.clone()).or_default().0 = true;
        }
    }
    for path in opened {
        if !path.is_empty() {
            paths.entry(path.clone()).or_default().1 = true;
        }
    }
    let insert = schema::render(
        "INSERT INTO memory_file_events (org_id, session_id, path, shown, opened)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        Dialect::Postgres,
    );
    for (path, (was_shown, was_opened)) in paths {
        crate::telemetry::time_postgres(
            "memory_events",
            sqlx::query(&insert)
                .bind(org_id)
                .bind(session_id)
                .bind(&path)
                .bind(was_shown as i64)
                .bind(was_opened as i64)
                .execute(pool),
        )
        .await
        .map_err(|err| err.to_string())?;
    }
    Ok(())
}

pub(crate) async fn quiet_memory_paths(pool: &PgPool, org_id: &str) -> Result<Vec<String>, String> {
    let sql = schema::render(
        "SELECT path FROM memory_file_events
         WHERE org_id = ?1
         GROUP BY path
         HAVING SUM(shown) >= ?2 AND SUM(opened) = 0
         ORDER BY path",
        Dialect::Postgres,
    );
    let rows = crate::telemetry::time_postgres(
        "memory_events",
        sqlx::query_scalar::<_, String>(&sql)
            .bind(org_id)
            .bind(db::QUIET_SHOWN_SESSIONS)
            .fetch_all(pool),
    )
    .await
    .map_err(|err| format!("failed to list quiet memory paths: {err}"))?;
    Ok(rows)
}

pub(crate) async fn list(pool: &PgPool, org_id: &str) -> Result<Vec<SessionRecord>, String> {
    let sql = schema::session_list(Dialect::Postgres);
    let rows = crate::telemetry::time_postgres(
        "session_read",
        sqlx::query(&sql).bind(org_id).fetch_all(pool),
    )
    .await
    .map_err(|err| format!("failed to list sessions: {err}"))?;
    let mut sessions = rows
        .iter()
        .map(record_from_row)
        .collect::<Result<Vec<_>, _>>()?;
    sessions.sort_by(|left, right| right.ended_at.cmp(&left.ended_at));
    Ok(sessions)
}

pub(crate) async fn get(
    pool: &PgPool,
    org_id: &str,
    session_id: &str,
) -> Result<Option<StoredSession>, String> {
    let sql = schema::session_with_view(Dialect::Postgres);
    let row = crate::telemetry::time_postgres(
        "session_read",
        sqlx::query(&sql)
            .bind(org_id)
            .bind(session_id)
            .fetch_optional(pool),
    )
    .await
    .map_err(|err| format!("failed to read session: {err}"))?;
    row.as_ref().map(stored_from_row).transpose()
}

fn stored_from_row(row: &PgRow) -> Result<StoredSession, String> {
    let view = row
        .try_get::<String, _>("view")
        .ok()
        .and_then(|raw| serde_json::from_str::<SessionView>(&raw).ok())
        .unwrap_or_default();
    Ok(StoredSession {
        session: record_from_row(row)?,
        view,
    })
}

pub(crate) async fn contributor_counts(pool: &PgPool) -> Result<Vec<i64>, String> {
    let sql = schema::contributor_counts(Dialect::Postgres);
    let rows = crate::telemetry::time_postgres(
        "contributors",
        sqlx::query_scalar::<_, i64>(&sql).fetch_all(pool),
    )
    .await
    .map_err(|err| err.to_string())?;
    Ok(rows)
}

async fn load_record(
    pool: &PgPool,
    org_id: &str,
    session_id: &str,
) -> Result<Option<SessionRecord>, String> {
    let sql = schema::session_by_id(Dialect::Postgres);
    let row = crate::telemetry::time_postgres(
        "session_read",
        sqlx::query(&sql)
            .bind(org_id)
            .bind(session_id)
            .fetch_optional(pool),
    )
    .await
    .map_err(|err| err.to_string())?;
    row.as_ref().map(record_from_row).transpose()
}

fn record_from_row(row: &PgRow) -> Result<SessionRecord, String> {
    let fields = SessionFields {
        session_id: row.try_get("session_id").map_err(|err| err.to_string())?,
        hook_event: row.try_get("hook_event").map_err(|err| err.to_string())?,
        created_at: row.try_get("created_at").map_err(|err| err.to_string())?,
        updated_at: row.try_get("updated_at").map_err(|err| err.to_string())?,
        user_id: row.try_get("user_id").map_err(|err| err.to_string())?,
        harness: row.try_get("harness").map_err(|err| err.to_string())?,
        harness_version: row
            .try_get("harness_version")
            .map_err(|err| err.to_string())?,
        model: row.try_get("model").map_err(|err| err.to_string())?,
        model_version: row
            .try_get("model_version")
            .map_err(|err| err.to_string())?,
        client_timestamp: row
            .try_get("client_timestamp")
            .map_err(|err| err.to_string())?,
        prompt: row.try_get("prompt").map_err(|err| err.to_string())?,
        preview: row.try_get("preview").map_err(|err| err.to_string())?,
        started_at: row.try_get("started_at").map_err(|err| err.to_string())?,
        ended_at: row.try_get("ended_at").map_err(|err| err.to_string())?,
        user_turns: row.try_get("user_turns").map_err(|err| err.to_string())?,
        assistant_turns: row
            .try_get("assistant_turns")
            .map_err(|err| err.to_string())?,
        tool_calls: row.try_get("tool_calls").map_err(|err| err.to_string())?,
        tool_counts: row.try_get("tool_counts").map_err(|err| err.to_string())?,
        has_writes: row.try_get("has_writes").map_err(|err| err.to_string())?,
        bytes: row.try_get("bytes").map_err(|err| err.to_string())?,
        project_id: row.try_get("project_id").map_err(|err| err.to_string())?,
        cwd: row.try_get("cwd").map_err(|err| err.to_string())?,
        git_remote: row.try_get("git_remote").map_err(|err| err.to_string())?,
        git_root: row.try_get("git_root").map_err(|err| err.to_string())?,
    };
    Ok(db::record_from_fields(fields))
}

use crate::projects::{
    can_access, is_owner, normalize_git_remote, CreateProject, Project, ProjectError,
    UpdateProject, Visibility,
};
use crate::schema::MAX_PROJECTS_PER_ORG;

fn map_project_row(row: &PgRow) -> Result<Project, ProjectError> {
    let visibility_raw: String = row
        .try_get("visibility")
        .map_err(|_| ProjectError::NotFound)?;
    let visibility = Visibility::parse(&visibility_raw).ok_or(ProjectError::BadVisibility)?;
    Ok(Project {
        project_id: row
            .try_get("project_id")
            .map_err(|_| ProjectError::NotFound)?,
        name: row.try_get("name").map_err(|_| ProjectError::NotFound)?,
        git_remote: row
            .try_get("git_remote")
            .map_err(|_| ProjectError::NotFound)?,
        visibility,
        created_by: row
            .try_get("created_by")
            .map_err(|_| ProjectError::NotFound)?,
        created_at: row
            .try_get("created_at")
            .map_err(|_| ProjectError::NotFound)?,
        updated_at: row
            .try_get("updated_at")
            .map_err(|_| ProjectError::NotFound)?,
    })
}

pub(crate) async fn get_project(
    pool: &PgPool,
    org_id: &str,
    project_id: &str,
) -> Result<Option<Project>, ProjectError> {
    let row = sqlx::query(
        "SELECT project_id, name, git_remote, visibility, created_by, created_at, updated_at
         FROM projects WHERE org_id = $1 AND project_id = $2",
    )
    .bind(org_id)
    .bind(project_id)
    .fetch_optional(pool)
    .await
    .map_err(|_| ProjectError::NotFound)?;
    row.as_ref().map(map_project_row).transpose()
}

pub(crate) async fn project_member_role(
    pool: &PgPool,
    org_id: &str,
    project_id: &str,
    user_id: &str,
) -> Result<Option<String>, ProjectError> {
    sqlx::query_scalar(
        "SELECT role FROM project_members
         WHERE org_id = $1 AND project_id = $2 AND user_id = $3",
    )
    .bind(org_id)
    .bind(project_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await
    .map_err(|_| ProjectError::NotFound)
}

pub(crate) async fn list_projects(
    pool: &PgPool,
    org_id: &str,
    user_id: &str,
) -> Result<Vec<Project>, ProjectError> {
    let rows = sqlx::query(
        "SELECT project_id, name, git_remote, visibility, created_by, created_at, updated_at
         FROM projects WHERE org_id = $1 ORDER BY updated_at DESC",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(|_| ProjectError::NotFound)?;
    let mut out = Vec::new();
    for row in rows {
        let project = map_project_row(&row)?;
        let member = project_member_role(pool, org_id, &project.project_id, user_id)
            .await?
            .is_some();
        if can_access(&project, user_id, member) {
            out.push(project);
        }
    }
    Ok(out)
}

pub(crate) async fn create_project(
    pool: &PgPool,
    org_id: &str,
    user_id: &str,
    body: &CreateProject,
) -> Result<Project, ProjectError> {
    let name = body.name.trim();
    if name.is_empty() || name.len() > 200 {
        return Err(ProjectError::BadName);
    }
    let git_remote = body.git_remote.as_deref().and_then(normalize_git_remote);
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM projects WHERE org_id = $1")
        .bind(org_id)
        .fetch_one(pool)
        .await
        .map_err(|_| ProjectError::NotFound)?;
    if count >= MAX_PROJECTS_PER_ORG {
        return Err(ProjectError::Limit);
    }
    if let Some(remote) = &git_remote {
        let taken: Option<i32> =
            sqlx::query_scalar("SELECT 1 FROM projects WHERE org_id = $1 AND git_remote = $2")
                .bind(org_id)
                .bind(remote)
                .fetch_optional(pool)
                .await
                .map_err(|_| ProjectError::NotFound)?;
        if taken.is_some() {
            return Err(ProjectError::RemoteTaken);
        }
    }
    let project_id = format!(
        "proj_{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let now = db::now();
    sqlx::query(
        "INSERT INTO projects (
            org_id, project_id, name, git_remote, visibility, created_by, created_at, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $7)",
    )
    .bind(org_id)
    .bind(&project_id)
    .bind(name)
    .bind(&git_remote)
    .bind(body.visibility.as_str())
    .bind(user_id)
    .bind(&now)
    .execute(pool)
    .await
    .map_err(|_| ProjectError::NotFound)?;
    sqlx::query(
        "INSERT INTO project_members (org_id, project_id, user_id, role, created_at)
         VALUES ($1, $2, $3, 'owner', $4)",
    )
    .bind(org_id)
    .bind(&project_id)
    .bind(user_id)
    .bind(&now)
    .execute(pool)
    .await
    .map_err(|_| ProjectError::NotFound)?;
    get_project(pool, org_id, &project_id)
        .await?
        .ok_or(ProjectError::NotFound)
}

pub(crate) async fn update_project(
    pool: &PgPool,
    org_id: &str,
    project_id: &str,
    user_id: &str,
    body: &UpdateProject,
) -> Result<Project, ProjectError> {
    let project = get_project(pool, org_id, project_id)
        .await?
        .ok_or(ProjectError::NotFound)?;
    let role = project_member_role(pool, org_id, project_id, user_id).await?;
    if !is_owner(&project, user_id, role.as_deref()) {
        return Err(ProjectError::Forbidden);
    }
    let name = body
        .name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(project.name.as_str());
    if name.len() > 200 {
        return Err(ProjectError::BadName);
    }
    let visibility = body.visibility.unwrap_or(project.visibility);
    let git_remote = match &body.git_remote {
        Some(raw) if raw.trim().is_empty() => None,
        Some(raw) => Some(normalize_git_remote(raw).ok_or(ProjectError::BadName)?),
        None => project.git_remote.clone(),
    };
    if let Some(remote) = &git_remote {
        let taken: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM projects WHERE org_id = $1 AND git_remote = $2 AND project_id <> $3",
        )
        .bind(org_id)
        .bind(remote)
        .bind(project_id)
        .fetch_optional(pool)
        .await
        .map_err(|_| ProjectError::NotFound)?;
        if taken.is_some() {
            return Err(ProjectError::RemoteTaken);
        }
    }
    let now = db::now();
    sqlx::query(
        "UPDATE projects SET name = $3, git_remote = $4, visibility = $5, updated_at = $6
         WHERE org_id = $1 AND project_id = $2",
    )
    .bind(org_id)
    .bind(project_id)
    .bind(name)
    .bind(&git_remote)
    .bind(visibility.as_str())
    .bind(&now)
    .execute(pool)
    .await
    .map_err(|_| ProjectError::NotFound)?;
    get_project(pool, org_id, project_id)
        .await?
        .ok_or(ProjectError::NotFound)
}

pub(crate) async fn add_project_member(
    pool: &PgPool,
    org_id: &str,
    project_id: &str,
    actor_id: &str,
    member_id: &str,
    role: &str,
) -> Result<(), ProjectError> {
    let project = get_project(pool, org_id, project_id)
        .await?
        .ok_or(ProjectError::NotFound)?;
    let actor_role = project_member_role(pool, org_id, project_id, actor_id).await?;
    if !is_owner(&project, actor_id, actor_role.as_deref()) {
        return Err(ProjectError::Forbidden);
    }
    if role != "owner" && role != "member" {
        return Err(ProjectError::BadVisibility);
    }
    let now = db::now();
    sqlx::query(
        "INSERT INTO project_members (org_id, project_id, user_id, role, created_at)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (org_id, project_id, user_id) DO UPDATE SET role = EXCLUDED.role",
    )
    .bind(org_id)
    .bind(project_id)
    .bind(member_id)
    .bind(role)
    .bind(&now)
    .execute(pool)
    .await
    .map_err(|_| ProjectError::NotFound)?;
    Ok(())
}

pub(crate) async fn remove_project_member(
    pool: &PgPool,
    org_id: &str,
    project_id: &str,
    actor_id: &str,
    member_id: &str,
) -> Result<(), ProjectError> {
    let project = get_project(pool, org_id, project_id)
        .await?
        .ok_or(ProjectError::NotFound)?;
    let actor_role = project_member_role(pool, org_id, project_id, actor_id).await?;
    if !is_owner(&project, actor_id, actor_role.as_deref()) {
        return Err(ProjectError::Forbidden);
    }
    sqlx::query(
        "DELETE FROM project_members
         WHERE org_id = $1 AND project_id = $2 AND user_id = $3",
    )
    .bind(org_id)
    .bind(project_id)
    .bind(member_id)
    .execute(pool)
    .await
    .map_err(|_| ProjectError::NotFound)?;
    Ok(())
}

pub(crate) async fn session_visible(
    pool: &PgPool,
    org_id: &str,
    user_id: &str,
    project_id: Option<&str>,
    session_user_id: Option<&str>,
) -> Result<bool, ProjectError> {
    let Some(project_id) = project_id.filter(|value| !value.is_empty()) else {
        return Ok(session_user_id == Some(user_id));
    };
    let Some(project) = get_project(pool, org_id, project_id).await? else {
        return Ok(false);
    };
    let member = project_member_role(pool, org_id, project_id, user_id)
        .await?
        .is_some();
    Ok(can_access(&project, user_id, member))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_newer_schema_version_is_refused() {
        assert!(reject_future_schema(LATEST).is_ok());
        assert!(reject_future_schema(LATEST + 1).is_err());
    }

    fn database_url() -> Option<String> {
        let url = std::env::var("CADRI_DATABASE_URL").ok()?;
        let url = url.trim();
        if url.is_empty() {
            None
        } else {
            Some(url.to_string())
        }
    }

    #[tokio::test]
    async fn upsert_keeps_harness_and_replaces_the_view() {
        let Some(url) = database_url() else {
            if std::env::var("CADRI_REQUIRE_POSTGRES").ok().as_deref() == Some("1") {
                panic!("CADRI_REQUIRE_POSTGRES=1 but CADRI_DATABASE_URL is empty");
            }
            return;
        };
        let pool = connect(&url).await.expect("connect");
        let org = format!("pg-{}", uuid_ish());
        let incoming = IncomingSession {
            thread_id: None,
            session_id: Some("s1".into()),
            content: r#"{"type":"user","message":{"role":"user","content":"fix the login"},"timestamp":"2026-10-07T18:00:00.000Z"}"#.into(),
            trajectory: None,
            hook_event: Some("stop".into()),
            timestamp: None,
            conversation: None,
            transcript_text: None,
            harness: Some("cursor".into()),
            harness_version: None,
            model: Some("composer".into()),
            model_version: None,
            compaction_summary: None,
            project_id: None,
            cwd: None,
            git_remote: None,
            git_root: None,
        };
        let stored = upsert(&pool, &org, "user-1", &incoming)
            .await
            .expect("insert");
        assert_eq!(stored.harness.as_deref(), Some("cursor"));
        assert_eq!(stored.prompt.as_deref(), Some("fix the login"));

        let rewrite = IncomingSession {
            harness: None,
            model: None,
            content: r#"{"type":"user","message":{"role":"user","content":"fix the login"},"timestamp":"2026-10-07T18:00:00.000Z"}
{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Done."}]},"timestamp":"2026-10-07T18:01:00.000Z"}"#.into(),
            ..incoming
        };
        let updated = upsert(&pool, &org, "user-1", &rewrite)
            .await
            .expect("update");
        assert_eq!(updated.harness.as_deref(), Some("cursor"));
        assert_eq!(updated.model.as_deref(), Some("composer"));
        let fetched = get(&pool, &org, "s1").await.expect("get").expect("row");
        assert!(fetched.view.messages.len() >= 2);
        let listed = list(&pool, &org).await.expect("list");
        assert_eq!(listed.len(), 1);
        sqlx::query("DELETE FROM sessions WHERE org_id = $1")
            .bind(&org)
            .execute(&pool)
            .await
            .expect("cleanup");
    }

    fn chat(prompt: &str, reply: &str) -> String {
        let user = serde_json::json!({
            "type": "user",
            "message": {"role": "user", "content": prompt},
            "timestamp": "2026-10-07T18:00:00.000Z",
        });
        let assistant = serde_json::json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [{"type": "text", "text": reply}]},
            "timestamp": "2026-10-07T18:01:00.000Z",
        });
        format!("{user}\n{assistant}")
    }

    fn session(id: &str, content: String, project_id: Option<&str>) -> IncomingSession {
        IncomingSession {
            thread_id: None,
            session_id: Some(id.into()),
            content,
            trajectory: None,
            hook_event: None,
            timestamp: None,
            conversation: None,
            transcript_text: None,
            harness: Some("cursor".into()),
            harness_version: None,
            model: None,
            model_version: None,
            compaction_summary: None,
            project_id: project_id.map(str::to_string),
            cwd: None,
            git_remote: None,
            git_root: None,
        }
    }

    #[tokio::test]
    async fn search_finds_sessions_by_their_text() {
        let Some(url) = database_url() else {
            return;
        };
        let pool = connect(&url).await.expect("connect");
        let org = format!("pg-search-{}", uuid_ish());
        let reply = "We dropped Redis; the TTLs drifted.";
        let cache = session("cache", chat("why is the cache slow", reply), None);
        let hidden = session("hidden", chat("redis again", reply), Some("missing"));
        let login = session("login", chat("fix the login", "Fixed the check."), None);
        upsert(&pool, &org, "u", &cache).await.expect("cache");
        upsert(&pool, &org, "u", &hidden).await.expect("hidden");
        upsert(&pool, &org, "u", &login).await.expect("login");

        let terms = crate::search::terms("redis ttls");
        let mine = db::SessionSearch {
            user_id: "u".into(),
            ..Default::default()
        };
        let found = search(&pool, &org, &terms, &mine, 5).await.expect("search");
        assert_eq!(ids(&found), ["cache"]);
        let every_filter = db::SessionSearch {
            user_id: "u".into(),
            project_id: Some("__unassigned__".into()),
            harness: Some("cursor".into()),
            model: None,
            owner: Some("u".into()),
            from: Some("2000-01-01T00:00:00.000Z".into()),
            to: Some("2999-01-01T00:00:00.000Z".into()),
        };
        let found = search(&pool, &org, &terms, &every_filter, 5)
            .await
            .expect("filtered");
        assert_eq!(ids(&found), ["cache"]);
        let other_harness = db::SessionSearch {
            harness: Some("codex".into()),
            ..every_filter
        };
        let found = search(&pool, &org, &terms, &other_harness, 5)
            .await
            .expect("other harness");
        assert!(found.is_empty());
        let found = search(&pool, "someone-else", &terms, &mine, 5)
            .await
            .expect("other org");
        assert!(found.is_empty());

        let rewrite = session("cache", chat("why is the cache slow", "LRU size."), None);
        upsert(&pool, &org, "u", &rewrite).await.expect("rewrite");
        let found = search(&pool, &org, &terms, &mine, 5).await.expect("after");
        assert!(found.is_empty());

        sqlx::query("DELETE FROM sessions WHERE org_id = $1")
            .bind(&org)
            .execute(&pool)
            .await
            .expect("cleanup");
    }

    fn ids(found: &[StoredSession]) -> Vec<&str> {
        found
            .iter()
            .map(|stored| stored.session.session_id.as_str())
            .collect()
    }

    /// Needs a server where this user may create databases; it builds a version 3 schema.
    #[tokio::test]
    async fn migration_4_indexes_sessions_already_stored() {
        let Some(url) = database_url() else {
            return;
        };
        let admin = PgPool::connect(&url).await.expect("admin");
        let name = format!("cadri_mig_{}", uuid_ish().replace('-', "_"));
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&admin)
            .await
            .expect("create database");
        let base = url.rsplit_once('/').map(|(base, _)| base).unwrap_or(&url);
        let fresh = PgPool::connect(&format!("{base}/{name}"))
            .await
            .expect("fresh");
        sqlx::query("CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)")
            .execute(&fresh)
            .await
            .expect("migrations table");
        for version in 1..=3 {
            for statement in migration_sql(version) {
                sqlx::query(&statement)
                    .execute(&fresh)
                    .await
                    .expect("old migration");
            }
            sqlx::query("INSERT INTO schema_migrations VALUES ($1, 'then')")
                .bind(version as i32)
                .execute(&fresh)
                .await
                .expect("record");
        }
        let view = db::session_write(&session(
            "kept",
            chat("deploy day", "The freeze is tied to the release cut."),
            None,
        ))
        .view_json;
        sqlx::query(
            "INSERT INTO sessions (org_id, session_id, created_at, updated_at, user_id, view)
             VALUES ('org', 'kept', 'then', 'then', 'u', $1)",
        )
        .bind(view)
        .execute(&fresh)
        .await
        .expect("old session");

        migrate(&fresh).await.expect("migrate");
        schema::check_postgres(&fresh).await.expect("schema");
        let terms = crate::search::terms("freeze");
        let mine = db::SessionSearch {
            user_id: "u".into(),
            ..Default::default()
        };
        let found = search(&fresh, "org", &terms, &mine, 5)
            .await
            .expect("search");
        assert_eq!(ids(&found), ["kept"]);

        fresh.close().await;
        sqlx::query(&format!("DROP DATABASE {name}"))
            .execute(&admin)
            .await
            .expect("drop database");
    }

    /// Staging and production recorded version 5 when it created `provisioned_orgs`.
    /// Rewriting that migration left `memory_file_events` missing and the engine
    /// crash-looping. Version 6 has to add the table on top of that database.
    #[tokio::test]
    async fn migration_6_adds_memory_file_events_after_shipped_version_5() {
        let Some(url) = database_url() else {
            return;
        };
        let admin = PgPool::connect(&url).await.expect("admin");
        let name = format!("cadri_mig6_{}", uuid_ish().replace('-', "_"));
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&admin)
            .await
            .expect("create database");
        let base = url.rsplit_once('/').map(|(base, _)| base).unwrap_or(&url);
        let fresh = PgPool::connect(&format!("{base}/{name}"))
            .await
            .expect("fresh");
        sqlx::query("CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL)")
            .execute(&fresh)
            .await
            .expect("migrations table");
        for version in 1..=5 {
            for statement in migration_sql(version) {
                sqlx::query(&statement)
                    .execute(&fresh)
                    .await
                    .expect("shipped migration");
            }
            if version == 4 {
                sqlx::query("CREATE INDEX sessions_search ON sessions USING GIN (search_document)")
                    .execute(&fresh)
                    .await
                    .expect("search index");
            }
            sqlx::query("INSERT INTO schema_migrations VALUES ($1, 'then')")
                .bind(version as i32)
                .execute(&fresh)
                .await
                .expect("record");
        }
        let missing: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS (
                 SELECT 1 FROM information_schema.tables
                 WHERE table_schema = 'public' AND table_name = 'memory_file_events'
             )",
        )
        .fetch_one(&fresh)
        .await
        .expect("table lookup");
        assert!(
            missing,
            "version 5 must not already have memory_file_events"
        );

        migrate(&fresh).await.expect("migrate");
        schema::check_postgres(&fresh).await.expect("schema");
        sqlx::query("SELECT path FROM memory_file_events WHERE org_id = 'org'")
            .fetch_optional(&fresh)
            .await
            .expect("memory_file_events is readable");

        fresh.close().await;
        sqlx::query(&format!("DROP DATABASE {name}"))
            .execute(&admin)
            .await
            .expect("drop database");
    }

    fn uuid_ish() -> String {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        format!("{nanos}-{}", std::process::id())
    }
}
