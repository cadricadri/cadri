"""Local project bindings and git remote normalization.

Bindings live in ~/.cadri/project-bindings.json (or $CADRI_HOME):
  {
    "bindings": [
      {
        "git_remote": "https://github.com/org/repo",
        "git_root": "/Users/me/repo",
        "url": "https://app.cadri.io",
        "org_id": "org_…",
        "user_id": "user_…",
        "project_id": "proj_…",
        "name": "repo"
      }
    ]
  }

Unbound-repo skip decisions live in ~/.cadri/state/unbound-projects.json so hooks
do not nag every turn after the user skips.
"""

from __future__ import annotations

import json
import subprocess
import time
from pathlib import Path

from . import auth
from .discover import repos as repo_discover
from .discover.types import SessionRef
from .state import cadri_home, read_json, state_dir, write_json

BINDINGS_NAME = "project-bindings.json"
UNBOUND_NAME = "unbound-projects.json"
UNBOUND_NAG_SECONDS = 6 * 60 * 60


def bindings_path() -> Path:
    return cadri_home() / BINDINGS_NAME


def normalize_git_remote(raw: str | None) -> str | None:
    if not isinstance(raw, str):
        return None
    value = raw.strip()
    if not value:
        return None
    value = value.removesuffix(".git").rstrip("/")
    if "://" not in value and ":" in value and "@" in value.split(":", 1)[0]:
        user_host, path = value.split(":", 1)
        host = user_host.rsplit("@", 1)[-1].lower()
        path = path.lstrip("/").removesuffix(".git")
        return f"ssh://{host}/{path}"
    if "://" in value:
        scheme, rest = value.split("://", 1)
        rest = rest.split("@")[-1]
        if "/" in rest:
            host_port, path = rest.split("/", 1)
            path = "/" + path.rstrip("/").removesuffix(".git")
        else:
            host_port, path = rest, ""
        return f"{scheme.lower()}://{host_port.lower()}{path}"
    return value


