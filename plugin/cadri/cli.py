"""Cadri CLI: sign-in, setup, agent hooks, session capture, and the memory books."""

from __future__ import annotations

import argparse
import json
import os
import sqlite3
import subprocess
import sys
import time
import urllib.request
import webbrowser
from pathlib import Path

from . import auth
from .discover import codex, cursor, detected_harnesses, discover_all
from .discover.opencode import export_session_json
from .discover.repos import (
    choose_repo,
    directory_for_session,
    format_repo_choice,
    git_toplevel,
    repo_payload,
    roots_for_sessions,
)
from .discover.types import SessionRef
from .hooks import adapters
from .hooks import run as hook_run
from .hooks.events import EVENTS
from .install import bundles, config
from .memory import books as bk
from .memory import context, digests, editapi, push, repair, sync
from . import mcp as mcp_server
from .state import Session
from .memory.layout import has_lessons
from . import health, sessions, telemetry, update
from . import version as plugin_version
from .upload import bounded_payload, post_session, size_reset

PLUGIN_ROOT = Path(__file__).resolve().parents[1]
BACKFILL_MAX_BYTES = 24 * 1024 * 1024
# Init and `cadri project link` upload whichever set is smaller.
UPLOAD_DAYS = 90
UPLOAD_LIMIT = 500
# Memories come from whichever set is smaller. `cadri discover --seed` uses these.
# A tighter window on that command overrides them. The upload window is wider.
SEED_DAYS = 60
SEED_LIMIT = 100
HARNESS_NAMES = {
    "claude_code": "Claude Code",
    "cursor": "Cursor",
    "codex": "Codex",
    "opencode": "OpenCode",
}


class CliError(Exception):
    pass


def join_commit_message(parts: list[str] | None) -> str | None:
    """Join repeated `-m` paragraphs. Turn escaped `\\n` into real newlines.

    Some agents put the whole commit (including `Sources:`) in one `-m` and write
    the two-character sequence backslash-n instead of repeating `-m`. The Sessions
    linker needs `Sources:` on its own line.
    """
    if not parts:
        return None
    text = "\n\n".join(parts)
    if "\\n" in text:
        text = text.replace("\\r\\n", "\n").replace("\\n", "\n")
    return text


def version() -> str:
    return plugin_version.current()


# --- sign-in --------------------------------------------------------------------


def cmd_login(args: argparse.Namespace) -> int:
    base = auth.server_url(args.url)
    if args.logout:
        auth.update_entry(base, None)
        print(f"Signed out of {base}")
        return 0
    try:
        device = auth.start_device(base)
    except OSError as exc:
        raise CliError(f"could not reach {base}: {exc}") from exc
    url = device.get("verification_uri_complete") or device.get("verification_uri")
    print(f"To sign in to {base}, open:\n\n  {url}\n\nand confirm the code: {device.get('user_code')}\n")
    if not args.no_browser and isinstance(url, str):
        try:
            webbrowser.open(url)
        except webbrowser.Error:
            pass
    print("Waiting for confirmation...", flush=True)
    tokens = auth.poll_device(base, device)
    identity = auth.fetch_identity(base, tokens)
    auth.save_login(base, tokens, identity)
    auth.save_pending(base, None)
    who = ""
    if identity and identity.get("email"):
        who = f" as {identity['email']}"
    elif identity and identity.get("user_id"):
        who = f" as {identity['user_id']}"
    print(f"Signed in{who}. Credentials saved to {auth.credentials_path()}")
    if health.queue_size():
        sent, left = health.drain(base, lambda url, queued, account: post_session(url, queued, account=account))
        if sent:
            health.record_success(base)
            print(f"Uploaded {sent} session{'s' if sent != 1 else ''} that were waiting.")
        if left:
            print(f"{left} session{'s' if left != 1 else ''} still waiting; see `cadri status`.")
    return 0


def cmd_status(args: argparse.Namespace) -> int:
    base = auth.server_url(args.url)
    print(f"Server: {base}")
    sign_in = auth.check(base, timeout=5)
    print(f"Sign-in: {SIGN_IN_TEXT.get(sign_in, sign_in)}")
    line = health.describe()
    print(line or "No session upload has run on this machine yet.")
    record = health.last_upload()
    return 1 if record.get("ok") is False or sign_in in (auth.MISSING, auth.EXPIRED) else 0


SIGN_IN_TEXT = {
    auth.OK: "signed in",
    auth.MISSING: "not signed in; run `cadri login`",
    auth.EXPIRED: "expired; run `cadri login`",
    auth.OFFLINE: "could not reach the server to check",
}


def cmd_account(args: argparse.Namespace) -> int:
    base = auth.server_url(args.url)
    if args.account_command == "list":
        rows = auth.list_accounts(base)
        if not rows:
            print(f"No saved accounts for {base}")
            return 0
        for row in rows:
            mark = "*" if row.get("active") else " "
            label = row.get("email") or row.get("user_id") or "(legacy)"
            org = f"\t{row['org_id']}" if row.get("org_id") else ""
            print(f"{mark}\t{label}\t{row.get('user_id') or ''}{org}")
        return 0
    try:
        chosen = auth.use_account(base, args.selector)
    except auth.AuthFailure as exc:
        raise CliError(str(exc)) from exc
    label = chosen.get("email") or chosen.get("user_id")
    print(f"Active account for {base}: {label}")
    return 0


