//! Path and object-id helpers shared across the memory git modules.

pub(super) const MAX_FILE_BYTES: usize = 1024 * 1024;
/// Per-file cap, counted in Unicode scalar values. Root `MEMORY.md` is smaller.
pub(super) const MAX_FILE_CHARS: usize = 65_536;
/// The always-loaded book index. Session start shows this many characters.
pub(super) const MAX_ROOT_MEMORY_CHARS: usize = 3_000;
/// Combined size of root `*.md` files other than `MEMORY.md`.
pub(super) const MAX_CORE_CHARS: usize = 65_536;
/// Directories between the book root and a file. `components/api/http/handlers/gotchas.md` is 4.
pub(super) const MAX_DEPTH: usize = 4;
pub(super) const FILE_TOO_LONG: &str = "memory file is over 65536 characters";
pub(super) const ROOT_MEMORY_TOO_LONG: &str = "root MEMORY.md is over 3000 characters";
pub(super) const CORE_TOO_LONG: &str = "core memory is over 65536 characters";
pub(super) const PATH_TOO_DEEP: &str = "memory path is too deep";
pub(super) const ZERO: &str = "0000000000000000000000000000000000000000";

pub(super) fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len && value.chars().all(|ch| ch.is_ascii_hexdigit())
}

/// Object-store key for a book. Derived from the verified identity so SQLite does
/// not need a map. WorkOS `user_*` / `org_*` / `proj_*` ids are stable for the
/// lifetime of that object. Core/localhost uses `default` (or the configured
/// token identity).
///
/// - Team (project-scoped): `{org_id}_{project_id}_repo_0`
/// - Personal: `{org_id}_{user_id}_repo_0` (org is included so the same person in
///   two orgs keeps two personal books)
///
/// `project_id` is required for team scope and ignored for personal.
pub fn memory_repo_id(
    org_id: &str,
    scope: &str,
    user_id: &str,
    project_id: Option<&str>,
) -> Option<String> {
    let org = sanitize_id(org_id)?;
    match scope {
        "team" => {
            let project = sanitize_id(project_id?)?;
            Some(format!("{org}_{project}_repo_0"))
        }
        // `user` is the previous name of the personal book. Same repo id either way.
        "personal" | "user" => {
            let user = sanitize_id(user_id)?;
            Some(format!("{org}_{user}_repo_0"))
        }
        _ => None,
    }
}

fn sanitize_id(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.len() > 128 {
        return None;
    }
    if !value
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        return None;
    }
    Some(value.to_string())
}

/// Derived ids look like `org_01…_proj_…_repo_0` or `org_01…_user_01…_repo_0`.
pub(super) fn valid_repo_id(repo_id: &str) -> bool {
    let Some(stem) = repo_id.strip_suffix("_repo_0") else {
        return false;
    };
    !stem.is_empty()
        && stem.len() <= 260
        && stem
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

pub(super) fn is_keep(path: &str) -> bool {
    path.rsplit_once('/')
        .is_some_and(|(_, name)| name == ".keep")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_repo_id_is_deterministic() {
        assert_eq!(
            memory_repo_id("org_01ABC", "team", "", Some("proj_01X")).as_deref(),
            Some("org_01ABC_proj_01X_repo_0")
        );
        assert_eq!(
            memory_repo_id("org_01ABC", "personal", "user_01ADA", None).as_deref(),
            Some("org_01ABC_user_01ADA_repo_0")
        );
        assert_eq!(
            memory_repo_id("org_01ABC", "user", "user_01ADA", Some("proj_ignored")),
            memory_repo_id("org_01ABC", "personal", "user_01ADA", None)
        );
        assert!(memory_repo_id("org_01ABC", "team", "", None).is_none());
        assert!(memory_repo_id("default", "team", "", None).is_none());
        assert_ne!(
            memory_repo_id("org_a", "personal", "ada", None),
            memory_repo_id("org_b", "personal", "ada", None)
        );
        assert!(memory_repo_id("org/a", "team", "", Some("proj_1")).is_none());
        assert!(memory_repo_id("org_a", "other", "ada", None).is_none());
    }
}