def git_remote(root: Path) -> str | None:
    result = subprocess.run(
        ["git", "-C", str(root), "remote", "get-url", "origin"],
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        return None
    return normalize_git_remote(result.stdout.strip())


def load_bindings() -> list[dict]:
    data = read_json(bindings_path())
    rows = data.get("bindings") if isinstance(data, dict) else None
    if not isinstance(rows, list):
        return []
    return [row for row in rows if isinstance(row, dict)]


def save_bindings(rows: list[dict]) -> None:
    write_json(bindings_path(), {"bindings": rows})


def upsert_binding(entry: dict) -> None:
    remote = normalize_git_remote(entry.get("git_remote"))
    root = entry.get("git_root")
    rows = load_bindings()
    kept = []
    for row in rows:
        same_remote = remote and normalize_git_remote(row.get("git_remote")) == remote
        same_root = root and row.get("git_root") == root
        if same_remote or same_root:
            continue
        kept.append(row)
    next_entry = {**entry}
    if remote:
        next_entry["git_remote"] = remote
    kept.append(next_entry)
    save_bindings(kept)


def resolve_from_cwd(cwd: str | Path | None, *, url: str | None = None) -> dict | None:
    if cwd is None:
        return None
    path = Path(cwd)
    root = repo_discover.git_toplevel(path)
    if root is None:
        return None
    remote = git_remote(root)
    root_key = str(root)
    base = auth.normalize_url(url or auth.server_url())
    for row in load_bindings():
        if url and auth.normalize_url(str(row.get("url") or "")) != base:
            continue
        if remote and normalize_git_remote(row.get("git_remote")) == remote:
            return row
        if row.get("git_root") == root_key:
            return row
    return None


def context_for_cwd(cwd: str | Path | None) -> dict:
    """Signals to attach on a session upload for this working directory."""
    out: dict[str, str] = {}
    if cwd is None:
        return out
    path = Path(cwd)
    out["cwd"] = str(path)
    root = repo_discover.git_toplevel(path)
    if root is not None:
        out["git_root"] = str(root)
        remote = git_remote(root)
        if remote:
            out["git_remote"] = remote
    binding = resolve_from_cwd(path)
    if binding and isinstance(binding.get("project_id"), str):
        out["project_id"] = binding["project_id"]
    return out


def suggested_name(path: str | Path) -> str:
    return Path(path).name or "project"


def create_and_bind(
    base: str,
    toplevel: Path,
    *,
    name: str | None = None,
    visibility: str = "team",
) -> tuple[str, str]:
    """POST /api/projects and record the local binding. Returns (project_id, name)."""
    import urllib.request

    remote = git_remote(toplevel)
    display = name or suggested_name(toplevel)
    payload: dict = {"name": display, "visibility": visibility}
    if remote:
        payload["git_remote"] = remote
    request = urllib.request.Request(
        f"{base}/api/projects",
        data=json.dumps(payload).encode(),
        headers={
            "Content-Type": "application/json",
            "Accept": "application/json",
            **auth.auth_headers(base),
        },
        method="POST",
    )
    with urllib.request.urlopen(request, timeout=15) as response:
        created = json.loads(response.read() or b"{}")
    if not isinstance(created, dict) or not created.get("project_id"):
        raise RuntimeError("server did not return a project_id")
    project_id = str(created["project_id"])
    display = str(created.get("name") or display)
    me: dict = {}
    try:
        me_req = urllib.request.Request(
            f"{base}/api/me",
            headers={"Accept": "application/json", **auth.auth_headers(base)},
            method="GET",
        )
        with urllib.request.urlopen(me_req, timeout=15) as response:
            me = json.loads(response.read() or b"{}")
    except Exception:
        me = {}
    upsert_binding(
        {
            "project_id": project_id,
            "name": display,
            "git_remote": remote,
            "git_root": str(toplevel.resolve()),
            "url": base,
            "org_id": me.get("org_id"),
            "user_id": me.get("user_id") or auth.resolve_account_id(base),
        }
    )
    clear_unbound_skip(toplevel, remote)
    return project_id, display


def sessions_matching_root(
    refs: list[SessionRef],
    root: Path,
    *,
    remote: str | None = None,
    decode_root: Path | None = None,
) -> list[SessionRef]:
    """Sessions whose harness cwd sits inside `root` (or matches its git remote)."""
    target = root.resolve()
    wanted_remote = normalize_git_remote(remote) if remote else git_remote(target)
    matched: list[SessionRef] = []
    for ref in refs:
        hint = repo_discover.directory_for_session(ref, decode_root=decode_root)
        if hint is None:
            continue
        session_root = repo_discover.git_toplevel(hint)
        if session_root is None:
            continue
        if session_root.resolve() == target:
            matched.append(ref)
            continue
        if wanted_remote and normalize_git_remote(git_remote(session_root)) == wanted_remote:
            matched.append(ref)
    return matched


def unbound_path() -> Path:
    return state_dir() / UNBOUND_NAME


def unbound_key(root: Path, remote: str | None = None) -> str:
    remote = normalize_git_remote(remote) or normalize_git_remote(git_remote(root))
    if remote:
        return f"remote:{remote}"
    return f"root:{root.resolve()}"


def load_unbound() -> dict:
    return read_json(unbound_path())


def mark_unbound_skip(root: Path, remote: str | None = None) -> None:
    data = load_unbound()
    skips = data.get("skips") if isinstance(data.get("skips"), dict) else {}
    skips[unbound_key(root, remote)] = {"skipped_at": time.time(), "git_root": str(root.resolve())}
    write_json(unbound_path(), {"skips": skips})


def clear_unbound_skip(root: Path, remote: str | None = None) -> None:
    data = load_unbound()
    skips = data.get("skips") if isinstance(data.get("skips"), dict) else {}
    skips.pop(unbound_key(root, remote), None)
    write_json(unbound_path(), {"skips": skips})


def unbound_skipped_recently(root: Path, remote: str | None = None, *, now: float | None = None) -> bool:
    data = load_unbound()
    skips = data.get("skips") if isinstance(data.get("skips"), dict) else {}
    entry = skips.get(unbound_key(root, remote))
    if not isinstance(entry, dict):
        return False
    skipped_at = entry.get("skipped_at")
    if not isinstance(skipped_at, (int, float)):
        return False
    return (now if now is not None else time.time()) - skipped_at < UNBOUND_NAG_SECONDS


def unbound_guidance(cwd: str | Path | None) -> str | None:
    """Agent-visible tip when cwd is a git repo with no project binding (or None)."""
    if cwd is None:
        return None
    path = Path(cwd)
    root = repo_discover.git_toplevel(path)
    if root is None:
        return None
    if resolve_from_cwd(root) is not None:
        return None
    remote = git_remote(root)
    if unbound_skipped_recently(root, remote):
        return None
    return (
        f"This repo ({root}) is not linked to a Cadri project. Its sessions still upload, but only "
        "this user can see them and team memory is off for it. Follow the cadri-project-link skill "
        "(or run `cadri project link --create`) to create or attach a project, or `cadri project skip` "
        "to stop this reminder for a while."
    )