def ensure_auth(base: str, skip_login: bool) -> None:
    if auth.check(base, timeout=5) not in (auth.OK, auth.OFFLINE) and not skip_login:
        print("Not signed in; starting browser sign-in…")
        try:
            cmd_login(argparse.Namespace(url=base, logout=False, no_browser=False))
        except auth.SignInUnsupported:
            print(f"{base} runs without sign-in; continuing unsigned.")
            return
    if skip_login:
        return
    try:
        auth.require_organization(base, timeout=10)
    except auth.AuthFailure as exc:
        raise CliError(str(exc)) from exc


# --- setup and capture ----------------------------------------------------------


def read_session_content(ref: SessionRef) -> str:
    if ref.harness == "opencode":
        try:
            return export_session_json(ref.path, ref.thread_id)
        except (OSError, sqlite3.Error) as exc:
            raise CliError(f"could not read {ref.path}: {exc}") from exc
    try:
        if ref.harness == "codex":
            return codex.read_rollout(ref.path)
        return ref.path.read_text(encoding="utf-8", errors="replace")
    except OSError as exc:
        raise CliError(f"could not read {ref.path}: {exc}") from exc


def upload_sessions(base: str, sessions: list[SessionRef], max_bytes: int) -> dict:
    uploaded = skipped = errors = bytes_used = 0
    by_harness: dict[str, int] = {}
    for ref in sessions:
        if bytes_used >= max_bytes:
            skipped += 1
            continue
        try:
            content = read_session_content(ref)
        except CliError as exc:
            print(f"cadri: skip {ref.harness}/{ref.thread_id}: {exc}", file=sys.stderr)
            errors += 1
            continue
        payload = {
            "thread_id": ref.thread_id,
            "content": content,
            "hook_event": "backfill",
            "harness": ref.harness,
            "timestamp": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(ref.updated_at)),
        }
        if ref.harness == "cursor":
            model = cursor.model_name(Path.home(), ref.thread_id)
            if model:
                payload["model"] = model
        from . import projects as project_mod

        hint = directory_for_session(ref)
        if hint is not None:
            payload.update(project_mod.context_for_cwd(hint))
        payload, sent = bounded_payload(payload)
        if bytes_used + sent > max_bytes and uploaded > 0:
            skipped += 1
            continue
        try:
            status, body = post_session(base, payload, size=sent)
        except (OSError, ValueError) as exc:
            health.failed(base, "upload_sessions", None, "network")
            # One oversized transcript closes the socket. The rest of the install
            # still has sessions worth sending. A server that is actually down
            # raises here instead.
            if size_reset(exc):
                health.enqueue(base, payload, None)
                print(
                    f"cadri: upload {ref.harness}/{ref.thread_id} failed ({exc}); continuing",
                    file=sys.stderr,
                )
                errors += 1
                continue
            raise CliError(f"could not reach {base}: {exc}") from exc
        if status in (200, 201):
            uploaded += 1
            bytes_used += sent
            by_harness[ref.harness] = by_harness.get(ref.harness, 0) + 1
            health.record_success(base)
            continue
        error = health.classify(status, body)
        health.failed(base, "upload_sessions", status, error)
        if error == "no_organization":
            raise CliError("create your team in the Cadri browser app, then re-run cadri init")
        if error in ("unauthorized", "payment_required", "forbidden"):
            raise CliError(f"upload refused ({status}); {health.hint(error)}")
        else:
            print(f"cadri: upload {ref.harness}/{ref.thread_id} failed ({status})", file=sys.stderr)
            errors += 1
    return {
        "uploaded": uploaded,
        "skipped": skipped,
        "errors": errors,
        "bytes": bytes_used,
        "by_harness": by_harness,
        "detected": detected_harnesses(),
    }


def backfill(base: str, since: float, max_sessions: int, max_bytes: int) -> dict:
    sessions = [ref for ref in discover_all() if ref.updated_at >= since][:max_sessions]
    return upload_sessions(base, sessions, max_bytes)


def local_engine_db(repo: Path) -> Path:
    """Same file `./scripts/run` and the local installer use."""
    return repo / "engine" / "data" / "transcripts.db"


def _curl_status(url: str) -> int:
    proc = subprocess.run(
        ["curl", "-s", "-o", "/dev/null", "--max-time", "2", url],
        capture_output=True,
        check=False,
    )
    return proc.returncode


def start_local_engine() -> None:
    repo = PLUGIN_ROOT.parent
    engine_dir = repo / "engine"
    if not engine_dir.is_dir():
        raise CliError(
            f"missing {engine_dir}; run ./plugin/bin/cadri init --local --start-engine from a cadri checkout"
        )
    if _curl_status("http://127.0.0.1:8080/healthz") == 0:
        print("Engine already running at http://127.0.0.1:8080")
        return
    # curl exits 7 when nothing is listening. Anything else means another process owns the port.
    if _curl_status("http://127.0.0.1:8080/") != 7:
        raise CliError(
            "Port 8080 is in use, and http://127.0.0.1:8080/healthz is not responding. "
            "Stop that process, then run this again."
        )
    db = local_engine_db(repo)
    db.parent.mkdir(parents=True, exist_ok=True)
    log = Path.home() / ".cadri" / "engine.log"
    log.parent.mkdir(parents=True, exist_ok=True)
    cmd = [
        "bash",
        "-lc",
        f'cd "{engine_dir}" && CADRI_BIND=127.0.0.1:8080 CADRI_DB="{db}" '
        f'nohup cargo run --bin cadri-engine > "{log}" 2>&1 & echo $!',
    ]
    proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        raise CliError(f"could not start the engine. Log: {log}")
    print(f"Started local engine (log {log}). pid={proc.stdout.strip() or 'unknown'}")
    print("Waiting for the engine. The first Rust build can take a few minutes.")
    deadline = time.monotonic() + 600
    while time.monotonic() < deadline:
        if _curl_status("http://127.0.0.1:8080/healthz") == 0:
            return
        time.sleep(1)
    raise CliError(f"the engine did not become ready. Log: {log}")


