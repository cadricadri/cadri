//! SQLite by default. Postgres when `CADRI_DATABASE_URL` is set (hosted engine).

use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use sqlx::PgPool;

use crate::db::{self, IncomingSession, SessionRecord, StoredSession};
use crate::pg;
use crate::projects::{self, CreateProject, Project, ProjectError, UpdateProject};

/// One open engine database. Cheap to clone: SQLite is an `Arc`, Postgres is a pool handle.
#[derive(Clone)]
pub struct Database {
    kind: Kind,
}

#[derive(Clone)]
enum Kind {
    Sqlite(Arc<Mutex<Connection>>),
    Postgres(PgPool),
}

impl Database {
    pub fn sqlite(connection: Connection) -> Self {
        Self {
            kind: Kind::Sqlite(Arc::new(Mutex::new(connection))),
        }
    }

    /// Connects, migrates forward, and returns a pool of 8 connections.
    pub async fn connect_postgres(url: &str) -> Result<Self, String> {
        let pool = pg::connect(url).await?;
        Ok(Self {
            kind: Kind::Postgres(pool),
        })
    }

    pub fn is_postgres(&self) -> bool {
        matches!(self.kind, Kind::Postgres(_))
    }

    pub fn sqlite_connection(&self) -> Option<Arc<Mutex<Connection>>> {
        match &self.kind {
            Kind::Sqlite(connection) => Some(Arc::clone(connection)),
            Kind::Postgres(_) => None,
        }
    }

    pub fn pg_pool(&self) -> Option<&PgPool> {
        match &self.kind {
            Kind::Postgres(pool) => Some(pool),
            Kind::Sqlite(_) => None,
        }
    }

    pub(crate) async fn check(&self) -> Result<(), String> {
        match &self.kind {
            Kind::Sqlite(connection) => {
                let connection = lock(connection)?;
                db::check(&connection).map_err(|err| err.to_string())
            }
            Kind::Postgres(pool) => pg::check(pool).await,
        }
    }

    pub(crate) async fn upsert(
        &self,
        org_id: &str,
        user_id: &str,
        incoming: &IncomingSession,
    ) -> Result<SessionRecord, String> {
        match &self.kind {
            Kind::Sqlite(connection) => {
                let connection = lock(connection)?;
                db::upsert(&connection, org_id, user_id, incoming).map_err(|err| err.to_string())
            }
            Kind::Postgres(pool) => pg::upsert(pool, org_id, user_id, incoming).await,
        }
    }

    pub(crate) async fn list(&self, org_id: &str) -> Result<Vec<SessionRecord>, String> {
        match &self.kind {
            Kind::Sqlite(connection) => {
                let connection = lock(connection)?;
                db::list(&connection, org_id).map_err(|err| err.to_string())
            }
            Kind::Postgres(pool) => pg::list(pool, org_id).await,
        }
    }

    pub(crate) async fn get(
        &self,
        org_id: &str,
        session_id: &str,
    ) -> Result<Option<StoredSession>, String> {
        match &self.kind {
            Kind::Sqlite(connection) => {
                let connection = lock(connection)?;
                db::get(&connection, org_id, session_id).map_err(|err| err.to_string())
            }
            Kind::Postgres(pool) => pg::get(pool, org_id, session_id).await,
        }
    }

    pub(crate) async fn search_sessions(
        &self,
        org_id: &str,
        terms: &[String],
        filters: &db::SessionSearch,
        limit: usize,
    ) -> Result<Vec<db::StoredSession>, String> {
        match &self.kind {
            Kind::Sqlite(connection) => {
                let connection = lock(connection)?;
                db::search(&connection, org_id, terms, filters, limit)
                    .map_err(|err| err.to_string())
            }
            Kind::Postgres(pool) => pg::search(pool, org_id, terms, filters, limit).await,
        }
    }

    pub(crate) async fn quiet_memory_paths(&self, org_id: &str) -> Result<Vec<String>, String> {
        match &self.kind {
            Kind::Sqlite(connection) => {
                let connection = lock(connection)?;
                db::quiet_memory_paths(&connection, org_id).map_err(|err| err.to_string())
            }
            Kind::Postgres(pool) => pg::quiet_memory_paths(pool, org_id).await,
        }
    }

    pub(crate) async fn contributor_counts(&self) -> Result<Vec<i64>, String> {
        match &self.kind {
            Kind::Sqlite(connection) => {
                let connection = lock(connection)?;
                let mut statement = connection
                    .prepare(&crate::schema::contributor_counts(
                        crate::schema::Dialect::Sqlite,
                    ))
                    .map_err(|err| err.to_string())?;
                let rows = statement
                    .query_map([], |row| row.get::<_, i64>(0))
                    .map_err(|err| err.to_string())?;
                rows.collect::<Result<Vec<_>, _>>()
                    .map_err(|err| err.to_string())
            }
            Kind::Postgres(pool) => pg::contributor_counts(pool).await,
        }
    }

