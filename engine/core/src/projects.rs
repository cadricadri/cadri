//! Projects under an org: create, list, ACL, git remote normalization.

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::schema;

/// Who can see a project's sessions and that project's team memory book.
///
/// - [`Visibility::Team`] — every account on this Cadri team (WorkOS org).
/// - [`Visibility::Private`] — only the creator and people they add as project
///   members. There is no separate "invite" visibility: sharing a private
///   project means adding members (or later changing visibility to `team`).
///   Org admins do not bypass private.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Visibility {
    #[default]
    Team,
    Private,
}

impl Visibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Team => "team",
            Self::Private => "private",
        }
    }

    /// Parse a stored or request value. Legacy `"invite"` means private
    /// (member-only access).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "team" => Some(Self::Team),
            "private" | "invite" => Some(Self::Private),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Project {
    pub project_id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_remote: Option<String>,
    pub visibility: Visibility,
    pub created_by: String,
    /// ISO-8601 UTC, same convention as session `created_at` / `updated_at`.
    pub created_at: String,
    /// ISO-8601 UTC, same convention as session `created_at` / `updated_at`.
    pub updated_at: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateProject {
    pub name: String,
    #[serde(default)]
    pub git_remote: Option<String>,
    #[serde(default)]
    pub visibility: Visibility,
}

/// Fields an owner may change on an existing project (`PATCH /api/projects/{id}`).
#[derive(Debug, Clone, Deserialize)]
pub struct UpdateProject {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub git_remote: Option<String>,
    #[serde(default)]
    pub visibility: Option<Visibility>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectError {
    NotFound,
    Forbidden,
    Limit,
    RemoteTaken,
    BadVisibility,
    BadName,
}

impl ProjectError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound => "project_not_found",
            Self::Forbidden => "project_forbidden",
            Self::Limit => "project_limit",
            Self::RemoteTaken => "git_remote_taken",
            Self::BadVisibility => "invalid_visibility",
            Self::BadName => "invalid_name",
        }
    }
}

/// Strip userinfo, trailing `.git`, lowercase host.
pub fn normalize_git_remote(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let without_git = raw
        .strip_suffix(".git")
        .unwrap_or(raw)
        .trim_end_matches('/');
    // scp-like: git@host:path
    if !without_git.contains("://") {
        if let Some((user_host, path)) = without_git.split_once(':') {
            if user_host.contains('@') {
                let host = user_host
                    .rsplit_once('@')
                    .map(|(_, host)| host)
                    .unwrap_or(user_host)
                    .to_ascii_lowercase();
                let path = path.trim_start_matches('/').trim_end_matches(".git");
                return Some(format!("ssh://{host}/{path}"));
            }
        }
        return Some(without_git.to_string());
    }
    let (scheme, rest) = without_git.split_once("://")?;
    let rest = rest.split('@').next_back().unwrap_or(rest);
    let (host_port, path) = match rest.split_once('/') {
        Some((host, path)) => (host, format!("/{path}")),
        None => (rest, String::new()),
    };
    let host_port = host_port.to_ascii_lowercase();
    let path = path.trim_end_matches('/').trim_end_matches(".git");
    Some(format!(
        "{}://{}{}",
        scheme.to_ascii_lowercase(),
        host_port,
        path
    ))
}

fn new_project_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("proj_{nanos:x}")
}

pub fn can_access(project: &Project, user_id: &str, is_member: bool) -> bool {
    match project.visibility {
        Visibility::Team => true,
        Visibility::Private => project.created_by == user_id || is_member,
    }
}

pub fn can_write(project: &Project, user_id: &str, is_member: bool) -> bool {
    can_access(project, user_id, is_member)
}

pub fn is_owner(project: &Project, user_id: &str, role: Option<&str>) -> bool {
    role == Some("owner") || project.created_by == user_id
}