TEAM_NEEDS_PROJECT = (
    "The team book belongs to a project, and this repo is not linked to one yet. "
    "Sessions from it still upload, visible only to you."
)
LINK_NEXT = (
    "Next: link this repo to a Cadri project before seeding or joining memory. Follow the "
    "cadri-project-link skill: ask the user for a display name and whether the project is `team` "
    "or `private`, then run `cadri project link --create --name \"…\" --visibility team|private` "
    "from the repo. That clones the team book and prints which memory skill to follow."
)


def clone_books(url: str | None, project_id: str | None = None) -> tuple[str, bool | None]:
    """Clone both books.

    The bool is true when the team book already has lessons. None means the books
    are not cloned, so init must not name a seed or join skill yet.
    """
    if not bk.git_ready():
        return (
            "Memory: skipped, git is not installed. Run `xcode-select --install`, "
            "then `cadri memory clone` and `cadri memory clone --scope personal`.",
            None,
        )
    started = time.monotonic()
    paths: list[str] = []
    team_path: Path | None = None
    user_path: Path | None = None
    error: bk.MemoryFailure | None = None
    # The personal book never depends on a project; a missing team book must not stop it.
    for scope in ("team", "personal") if project_id else ("personal",):
        try:
            book = bk.open_book(scope, url, project_id=project_id)
            bk.ensure_clone(book)
        except bk.MemoryFailure as exc:
            error = error or exc
            continue
        paths.append(str(book.path))
        if scope == "team":
            team_path = book.path
        else:
            user_path = book.path
    if not project_id:
        if paths:
            return (f"Memory: cloned your personal book to {paths[0]}. {TEAM_NEEDS_PROJECT}", None)
        return (f"Memory: not cloned ({error}). {TEAM_NEEDS_PROJECT}", None)
    if not paths:
        return (f"Memory: not cloned ({error}); run `cadri memory clone` later", None)
    joining = team_path is not None and has_lessons(team_path)
    personal_has_lessons = user_path is not None and has_lessons(user_path)
    if error:
        message = f"Memory: cloned {', '.join(paths)}, then failed ({error})."
    else:
        message = f"Memory: cloned in {time.monotonic() - started:.1f}s to {', '.join(paths)}."
    if joining:
        message += " The team book already has memories and is shared with your team."
        if personal_has_lessons:
            message += " The personal book already has memories; revise them."
        elif user_path is not None:
            message += " Your personal book starts empty."
    elif not error:
        if personal_has_lessons:
            message += " The team book has no lessons yet. The personal book already has memories; revise them."
        else:
            message += " Books stay empty until seeding writes the first memories."
    return message, joining


def memory_time_warning(joining: bool | None) -> str:
    if joining is None:
        return "Memory is not cloned yet. Clone both books, then seed or join in this same task, before you stop."
    if joining:
        return (
            "Joining usually takes several minutes, and longer when the team book and the session window are both large. "
            "Do it in this same task, before you stop."
        )
    return "Seeding usually takes several minutes. Do it in this same task, before you stop."


def next_memory_step(joining: bool | None) -> str:
    if joining is None:
        return (
            "Next: clone both books (`cadri memory clone` and `cadri memory clone --scope personal`). "
            "Then look at the team book. A markdown file other than MEMORY.md or README.md means "
            "follow the cadri-memory-join skill. Otherwise follow the cadri-memory-seed skill."
        )
    window = "If the user asked for a smaller window, pass it to `cadri discover --seed`."
    if joining:
        return (
            "Next: follow the cadri-memory-join skill. "
            "The team book already has memories and is shared with your teammates. "
            "Read it and revise it from your sessions. Read the personal book too, and revise it when it already has memories. "
            + window
        )
    return "Next: follow the cadri-memory-seed skill. " + window