    pub(crate) async fn create_project(
        &self,
        org_id: &str,
        user_id: &str,
        body: &CreateProject,
    ) -> Result<Project, ProjectError> {
        match &self.kind {
            Kind::Sqlite(connection) => {
                let connection = lock(connection).map_err(|_| ProjectError::NotFound)?;
                projects::create(&connection, org_id, user_id, body)
            }
            Kind::Postgres(pool) => pg::create_project(pool, org_id, user_id, body).await,
        }
    }

    pub(crate) async fn list_projects(
        &self,
        org_id: &str,
        user_id: &str,
    ) -> Result<Vec<Project>, ProjectError> {
        match &self.kind {
            Kind::Sqlite(connection) => {
                let connection = lock(connection).map_err(|_| ProjectError::NotFound)?;
                projects::list_visible(&connection, org_id, user_id)
            }
            Kind::Postgres(pool) => pg::list_projects(pool, org_id, user_id).await,
        }
    }

    pub(crate) async fn get_project(
        &self,
        org_id: &str,
        project_id: &str,
    ) -> Result<Option<Project>, ProjectError> {
        match &self.kind {
            Kind::Sqlite(connection) => {
                let connection = lock(connection).map_err(|_| ProjectError::NotFound)?;
                projects::get(&connection, org_id, project_id)
            }
            Kind::Postgres(pool) => pg::get_project(pool, org_id, project_id).await,
        }
    }

    pub(crate) async fn update_project(
        &self,
        org_id: &str,
        project_id: &str,
        user_id: &str,
        body: &UpdateProject,
    ) -> Result<Project, ProjectError> {
        match &self.kind {
            Kind::Sqlite(connection) => {
                let connection = lock(connection).map_err(|_| ProjectError::NotFound)?;
                projects::update_project(&connection, org_id, project_id, user_id, body)
            }
            Kind::Postgres(pool) => {
                pg::update_project(pool, org_id, project_id, user_id, body).await
            }
        }
    }

    pub(crate) async fn project_member_role(
        &self,
        org_id: &str,
        project_id: &str,
        user_id: &str,
    ) -> Result<Option<String>, ProjectError> {
        match &self.kind {
            Kind::Sqlite(connection) => {
                let connection = lock(connection).map_err(|_| ProjectError::NotFound)?;
                projects::member_role(&connection, org_id, project_id, user_id)
            }
            Kind::Postgres(pool) => {
                pg::project_member_role(pool, org_id, project_id, user_id).await
            }
        }
    }

    pub(crate) async fn add_project_member(
        &self,
        org_id: &str,
        project_id: &str,
        actor_id: &str,
        member_id: &str,
        role: &str,
    ) -> Result<(), ProjectError> {
        match &self.kind {
            Kind::Sqlite(connection) => {
                let connection = lock(connection).map_err(|_| ProjectError::NotFound)?;
                projects::add_member(&connection, org_id, project_id, actor_id, member_id, role)
            }
            Kind::Postgres(pool) => {
                pg::add_project_member(pool, org_id, project_id, actor_id, member_id, role).await
            }
        }
    }

    pub(crate) async fn remove_project_member(
        &self,
        org_id: &str,
        project_id: &str,
        actor_id: &str,
        member_id: &str,
    ) -> Result<(), ProjectError> {
        match &self.kind {
            Kind::Sqlite(connection) => {
                let connection = lock(connection).map_err(|_| ProjectError::NotFound)?;
                projects::remove_member(&connection, org_id, project_id, actor_id, member_id)
            }
            Kind::Postgres(pool) => {
                pg::remove_project_member(pool, org_id, project_id, actor_id, member_id).await
            }
        }
    }

    pub(crate) async fn session_visible(
        &self,
        org_id: &str,
        user_id: &str,
        project_id: Option<&str>,
        session_user_id: Option<&str>,
    ) -> Result<bool, ProjectError> {
        match &self.kind {
            Kind::Sqlite(connection) => {
                let connection = lock(connection).map_err(|_| ProjectError::NotFound)?;
                projects::session_visible(&connection, org_id, user_id, project_id, session_user_id)
            }
            Kind::Postgres(pool) => {
                pg::session_visible(pool, org_id, user_id, project_id, session_user_id).await
            }
        }
    }
}

fn lock(connection: &Mutex<Connection>) -> Result<std::sync::MutexGuard<'_, Connection>, String> {
    connection
        .lock()
        .map_err(|_| "database lock poisoned".to_string())
}