pub fn create(
    connection: &Connection,
    org_id: &str,
    user_id: &str,
    body: &CreateProject,
) -> Result<Project, ProjectError> {
    let name = body.name.trim();
    if name.is_empty() || name.len() > 200 {
        return Err(ProjectError::BadName);
    }
    let git_remote = body.git_remote.as_deref().and_then(normalize_git_remote);
    let count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM projects WHERE org_id = ?1",
            params![org_id],
            |row| row.get(0),
        )
        .map_err(|_| ProjectError::NotFound)?;
    if count >= schema::MAX_PROJECTS_PER_ORG {
        return Err(ProjectError::Limit);
    }
    if let Some(remote) = &git_remote {
        let taken: bool = connection
            .query_row(
                "SELECT 1 FROM projects WHERE org_id = ?1 AND git_remote = ?2",
                params![org_id, remote],
                |_| Ok(1_i64),
            )
            .optional()
            .map_err(|_| ProjectError::NotFound)?
            .is_some();
        if taken {
            return Err(ProjectError::RemoteTaken);
        }
    }
    let project_id = new_project_id();
    let now = crate::db::now();
    connection
        .execute(
            "INSERT INTO projects (
                org_id, project_id, name, git_remote, visibility, created_by, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
            params![
                org_id,
                project_id,
                name,
                git_remote,
                body.visibility.as_str(),
                user_id,
                now
            ],
        )
        .map_err(|_| ProjectError::NotFound)?;
    connection
        .execute(
            "INSERT INTO project_members (org_id, project_id, user_id, role, created_at)
             VALUES (?1, ?2, ?3, 'owner', ?4)",
            params![org_id, project_id, user_id, now],
        )
        .map_err(|_| ProjectError::NotFound)?;
    get(connection, org_id, &project_id)?.ok_or(ProjectError::NotFound)
}

pub fn get(
    connection: &Connection,
    org_id: &str,
    project_id: &str,
) -> Result<Option<Project>, ProjectError> {
    connection
        .query_row(
            "SELECT project_id, name, git_remote, visibility, created_by, created_at, updated_at
             FROM projects WHERE org_id = ?1 AND project_id = ?2",
            params![org_id, project_id],
            row_to_project,
        )
        .optional()
        .map_err(|_| ProjectError::NotFound)
}

pub fn list_visible(
    connection: &Connection,
    org_id: &str,
    user_id: &str,
) -> Result<Vec<Project>, ProjectError> {
    let mut statement = connection
        .prepare(
            "SELECT project_id, name, git_remote, visibility, created_by, created_at, updated_at
             FROM projects WHERE org_id = ?1 ORDER BY updated_at DESC",
        )
        .map_err(|_| ProjectError::NotFound)?;
    let rows = statement
        .query_map(params![org_id], row_to_project)
        .map_err(|_| ProjectError::NotFound)?;
    let mut out = Vec::new();
    for row in rows {
        let project = row.map_err(|_| ProjectError::NotFound)?;
        let member = member_role(connection, org_id, &project.project_id, user_id)?.is_some();
        if can_access(&project, user_id, member) {
            out.push(project);
        }
    }
    Ok(out)
}

/// Apply an owner update to name, git remote, and/or visibility.
pub fn update_project(
    connection: &Connection,
    org_id: &str,
    project_id: &str,
    user_id: &str,
    body: &UpdateProject,
) -> Result<Project, ProjectError> {
    let project = get(connection, org_id, project_id)?.ok_or(ProjectError::NotFound)?;
    let role = member_role(connection, org_id, project_id, user_id)?;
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
        let taken: bool = connection
            .query_row(
                "SELECT 1 FROM projects WHERE org_id = ?1 AND git_remote = ?2 AND project_id <> ?3",
                params![org_id, remote, project_id],
                |_| Ok(1_i64),
            )
            .optional()
            .map_err(|_| ProjectError::NotFound)?
            .is_some();
        if taken {
            return Err(ProjectError::RemoteTaken);
        }
    }
    let now = crate::db::now();
    connection
        .execute(
            "UPDATE projects SET name = ?3, git_remote = ?4, visibility = ?5, updated_at = ?6
             WHERE org_id = ?1 AND project_id = ?2",
            params![
                org_id,
                project_id,
                name,
                git_remote,
                visibility.as_str(),
                now
            ],
        )
        .map_err(|_| ProjectError::NotFound)?;
    get(connection, org_id, project_id)?.ok_or(ProjectError::NotFound)
}