def cmd_init(args: argparse.Namespace) -> int:
    if args.local:
        os.environ.setdefault("CADRI_URL", "http://127.0.0.1:8080")
        if args.start_engine:
            start_local_engine()
    # init picks the server afresh; the saved URL is what it leaves behind for hooks.
    base = auth.normalize_url(args.url or os.environ.get("CADRI_URL") or auth.DEFAULT_URL)
    os.environ["CADRI_URL"] = base
    ensure_auth(base, skip_login=args.local and not args.login)
    auth.save_url(base)
    harnesses = sorted(
        set(config.installed_harnesses()) | set(detected_harnesses()),
        key=list(HARNESS_NAMES).index,
    )
    found = ", ".join(HARNESS_NAMES[name] for name in harnesses)
    print(f"Agents on this machine: {found or 'none found'}")
    print("Installing Cadri into each agent…")
    for line in bundles.install(harnesses):
        print(f"  {line}")
    if harnesses:
        update.record_bundle_version()
    print(f"  CLI: {bundles.shim_path()}")
    from . import projects as project_mod

    chosen, in_window, newest = select_seed_sessions(discover_all(), time.time(), UPLOAD_DAYS, UPLOAD_LIMIT)
    cwd_root = git_toplevel(Path.cwd())
    project_id = None
    if cwd_root is not None:
        binding = project_mod.resolve_from_cwd(cwd_root, url=base)
        if binding and isinstance(binding.get("project_id"), str):
            project_id = binding["project_id"]
        elif args.local:
            # Localhost has no multi-user visibility choice yet; bind this tree so
            # team memory can clone in the same init (hosted init still asks).
            try:
                project_id, created_name = project_mod.create_and_bind(
                    base, cwd_root, visibility="team"
                )
            except Exception as exc:
                raise CliError(f"could not create a local project for {cwd_root}: {exc}") from exc
            print(
                f"Local init: created project {project_id} ({created_name}, visibility=team) "
                f"and linked {cwd_root}"
            )
        matching = project_mod.sessions_matching_root(chosen, cwd_root)
        if matching:
            print(
                f"Limiting upload to {len(matching)} of {len(chosen)} sessions "
                f"for this project ({cwd_root})."
            )
            chosen = matching
    print(
        f"Uploading {len(chosen)} sessions "
        f"({in_window} in the last {UPLOAD_DAYS} days, {newest} most recent) to {base}…"
    )
    summary = upload_sessions(base, chosen, BACKFILL_MAX_BYTES)
    print(
        f"  uploaded {summary['uploaded']} sessions ({summary['bytes'] // 1024} KiB); "
        f"skipped {summary['skipped']}; errors {summary['errors']}"
    )
    if summary["by_harness"]:
        print("  " + ", ".join(f"{HARNESS_NAMES[k]} {v}" for k, v in summary["by_harness"].items()))
    cloned, joining = clone_books(args.url, project_id=project_id)
    print(cloned)
    print(format_repo_choice(choose_repo(roots_for_sessions(chosen), Path.cwd())))
    if "codex" in harnesses:
        print(
            "Codex will not run the new Cadri hooks until you trust them, so those sessions stay uncaptured. "
            "In the ChatGPT desktop app, choose Review hooks in the composer, or open Settings → Hooks, "
            "and trust the Cadri hooks. /hooks is only a command inside a terminal Codex session, not in the desktop app."
        )
    if project_id is None:
        print(LINK_NEXT)
        return 0
    print(memory_time_warning(joining))
    print(next_memory_step(joining))
    return 0


def cmd_update(args: argparse.Namespace) -> int:
    try:
        if args.apply:
            for line in update.apply():
                print(line)
            return 0
        print(update.manual())
        return 0
    except update.UpdateError as exc:
        raise CliError(str(exc)) from exc


def cmd_uninstall(_: argparse.Namespace) -> int:
    try:
        removed = bundles.uninstall()
    except config.InstallError as exc:
        raise CliError(str(exc)) from exc
    print(f"Removed: {', '.join(removed) if removed else 'Cadri was not installed in any agent'}")
    print("Memory books stay in ~/.cadri/memory. Credentials stay in ~/.config/cadri; run `cadri login --logout` to remove them.")
    return 0


def cmd_hook(args: argparse.Namespace) -> int:
    if args.target in EVENTS:
        if not args.harness:
            raise CliError("cadri hook <event> needs --harness")
        return hook_run.run(args.target, args.harness, sys.stdin.read())
    # `cadri hook <harness>`, written by releases before hooks named their event.
    return hook_run.run(None, args.target, sys.stdin.read())


def resolve_discover_bounds(days: float | None, limit: int | None, seed: bool) -> tuple[float, int]:
    if seed:
        return (SEED_DAYS if days is None else days, SEED_LIMIT if limit is None else limit)
    return (30.0 if days is None else days, 50 if limit is None else limit)


def select_seed_sessions(refs: list[SessionRef], now: float, days: float, limit: int) -> tuple[list[SessionRef], int, int]:
    """The smaller of sessions in the last `days` and the `limit` most recent.

    Both sets are prefixes of a newest-first list, so the smaller one is that prefix.
    Returns (chosen, how many fall in the day window, how many the recency cap kept).
    """
    ordered = sorted(refs, key=lambda item: item.updated_at, reverse=True)
    since = now - days * 24 * 60 * 60
    in_window = [ref for ref in ordered if ref.updated_at >= since]
    newest = ordered[: max(limit, 0)]
    chosen = in_window if len(in_window) <= len(newest) else newest
    return chosen, len(in_window), len(newest)


def exclude_running_session(refs: list[SessionRef]) -> list[SessionRef]:
    """Drop the session that is seeding. Its transcript is the install, not a source."""
    current = os.environ.get("CADRI_SESSION_ID", "").strip()
    if not current:
        return refs
    return [ref for ref in refs if ref.thread_id != current]


def cmd_discover(args: argparse.Namespace) -> int:
    days, limit = resolve_discover_bounds(args.days, args.limit, args.seed)
    pool = discover_all()
    if args.seed:
        pool = exclude_running_session(pool)
    chosen, in_window, newest = select_seed_sessions(pool, time.time(), days, limit)
    refs = chosen
    choice = None
    if args.seed:
        choice = choose_repo(roots_for_sessions(refs), Path.cwd())
        summary = (
            f"seed window: {len(chosen)} sessions "
            f"({in_window} in the last {days:g} days, {newest} most recent)"
        )
        print(summary, file=sys.stderr)
        print(format_repo_choice(choice), file=sys.stderr)
    if args.json:
        rows = [
            {
                "harness": ref.harness,
                "thread_id": ref.thread_id,
                "updated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(ref.updated_at)),
            }
            for ref in refs
        ]
        if choice is None:
            payload: object = rows
        else:
            from . import projects as project_mod

            candidates = []
            for item in choice.seen:
                remote = project_mod.git_remote(Path(item.path))
                candidates.append(
                    {
                        "path": item.path,
                        "git_remote": remote,
                        "session_count": item.sessions,
                        "suggested_name": project_mod.suggested_name(item.path),
                    }
                )
            payload = {
                "sessions": rows,
                "repos": repo_payload(choice),
                "projects": {
                    "candidates": candidates,
                    "modes": ["this", "pick", "all"],
                    "note": (
                        "For each project: confirm or edit the name (default suggested_name), then choose "
                        "visibility team (everyone on this Cadri team) or private (just this account until "
                        "members are added). Visibility can change later."
                    ),
                },
            }
        print(json.dumps(payload, indent=2))
        return 0
    for ref in refs:
        print(f"{ref.harness}\t{ref.thread_id}\t{ref.path}")
    return 0


def print_session(thread_id: str, url: str | None) -> int:
    """A session from this machine, else from the server, which includes shared teammates' sessions."""
    for ref in discover_all():
        if ref.thread_id == thread_id:
            sys.stdout.write(read_session_content(ref))
            return 0
    try:
        detail = sessions.fetch(auth.server_url(url), thread_id)
    except sessions.Unavailable as exc:
        raise CliError(f"no local session {thread_id}, and the server could not be asked: {exc}") from exc
    if detail is None:
        raise CliError(f"no session {thread_id} on this machine or on the server for this account")
    sys.stdout.write(sessions.render_session(detail))
    return 0


def cmd_show(args: argparse.Namespace) -> int:
    return print_session(args.thread_id, getattr(args, "url", None))


def team_projects(base: str) -> list[dict]:
    """The projects this account can see on its team. Raises OSError or ValueError."""
    request = urllib.request.Request(
        f"{base}/api/projects",
        headers={"Accept": "application/json", **auth.auth_headers(base)},
        method="GET",
    )
    with urllib.request.urlopen(request, timeout=15) as response:
        rows = json.loads(response.read() or b"[]")
    return [row for row in rows if isinstance(row, dict)] if isinstance(rows, list) else []


def cmd_project(args: argparse.Namespace) -> int:
    from . import projects as project_mod

    base = auth.server_url(args.url)
    if args.project_command == "list":
        for row in project_mod.load_bindings():
            print(
                f"{row.get('project_id')}\t{row.get('name') or ''}\t"
                f"{row.get('git_remote') or row.get('git_root') or ''}"
            )
        try:
            rows = team_projects(base)
        except (OSError, ValueError) as exc:
            print(f"cadri: could not list remote projects: {exc}", file=sys.stderr)
            return 0
        print("--- remote ---")
        for row in rows:
            print(
                f"{row.get('project_id')}\t{row.get('name')}\t"
                f"{row.get('visibility')}\t{row.get('git_remote') or ''}"
            )
        return 0

    if args.project_command == "skip":
        root = git_toplevel(Path.cwd()) or Path.cwd()
        project_mod.mark_unbound_skip(root)
        print(f"Won't remind about linking {root} for a while. Run `cadri project link` when ready.")
        return 0

    # link
    root = Path.cwd()
    toplevel = git_toplevel(root) or root
    remote = project_mod.git_remote(toplevel)
    name = args.name or project_mod.suggested_name(toplevel)
    project_id = args.project_id
    if not project_id and remote:
        # The engine allows one project per remote, so a teammate's project is the one to join.
        try:
            existing = next(
                (
                    row
                    for row in team_projects(base)
                    if project_mod.normalize_git_remote(row.get("git_remote")) == remote
                ),
                None,
            )
        except (OSError, ValueError) as exc:
            raise CliError(f"could not list this team's projects: {exc}") from exc
        if existing:
            project_id = str(existing["project_id"])
            name = str(existing.get("name") or name)
            print(f"found project {project_id} ({name}) for {remote}")
    if args.create and not project_id:
        try:
            project_id, name = project_mod.create_and_bind(
                base, toplevel, name=name, visibility=args.visibility
            )
        except Exception as exc:
            raise CliError(f"could not create project: {exc}") from exc
        print(f"created {project_id} ({name}, visibility={args.visibility})")
        print(f"linked {toplevel} -> {project_id}")
    else:
        if not project_id:
            raise CliError(
                "no project on this team uses this repo yet; create one with "
                '`cadri project link --create --name "…" --visibility team|private`'
            )
        me = {}
        try:
            import urllib.request

            request = urllib.request.Request(
                f"{base}/api/me",
                headers={"Accept": "application/json", **auth.auth_headers(base)},
                method="GET",
            )
            with urllib.request.urlopen(request, timeout=15) as response:
                me = json.loads(response.read() or b"{}")
        except Exception:
            me = {}
        project_mod.upsert_binding(
            {
                "project_id": project_id,
                "name": name,
                "git_remote": remote,
                "git_root": str(toplevel.resolve()),
                "url": base,
                "org_id": me.get("org_id"),
                "user_id": me.get("user_id") or auth.resolve_account_id(base),
            }
        )
        project_mod.clear_unbound_skip(toplevel, remote)
        print(f"linked {toplevel} -> {project_id}")
    matching = project_mod.sessions_matching_root(
        select_seed_sessions(discover_all(), time.time(), UPLOAD_DAYS, UPLOAD_LIMIT)[0],
        toplevel,
        remote=remote,
    )
    if matching:
        print(f"Uploading {len(matching)} sessions for this project…")
        summary = upload_sessions(base, matching, BACKFILL_MAX_BYTES)
        print(
            f"  uploaded {summary['uploaded']} sessions ({summary['bytes'] // 1024} KiB); "
            f"skipped {summary['skipped']}; errors {summary['errors']}"
        )
    cloned, joining = clone_books(args.url, project_id=project_id)
    print(cloned)
    print(memory_time_warning(joining))
    print(next_memory_step(joining))
    return 0