pub fn member_role(
    connection: &Connection,
    org_id: &str,
    project_id: &str,
    user_id: &str,
) -> Result<Option<String>, ProjectError> {
    connection
        .query_row(
            "SELECT role FROM project_members
             WHERE org_id = ?1 AND project_id = ?2 AND user_id = ?3",
            params![org_id, project_id, user_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| ProjectError::NotFound)
}

pub fn add_member(
    connection: &Connection,
    org_id: &str,
    project_id: &str,
    actor_id: &str,
    member_id: &str,
    role: &str,
) -> Result<(), ProjectError> {
    let project = get(connection, org_id, project_id)?.ok_or(ProjectError::NotFound)?;
    let actor_role = member_role(connection, org_id, project_id, actor_id)?;
    if !is_owner(&project, actor_id, actor_role.as_deref()) {
        return Err(ProjectError::Forbidden);
    }
    if role != "owner" && role != "member" {
        return Err(ProjectError::BadVisibility);
    }
    let now = crate::db::now();
    connection
        .execute(
            "INSERT INTO project_members (org_id, project_id, user_id, role, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (org_id, project_id, user_id) DO UPDATE SET role = excluded.role",
            params![org_id, project_id, member_id, role, now],
        )
        .map_err(|_| ProjectError::NotFound)?;
    Ok(())
}

pub fn remove_member(
    connection: &Connection,
    org_id: &str,
    project_id: &str,
    actor_id: &str,
    member_id: &str,
) -> Result<(), ProjectError> {
    let project = get(connection, org_id, project_id)?.ok_or(ProjectError::NotFound)?;
    let actor_role = member_role(connection, org_id, project_id, actor_id)?;
    if !is_owner(&project, actor_id, actor_role.as_deref()) {
        return Err(ProjectError::Forbidden);
    }
    connection
        .execute(
            "DELETE FROM project_members
             WHERE org_id = ?1 AND project_id = ?2 AND user_id = ?3",
            params![org_id, project_id, member_id],
        )
        .map_err(|_| ProjectError::NotFound)?;
    Ok(())
}

fn row_to_project(row: &rusqlite::Row<'_>) -> rusqlite::Result<Project> {
    let visibility_raw: String = row.get(3)?;
    let visibility = Visibility::parse(&visibility_raw).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            3,
            rusqlite::types::Type::Text,
            format!("unknown visibility {visibility_raw}").into(),
        )
    })?;
    Ok(Project {
        project_id: row.get(0)?,
        name: row.get(1)?,
        git_remote: row.get(2)?,
        visibility,
        created_by: row.get(4)?,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
    })
}

/// Whether `user_id` may see this session row under project ACL.
pub fn session_visible(
    connection: &Connection,
    org_id: &str,
    user_id: &str,
    project_id: Option<&str>,
    session_user_id: Option<&str>,
) -> Result<bool, ProjectError> {
    let Some(project_id) = project_id.filter(|value| !value.is_empty()) else {
        return Ok(session_user_id == Some(user_id));
    };
    let Some(project) = get(connection, org_id, project_id)? else {
        return Ok(false);
    };
    let member = member_role(connection, org_id, project_id, user_id)?.is_some();
    Ok(can_access(&project, user_id, member))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    #[test]
    fn session_visibility_follows_project_acl() {
        let connection = db::open_in_memory().unwrap();
        let org = "org_a";
        let ada = "user_ada";
        let sam = "user_sam";
        let team = create(
            &connection,
            org,
            ada,
            &CreateProject {
                name: "shared".into(),
                git_remote: None,
                visibility: Visibility::Team,
            },
        )
        .unwrap();
        let private = create(
            &connection,
            org,
            ada,
            &CreateProject {
                name: "secret".into(),
                git_remote: None,
                visibility: Visibility::Private,
            },
        )
        .unwrap();

        assert!(session_visible(&connection, org, sam, Some(&team.project_id), Some(ada)).unwrap());
        assert!(
            !session_visible(&connection, org, sam, Some(&private.project_id), Some(ada)).unwrap()
        );
        assert!(
            session_visible(&connection, org, ada, Some(&private.project_id), Some(ada)).unwrap()
        );
        // Unassigned sessions stay with the uploader until attached.
        assert!(session_visible(&connection, org, ada, None, Some(ada)).unwrap());
        assert!(!session_visible(&connection, org, sam, None, Some(ada)).unwrap());
        assert!(!session_visible(&connection, org, sam, Some("missing"), Some(ada)).unwrap());
    }

    #[test]
    fn normalizes_https_and_ssh_remotes() {
        assert_eq!(
            normalize_git_remote("https://User:pass@GitHub.com/Org/Repo.git").as_deref(),
            Some("https://github.com/Org/Repo")
        );
        assert_eq!(
            normalize_git_remote("git@github.com:Org/Repo.git").as_deref(),
            Some("ssh://github.com/Org/Repo")
        );
    }

    #[test]
    fn invite_string_means_private() {
        assert_eq!(Visibility::parse("invite"), Some(Visibility::Private));
        assert_eq!(Visibility::parse("private"), Some(Visibility::Private));
        assert_eq!(Visibility::parse("team"), Some(Visibility::Team));
    }
}