# --- memory -------------------------------------------------------------------------


def err(message: str) -> None:
    print(message, file=sys.stderr)


def selected_books(scope: str, url: str | None, project_id: str | None = None) -> list[bk.Book]:
    scope = bk.canonical_scope(scope)
    scopes = ("team", "personal") if scope == "all" else (scope,)
    found = {book.scope: book for book in bk.local_books(url, project_id=project_id)}
    if all(name in found for name in scopes):
        return [found[name] for name in scopes]
    return [bk.open_book(name, url, project_id=project_id) for name in scopes]


def memory_project_id(args: argparse.Namespace) -> str | None:
    return getattr(args, "project", None)


def human_author(base: str) -> push.Author:
    ident = bk.cached_identity(base)
    if not ident.get("user_id"):
        ident = bk.identity(base)
    return push.Author("human", ident["user_id"], ident.get("email") or "Cadri user")


def claim_started(digest: str | None) -> float | None:
    """When the keeper's claim was made, from its `<time_ns>-<session>` directory name."""
    if not digest:
        return None
    directory = Path(digest).expanduser()
    if directory.name == "reflect.md":
        directory = directory.parent
    try:
        return int(directory.name.split("-", 1)[0]) / 1e9
    except ValueError:
        return None


def memory_push(args: argparse.Namespace) -> int:
    books = selected_books(args.book, args.url, project_id=memory_project_id(args))
    if args.abort or args.resume:
        status = 0
        for book in books:
            result = (push.abort if args.abort else push.resume)(book, log=err)
            if result == push.EXIT_CONFLICT:
                push.report_failure("conflict", 409, "client_error", "repair")
                status = push.EXIT_CONFLICT
            elif result and status != push.EXIT_CONFLICT:
                reason = "repair_failed" if args.resume else "busy"
                telemetry.report_failure(
                    "memory_push", 500 if args.resume else 423,
                    "server_error" if args.resume else "other", reason, "retry",
                )
                status = result
        return status
    base = auth.server_url(args.url)
    human = human_author(base) if args.human else None
    caller = push.caller_from(args.session, args.harness, args.agent, human, since=claim_started(args.digest))
    message = join_commit_message(args.message)
    status = 0
    for book in books:
        result = push.push_book(book, caller, message, log=err)
        if result == push.EXIT_CONFLICT:
            status = push.EXIT_CONFLICT
        elif status != push.EXIT_CONFLICT and result not in (0, push.EXIT_DEFERRED):
            status = result
        elif status == 0 and result == push.EXIT_DEFERRED:
            status = push.EXIT_DEFERRED
    if args.digest and status == 0:
        digests.finish(args.digest)
    # Recent edits still owned by another live session are left for the Stop sweep.
    # Keep any digest pending, but don't turn this automatic wait into a user-visible error.
    return 0 if status == push.EXIT_DEFERRED else status


def memory_context(args: argparse.Namespace) -> int:
    adapter = adapters.get(args.harness) if args.harness else None
    names = adapter.names if adapter else context.Names()
    books = [
        book
        for book in bk.local_books(args.url, project_id=memory_project_id(args))
        if book.path.is_dir()
    ]
    if not books:
        err("cadri: no memory books on this machine; run cadri memory clone")
        return 1
    print(context.render(context.Inputs(books, {}, bk.session_id_from_env(), [], names), budget=args.budget), end="")
    return 0


def memory_status(args: argparse.Namespace) -> int:
    books = bk.local_books(args.url, project_id=memory_project_id(args))
    if not books:
        print("No memory books yet; run cadri memory clone")
        return 1
    for book in books:
        project = f" ({book.project_id})" if book.project_id else ""
        print(f"{book.label} book{project}: {book.path}")
        if not book.cloned():
            print("  not cloned")
            continue
        synced = bk.last_synced(book)
        print(f"  last synced: {time.strftime('%Y-%m-%d %H:%M', time.localtime(synced)) if synced else 'never'}")
        ahead = push.ahead_count(book)
        if ahead:
            print(f"  unpushed commits: {ahead}")
        changed = push.changed_paths(book)
        if changed:
            print(f"  uncommitted files: {', '.join(changed)}")
        if repair.active(book):
            print(f"  repair in progress at {repair.worktree(book)}: {', '.join(repair.marker(book).get('conflicts', []))}")
    waiting = digests.pending()
    if waiting:
        print(f"Turns waiting for reflection: {len(waiting)}")
    return 0


def memory_search(args: argparse.Namespace) -> int:
    if args.query:
        base = auth.server_url(args.url)
        sys.stdout.write(sessions.render_search(base, args.query, cwd=Path.cwd(), all_projects=args.all_projects))
        return 0
    harness = args.harness or os.environ.get("CADRI_HARNESS") or "cursor"
    session_id = args.session or os.environ.get("CADRI_SESSION_ID")
    prompt = args.prompt
    if not prompt and session_id:
        prompt = str(Session(harness, session_id).load().get("last_prompt") or "")
    text = mcp_server.search_text(session_id, harness, prompt, args.url) if prompt else ""
    if text:
        print(text)
    return 0


def cmd_mcp(_: argparse.Namespace) -> int:
    mcp_server.serve()
    return 0


def memory_sync(args: argparse.Namespace) -> int:
    status = 0
    for book in selected_books(args.scope, args.url, project_id=memory_project_id(args)):
        result = sync.pull(book, quiet=args.quiet)
        if result:
            telemetry.report_failure("memory_sync", 503, "server_error", "sync_failed", "retry")
            status = max(status, result)
    return status


def cmd_memory(args: argparse.Namespace) -> int:
    action = args.memory_command
    project_id = memory_project_id(args)
    try:
        if action == "push":
            return memory_push(args)
        if action == "context":
            return memory_context(args)
        if action == "status":
            return memory_status(args)
        if action == "sync":
            return memory_sync(args)
        if action == "search":
            return memory_search(args)
        if action == "session":
            return print_session(args.thread_id, args.url)
        book = bk.open_book(args.scope, args.url, project_id=project_id)
        if action == "clone":
            bk.ensure_clone(book)
            if sync.pull(book, quiet=True):
                telemetry.report_failure("memory_clone", 503, "server_error", "clone_failed", "retry")
                return 1
            print(book.path)
            return 0
        if action == "path":
            bk.ensure_clone(book)
            print(book.path)
            return 0
        if action == "write":
            if args.file:
                try:
                    content = Path(args.file).read_text(encoding="utf-8")
                except OSError as exc:
                    raise CliError(f"could not read {args.file}: {exc}") from exc
            else:
                content = sys.stdin.read()
            return editapi.write(
                book, args.path, content, join_commit_message(args.message) or "", args.agent, args.session
            )
    except bk.MemoryFailure as exc:
        if action == "push":
            message = str(exc).lower()
            if "requires a project" in message:
                telemetry.report_failure("memory_push", 400, "client_error", "no_project", "user_action")
            elif getattr(args, "resume", False):
                telemetry.report_failure("memory_push", 500, "server_error", "repair_failed", "retry")
            else:
                reason = "rollback_failed" if "rollback" in message else "publish_failed"
                recovery = "user_action" if reason == "rollback_failed" else "retry"
                telemetry.report_failure("memory_push", 500, "server_error", reason, recovery)
        elif action == "sync":
            telemetry.report_failure("memory_sync", 503, "server_error", "sync_failed", "retry")
        elif action in ("clone", "path"):
            telemetry.report_failure("memory_clone", 503, "server_error", "clone_failed", "retry")
        err(f"cadri: {exc}")
        return exc.code
    raise CliError(f"unknown memory command {action}")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="cadri", description="Cadri: shared memory for coding agents")
    parser.add_argument("--version", action="version", version=f"cadri {version()}")
    sub = parser.add_subparsers(dest="command", required=True)

    login = sub.add_parser("login", help="Sign in via browser device flow")
    login.add_argument("--url", default=None)
    login.add_argument("--logout", action="store_true")
    login.add_argument("--no-browser", action="store_true")
    login.set_defaults(func=cmd_login)

    status = sub.add_parser("status", help="Show sign-in and whether session uploads are working")
    status.add_argument("--url", default=None)
    status.set_defaults(func=cmd_status)

    account = sub.add_parser("account", help="List or switch Cadri accounts on this machine")
    account_sub = account.add_subparsers(dest="account_command", required=True)
    account_list = account_sub.add_parser("list", help="Show saved accounts for a server URL")
    account_list.add_argument("--url", default=None)
    account_list.set_defaults(func=cmd_account)
    account_use = account_sub.add_parser("use", help="Activate a saved account (user id or email)")
    account_use.add_argument("selector")
    account_use.add_argument("--url", default=None)
    account_use.set_defaults(func=cmd_account)

    init = sub.add_parser("init", help="Sign in, install Cadri into each agent, upload recent sessions, clone memory")
    init.add_argument("--url", default=None)
    init.add_argument("--local", action="store_true", help="Target localhost Cadri (no WorkOS by default)")
    init.add_argument("--login", action="store_true", help="Force device login even with --local")
    init.add_argument(
        "--start-engine",
        action="store_true",
        help="With --local, start cadri-engine in the background when it is not already running. Uses engine/data/transcripts.db. Does not start the web UI.",
    )
    init.set_defaults(func=cmd_init)

    update_cmd = sub.add_parser("update", help="Update the Cadri CLI and refresh each agent's copy")
    update_cmd.add_argument("--apply", action="store_true", help="Refresh harness copies from this CLI, without downloading")
    update_cmd.set_defaults(func=cmd_update)

    uninstall = sub.add_parser("uninstall", help="Remove Cadri's hooks, plugins, and skills")
    uninstall.set_defaults(func=cmd_uninstall)

    hook = sub.add_parser("hook", help="Run by agent hooks with the hook JSON on stdin")
    hook.add_argument("target", help=f"the event ({', '.join(EVENTS)}), or a harness name for older configs")
    hook.add_argument("--harness", default=None, choices=sorted(adapters.ADAPTERS) + sorted(adapters.ALIASES))
    hook.set_defaults(func=cmd_hook)

    discover = sub.add_parser("discover", help="List local agent sessions, newest first")
    discover.add_argument("--json", action="store_true")
    discover.add_argument("--seed", action="store_true", help="Sessions to seed: the smaller of the day window and the recency cap")
    discover.add_argument("--limit", type=int, default=None, help="Recency cap (default 50, or 100 with --seed)")
    discover.add_argument("--days", type=float, default=None, help="Day window (default 30, or 60 with --seed)")
    discover.set_defaults(func=cmd_discover)

    show = sub.add_parser("show", help="Print one session, from this machine or the server")
    show.add_argument("thread_id")
    show.add_argument("--url", default=None)
    show.set_defaults(func=cmd_show)

    project_cmd = sub.add_parser("project", help="List or link Cadri projects for this machine")
    project_sub = project_cmd.add_subparsers(dest="project_command", required=True)
    project_list = project_sub.add_parser("list", help="Show local bindings (and remote projects when signed in)")
    project_list.add_argument("--url", default=None)
    project_list.set_defaults(func=cmd_project)
    project_link = project_sub.add_parser("link", help="Bind this git repo to a Cadri project")
    project_link.add_argument("--url", default=None)
    project_link.add_argument("--create", action="store_true", help="POST /api/projects then bind")
    project_link.add_argument("--name", default=None, help="Project display name (default: directory name)")
    project_link.add_argument(
        "--visibility",
        choices=["team", "private"],
        default="team",
        help="team = whole Cadri team; private = this account (+ members you add later)",
    )
    project_link.add_argument("--project-id", default=None, help="Bind to an existing project id")
    project_link.set_defaults(func=cmd_project)
    project_skip = project_sub.add_parser("skip", help="Stop unbound-project reminders for this repo for a while")
    project_skip.add_argument("--url", default=None)
    project_skip.set_defaults(func=cmd_project)

    mcp_cmd = sub.add_parser("mcp", help="Serve the Cadri search tool over MCP on stdio")
    mcp_cmd.set_defaults(func=cmd_mcp)

    mem = sub.add_parser("memory", help="The team and personal memory books")
    mem_sub = mem.add_subparsers(dest="memory_command", required=True)

    def child(name: str, help_text: str) -> argparse.ArgumentParser:
        parser = mem_sub.add_parser(name, help=help_text)
        parser.add_argument("--url", default=None)
        parser.add_argument(
            "--project",
            default=None,
            help="project id for the team book (default: binding for the current directory)",
        )
        parser.set_defaults(func=cmd_memory)
        return parser

    def scoped(name: str, help_text: str, choices=("team", "personal"), default="team") -> argparse.ArgumentParser:
        parser = child(name, help_text)
        # `user` is accepted and mapped to personal so older commands still run.
        parser.add_argument("--scope", choices=list(choices), default=default, type=bk.canonical_scope)
        return parser

    scoped("clone", "Clone the book if missing, otherwise sync; print the path")
    scoped("path", "Print the clone path (cloning first if missing)")
    scoped("sync", "Bring the clone up to date and publish unpushed commits", ("team", "personal", "all"), "all").add_argument(
        "--quiet", action="store_true"
    )

    push_cmd = child("push", "Commit your memory edits and push them")
    push_cmd.add_argument("--book", choices=["team", "personal", "all"], default="all", type=bk.canonical_scope)
    push_cmd.add_argument("-m", "--message", action="append", help="commit message; repeat for more paragraphs")
    push_cmd.add_argument("--human", action="store_true", help="the user asked for this change; commit as them")
    push_cmd.add_argument("--agent", default=None, help="who is pushing (default: main agent)")
    push_cmd.add_argument("--session", default=None, help="the agent session (default: $CADRI_SESSION_ID)")
    push_cmd.add_argument("--harness", default=None, help="the agent harness (default: $CADRI_HARNESS)")
    push_cmd.add_argument("--digest", default=None, help="the digest file a memory keeper reflected on")
    push_cmd.add_argument("--continue", dest="resume", action="store_true", help="finish a push after resolving a conflict")
    push_cmd.add_argument("--abort", action="store_true", help="give up on a conflicted push; commits stay local")

    ctx = child("context", "Print the memory context agents get at session start")
    ctx.add_argument("--harness", default=None)
    ctx.add_argument("--budget", type=int, default=context.BUDGET)

    child("status", "Show sync state, unpushed work, repairs, and waiting reflections")

    search = child("search", "Print memories that match a prompt; print nothing when none match")
    search.add_argument("--session", default=None, help="read that session's latest prompt (default: $CADRI_SESSION_ID)")
    search.add_argument("--harness", default=None, help="the session's harness (default: $CADRI_HARNESS or cursor)")
    search.add_argument("--prompt", default=None, help="search this text instead of the session's latest prompt")
    search.add_argument(
        "--query",
        default=None,
        help="words to look up in memory and in past sessions; prints a few of each",
    )
    search.add_argument(
        "--all-projects",
        action="store_true",
        help="with --query, search every session this account can see, not only this project's",
    )

    session_cmd = child("session", "Print one past session, from this machine or the server")
    session_cmd.add_argument("thread_id")

    write = scoped("write", "Write one file through the edit API")
    write.add_argument("path")
    write.add_argument("--file", default=None, help="read content from this file instead of stdin")
    write.add_argument("-m", "--message", required=True, action="append", help="repeat for more paragraphs, like git")
    write.add_argument("--agent", default=None)
    write.add_argument("--session", default=None, help="id of the agent session writing this memory (default: $CADRI_SESSION_ID)")

    return parser


def command_label(args: argparse.Namespace) -> str | None:
    command = args.command
    if command == "mcp":
        return None
    if command == "memory":
        return f"memory_{args.memory_command}"
    if command == "project":
        return f"project_{args.project_command}"
    if command == "account":
        return f"account_{args.account_command}"
    if command == "hook":
        target = args.target if args.target in EVENTS else "other"
        return f"hook_{target}"
    return str(command)


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    argv = list(sys.argv[1:] if argv is None else argv)
    args = parser.parse_args(argv)
    started = time.perf_counter()
    try:
        return int(args.func(args))
    except (CliError, auth.AuthFailure) as exc:
        err(f"cadri: {exc}")
        return 1
    finally:
        label = command_label(args)
        if label:
            telemetry.report(label, time.perf_counter() - started)


if __name__ == "__main__":
    raise SystemExit(main())
