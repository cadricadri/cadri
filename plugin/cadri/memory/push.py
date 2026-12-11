"""`cadri memory push`: commit memory edits in the shared clone and push them to main.

Several agents edit the same clone (the main agent, memory keepers, other sessions),
so push commits only the caller's files: those the edit record attributes to the
caller's session, files nobody recorded, and files another session left untouched
for QUIET_SECONDS. Each session's files become their own commit with the author
trailers the server requires.

Committing needs no network, so it always happens. Pushing may fail inside an agent
sandbox; then the commits wait for the Stop hook's detached push.

A credential that slipped into a file or a commit message is removed before the
commit. The memory instructions say not to write one; this is the backstop.
"""

from __future__ import annotations

import os
import sys
import time
from dataclasses import dataclass

from .. import telemetry
from ..secrets import redact
from ..state import LockTimeout, locked
from . import edits, repair
from .books import (
    Book,
    MemoryFailure,
    git,
    is_origin_agent,
    local_head,
    record_sync,
    session_for_commit,
)
from .layout import TEAM_AREAS, team_area

EXIT_CONFLICT = 3
EXIT_DEFERRED = 4
QUIET_SECONDS = 120
LOCK_SECONDS = 30
PUSH_ATTEMPTS = 3
MAX_FILE_CHARS = 65_536
MAX_ROOT_MEMORY_CHARS = 3_000
MAX_DEPTH = 4
NETWORK_ERRORS = (
    "could not resolve host",
    "failed to connect",
    "connection refused",
    "operation timed out",
    "timed out",
    "unable to access",
    "operation not permitted",
    "network is unreachable",
)

HARNESS_LABELS = {"claude": "Claude Code", "codex": "Codex", "cursor": "Cursor", "opencode": "OpenCode"}


@dataclass(frozen=True)
class Author:
    kind: str  # human | robot
    id: str
    label: str


KEEPER = "cadri-memory-keeper"


@dataclass(frozen=True)
class Caller:
    session: str | None
    harness: str | None
    agent: str
    human: Author | None = None
    # A keeper's own edits since it started count as its own, whatever session id its
    # harness put on them (a Codex subagent runs as its own thread).
    since: float | None = None


class Offline(Exception):
    pass


class Rejected(Exception):
    pass


def robot(harness: str | None, agent: str) -> Author:
    who = "memory keeper" if agent == KEEPER else "agent"
    label = f"{HARNESS_LABELS.get(harness or '', harness or 'Agent')} {who}"
    return Author("robot", f"{harness or 'agent'}-{agent}"[:64], label)


def trailers(author: Author, session: str | None) -> str:
    lines = [f"Cadri-Author-Kind: {author.kind}", f"Cadri-Author-Id: {author.id}", f"Cadri-Author-Label: {author.label}"]
    # Seed/join must not attach the install turn; Memories Generated uses Sources: only.
    if session and not is_origin_agent(author.id):
        lines.append(f"Cadri-Session-Id: {session}")
    if author.id.endswith("cadri-memory-seed"):
        lines.append("Cadri-Origin: seed")
    return "\n".join(lines)


def changed_paths(book: Book) -> list[str]:
    result = git(book, "status", "--porcelain=v1", "-z", "--untracked-files=all")
    entries = result.stdout.split("\0")
    paths: list[str] = []
    index = 0
    while index < len(entries):
        entry = entries[index]
        index += 1
        if len(entry) < 4:
            continue
        status, path = entry[:2], entry[3:]
        paths.append(path)
        if "R" in status or "C" in status:
            if index < len(entries) and entries[index]:
                paths.append(entries[index])
            index += 1
    return sorted(set(paths))


def quiet_for(book: Book, path: str, edit: edits.Edit | None, now: float) -> float:
    try:
        touched = (book.path / path).stat().st_mtime
    except OSError:
        touched = 0.0
    return now - max(touched, edit.at if edit else 0.0)


def rewritten_since(book: Book, path: str, edit: edits.Edit) -> bool:
    """True when the file was written after its last hook-recorded edit.

    Shell edits (Codex `exec`, for example) never update the edit record, so a
    fresh mtime on a file another session recorded earlier is this caller's
    write, not that session still typing.
    """
    try:
        touched = (book.path / path).stat().st_mtime
    except OSError:
        return False
    return touched > edit.at + 1


def select(book: Book, caller: Caller, paths: list[str], now: float | None = None) -> dict[str | None, list[str]]:
    """Group the paths this caller may commit by the session that owns them."""
    now = time.time() if now is None else now
    latest = edits.latest(book)
    groups: dict[str | None, list[str]] = {}
    for path in paths:
        edit = latest.get(path)
        if caller.session is None:
            owner = edit.session if edit else None
        elif edit is None or edit.session == caller.session:
            owner = caller.session
        elif caller.agent == KEEPER and edit.agent == KEEPER and caller.since and edit.at >= caller.since:
            owner = caller.session
        elif edit is not None and rewritten_since(book, path, edit) and now - edit.at >= QUIET_SECONDS:
            # The recorded session finished long ago. The bytes newer than its
            # record were written without a hook, so they belong to this caller
            # even when the write just happened. A record younger than
            # QUIET_SECONDS is a session that may still be editing.
            owner = caller.session
        elif quiet_for(book, path, edit, now) >= QUIET_SECONDS:
            owner = edit.session
        else:
            continue
        groups.setdefault(owner, []).append(path)
    return groups


def problems(book: Book, paths: list[str]) -> list[str]:
    found = []
    areas = set(TEAM_AREAS) if book.scope == "team" else None
    for path in paths:
        if path.count("/") > MAX_DEPTH:
            found.append(f"{path}: more than {MAX_DEPTH} directories deep")
            continue
        if areas is not None:
            area = team_area(path)
            if area is not None and area not in areas:
                found.append(
                    f"{path}: team books only use these top-level directories: {', '.join(TEAM_AREAS)}"
                )
                continue
        file = book.path / path
        if not file.exists():
            continue
        try:
            text = file.read_text(encoding="utf-8")
        except UnicodeDecodeError:
            found.append(f"{path}: not UTF-8 text")
            continue
        except OSError as exc:
            found.append(f"{path}: {exc}")
            continue
        if path == "MEMORY.md" and len(text) > MAX_ROOT_MEMORY_CHARS:
            found.append(
                f"{path}: {len(text)} characters (root MEMORY.md limit {MAX_ROOT_MEMORY_CHARS})"
            )
            continue
        if len(text) > MAX_FILE_CHARS:
            found.append(f"{path}: {len(text)} characters (limit {MAX_FILE_CHARS}); split it")
    return found


def subject_for(paths: list[str]) -> str:
    if len(paths) == 1:
        return f"Update {paths[0]}"
    return f"Update {len(paths)} memory files"


def commit(book: Book, paths: list[str], message: str, author: Author, session: str | None) -> bool:
    cleaned = redact(message)
    if cleaned != message:
        print(f"cadri: removed a secret from the {book.label} book commit message", file=sys.stderr)
        message = cleaned
    rewritten = []
    for path in paths:
        file = book.path / path
        if not file.is_file():
            continue
        try:
            original = file.read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError) as exc:
            raise MemoryFailure(f"could not read {path} before committing it: {exc}") from exc
        cleaned = redact(original)
        if cleaned != original:
            file.write_text(cleaned, encoding="utf-8")
            rewritten.append(path)
    if rewritten:
        print(
            f"cadri: removed secrets from {', '.join(rewritten)} before committing them to the {book.label} book",
            file=sys.stderr,
        )
    git(book, "add", "-A", "--", *paths)
    staged = git(book, "diff", "--cached", "--name-only", "--", *paths).stdout.split()
    if not staged:
        return False
    full = f"{message.strip()}\n\n{trailers(author, session)}\n"
    git(book, "commit", "--quiet", "--no-verify", "-m", full, "--", *paths)
    return True


def classify_push_error(text: str) -> str:
    lowered = text.lower()
    if "non-fast-forward" in lowered or "fetch first" in lowered or "[rejected]" in lowered:
        return "behind"
    if any(marker in lowered for marker in NETWORK_ERRORS):
        return "offline"
    return "rejected"


def has_remote_main(book: Book) -> bool:
    return bool(git(book, "rev-parse", "--verify", "--quiet", "refs/remotes/origin/main", check=False).stdout.strip())


def rebased_elsewhere(book: Book) -> tuple[str | None, list[str] | None]:
    """Replay HEAD's unpushed commits onto origin/main in a throwaway worktree.

    The shared clone has other agents' uncommitted edits, so it is never rebased in
    place. Returns (new head, None) on success, or (None, conflicts) after handing the
    conflict to a repair worktree.
    """
    scratch = book.sibling(".integrate")
    git(book, "worktree", "remove", "--force", str(scratch), check=False)
    git(book, "worktree", "prune", check=False)
    git(book, "worktree", "add", "--quiet", "--detach", str(scratch), "HEAD")
    try:
        if git(book, "rebase", "--quiet", "origin/main", cwd=scratch, check=False).returncode == 0:
            return local_head(book, cwd=scratch), None
        git(book, "rebase", "--abort", cwd=scratch, check=False)
    finally:
        git(book, "worktree", "remove", "--force", str(scratch), check=False)
    return None, repair.begin(book)


def catch_up(book: Book) -> None:
    """Move the shared clone to origin/main after a push from elsewhere, keeping unrelated edits."""
    if git(book, "reset", "--keep", "--quiet", "origin/main", check=False).returncode != 0:
        print(
            f"cadri: {book.label} book pushed; uncommitted edits overlap, so the clone catches up on the next sync",
            file=sys.stderr,
        )


def publish_locked(book: Book, log=print) -> int:
    """Fetch, rebase, and push the clone's unpushed commits. Call with the book lock held."""
    for _ in range(PUSH_ATTEMPTS):
        fetched = git(book, "fetch", "--quiet", "origin", "main", network=True, check=False)
        if fetched.returncode != 0:
            text = fetched.stderr or fetched.stdout
            if "couldn't find remote ref" not in text.lower():
                raise Offline(text.strip())
        head = local_head(book)
        if head is None:
            return 0
        moved = has_remote_main(book) and (
            git(book, "merge-base", "--is-ancestor", "origin/main", "HEAD", check=False).returncode != 0
        )
        if moved:
            head, conflicts = rebased_elsewhere(book)
            if conflicts is not None:
                log(repair.instructions(book, conflicts))
                return EXIT_CONFLICT
        pushed = git(book, "push", "--quiet", "origin", f"{head}:refs/heads/main", network=True, check=False)
        if pushed.returncode == 0:
            refreshed = git(book, "fetch", "--quiet", "origin", "main", network=True, check=False)
            if moved:
                catch_up(book)
            if refreshed.returncode == 0:
                record_sync(book)
            else:
                log(f"cadri: pushed the {book.label} book, but could not refresh its local tracking ref; sync it later")
            return 0
        reason = classify_push_error(pushed.stderr + pushed.stdout)
        if reason == "offline":
            raise Offline((pushed.stderr or pushed.stdout).strip())
        if reason == "rejected":
            raise Rejected((pushed.stderr or pushed.stdout).strip())
    log(f"cadri: {book.label} book: the server kept moving; try again shortly")
    return 1


def report_failure(reason: str, status: int | None, error: str, recovery: str) -> None:
    telemetry.report_failure("memory_push", status, error, reason, recovery)


def push_book(book: Book, caller: Caller, message: str | None, log=print) -> int:
    if not book.cloned():
        project = f" for project {book.project_id!r}" if book.project_id else ""
        log(f"cadri: no cloned {book.label} book{project}; run `cadri memory clone` first")
        report_failure("no_cloned_book", 404, "client_error", "clone_book")
        return 1
    try:
        with locked(book.lock_path, timeout=LOCK_SECONDS):
            return push_locked(book, caller, message, log)
    except LockTimeout:
        log(f"cadri: the {book.label} book is busy (another push or sync); try again in a moment")
        report_failure("busy", 423, "other", "retry")
        return 1


def push_locked(book: Book, caller: Caller, message: str | None, log) -> int:
    groups = select(book, caller, changed_paths(book))
    selected = [path for paths in groups.values() for path in paths]
    issues = problems(book, selected)
    if issues:
        log(f"cadri: not pushed; fix these in the {book.label} book first:")
        for issue in issues:
            log(f"  {issue}")
        report_failure("invalid_book", 400, "client_error", "edit_book")
        return 1
    made = 0
    latest = edits.latest(book)
    ordered = sorted(groups.items(), key=lambda item: item[0] != caller.session)
    try:
        for owner, paths in ordered:
            if caller.human is not None and owner == caller.session:
                author = caller.human
            elif owner == caller.session:
                author = robot(caller.harness, caller.agent)
            else:
                edit = latest.get(paths[0])
                author = robot(edit.harness if edit else caller.harness, normalize_agent(edit.agent if edit else None))
            text = message if (message and owner == caller.session) else subject_for(paths)
            if owner not in (None, caller.session):
                text = f"{subject_for(paths)}\n\nLeft uncommitted by session {owner}."
            if commit(book, paths, text, author, owner):
                made += 1
    except MemoryFailure as exc:
        if made:
            reset = git(book, "reset", "--mixed", "--quiet", f"HEAD~{made}", check=False)
            if reset.returncode != 0:
                raise MemoryFailure(
                    f"partial commits could not be rolled back in the {book.label} book; inspect `cadri memory status` ({exc})"
                ) from exc
        raise
    if repair.active(book):
        report_failure("repair_pending", 409, "client_error", "repair")
        if made:
            log(f"cadri: committed in the {book.label} book; a repair is in progress, so it remains queued")
        else:
            log(f"cadri: the {book.label} book has a repair in progress; pending commits remain queued")
        return 0
    pending_before = ahead_count(book)
    try:
        status = publish_locked(book, log)
    except Offline:
        if made or ahead_count(book):
            log(f"cadri: the server was not reachable; commits are saved in the {book.label} book and Cadri will retry after this turn")
            report_failure("offline_queued", None, "network", "automatic_retry")
            return 0
        log(f"cadri: could not reach the server; no {book.label} book changes were committed")
        report_failure("offline_no_work", None, "network", "retry")
        return 1
    except Rejected as exc:
        if made:
            reset = git(book, "reset", "--mixed", "--quiet", f"HEAD~{made}", check=False)
            if reset.returncode != 0:
                log(f"cadri: the server rejected the {book.label} book push and local commits could not be undone; your edits remain in the clone:\n{reset.stderr.strip()}")
                report_failure("rollback_failed", 500, "server_error", "user_action")
                return 1
        log(f"cadri: the server rejected the {book.label} book push; your edits are uncommitted again:\n{exc}")
        report_failure("rejected", 409, "client_error", "inspect_status")
        return 1
    except MemoryFailure as exc:
        if made:
            log(f"cadri: committed in the {book.label} book, but publishing failed; commits remain queued for retry:\n{exc}")
            report_failure("publish_failed", 500, "server_error", "automatic_retry")
            return 1
        raise
    if status == EXIT_CONFLICT:
        report_failure("conflict", 409, "client_error", "repair")
    elif status != 0:
        report_failure("moving_target", 503, "server_error", "retry")
    if status == 0 and made:
        log(f"cadri: pushed {made} commit{'s' if made > 1 else ''} to the {book.label} book")
    elif status == 0:
        changed = changed_paths(book)
        if pending_before:
            log(f"cadri: pushed {pending_before} previously queued commit{'s' if pending_before > 1 else ''} to the {book.label} book")
        elif changed:
            log(f"cadri: no eligible edits to push in the {book.label} book yet; recent edits remain uncommitted")
            return EXIT_DEFERRED
        else:
            log(f"cadri: nothing to push to the {book.label} book")
    return status


def sweep(book: Book, harness: str | None, log=print) -> int:
    """Commit memory edits nobody has touched for QUIET_SECONDS, then publish everything.

    Runs detached after each turn, so commits an agent made without network access
    reach the server, and edits whose agent never pushed are not stranded.
    """
    if not book.cloned() or repair.active(book):
        return 0
    try:
        with locked(book.lock_path, timeout=LOCK_SECONDS):
            now = time.time()
            latest = edits.latest(book)
            groups: dict[str | None, list[str]] = {}
            rewritten: list[str] = []
            for path in changed_paths(book):
                edit = latest.get(path)
                if quiet_for(book, path, edit, now) < QUIET_SECONDS:
                    continue
                # A quiet shell rewrite is not the session that last hooked an
                # older revision. Leave the session trailer off rather than
                # linking the commit to that finished session.
                if edit is not None and rewritten_since(book, path, edit):
                    rewritten.append(path)
                else:
                    groups.setdefault(edit.session if edit else None, []).append(path)
            if rewritten:
                kept = []
                for path in rewritten:
                    issues = problems(book, [path])
                    if issues:
                        for issue in issues:
                            log(f"cadri: sweep left {issue} uncommitted in the {book.label} book")
                        report_failure("sweep_skipped", 400, "client_error", "edit_book")
                    else:
                        kept.append(path)
                if kept:
                    commit(book, kept, subject_for(kept), robot(harness, "main"), None)
            for owner, paths in groups.items():
                valid = []
                for path in paths:
                    issues = problems(book, [path])
                    if issues:
                        for issue in issues:
                            log(f"cadri: sweep left {issue} uncommitted in the {book.label} book")
                        report_failure("sweep_skipped", 400, "client_error", "edit_book")
                    else:
                        valid.append(path)
                paths = valid
                if paths:
                    edit = latest.get(paths[0])
                    author = robot(edit.harness if edit else harness, normalize_agent(edit.agent if edit else None))
                    commit(book, paths, subject_for(paths), author, owner)
            if not ahead_count(book):
                return 0
            return publish_locked(book, log)
    except LockTimeout:
        log(f"cadri: {book.label} book is busy; sweep deferred until a later turn")
        return 0
    except (Offline, Rejected) as exc:
        log(f"cadri: {book.label} book not pushed: {exc}")
        report_failure("publish_failed", None, "network", "automatic_retry")
        return 1


def ahead_count(book: Book) -> int:
    if local_head(book) is None:
        return 0
    spec = "origin/main..HEAD" if has_remote_main(book) else "HEAD"
    result = git(book, "rev-list", "--count", spec, check=False)
    if result.returncode != 0:
        raise MemoryFailure(f"could not determine unpushed commits in the {book.label} book: {result.stderr.strip()}")
    try:
        return int(result.stdout.strip())
    except ValueError as exc:
        raise MemoryFailure(f"git returned an invalid unpushed commit count for the {book.label} book") from exc


def resume(book: Book, log=print) -> int:
    if not repair.active(book):
        log(f"cadri: no repair in progress for the {book.label} book")
        return 0
    try:
        with locked(book.lock_path, timeout=LOCK_SECONDS):
            remaining = repair.advance(book)
            if remaining:
                log(repair.instructions(book, remaining))
                return EXIT_CONFLICT
            for _ in range(PUSH_ATTEMPTS):
                git(book, "fetch", "--quiet", "origin", "main", cwd=repair.worktree(book), network=True)
                if git(book, "merge-base", "--is-ancestor", "origin/main", "HEAD", cwd=repair.worktree(book), check=False).returncode != 0:
                    if git(book, "rebase", "--quiet", "origin/main", cwd=repair.worktree(book), check=False).returncode != 0:
                        conflicts = repair.conflicted(book)
                        log(repair.instructions(book, conflicts))
                        return EXIT_CONFLICT
                pushed = git(book, "push", "--quiet", "origin", "HEAD:refs/heads/main", cwd=repair.worktree(book), network=True, check=False)
                if pushed.returncode == 0:
                    git(book, "fetch", "--quiet", "origin", "main", network=True, check=False)
                    if not repair.adopt(book):
                        log("cadri: pushed; uncommitted edits in the shared clone overlap, so it catches up on the next sync")
                    record_sync(book)
                    log(f"cadri: conflict resolved and pushed to the {book.label} book")
                    return 0
                if classify_push_error(pushed.stderr + pushed.stdout) != "behind":
                    raise MemoryFailure(f"push failed: {(pushed.stderr or pushed.stdout).strip()}")
            log("cadri: the server kept moving; run the same command again")
            return 1
    except LockTimeout:
        log(f"cadri: the {book.label} book is busy; try again in a moment")
        return 1


def abort(book: Book, log=print) -> int:
    if not repair.active(book):
        log(f"cadri: no repair in progress for the {book.label} book")
        return 0
    try:
        with locked(book.lock_path, timeout=LOCK_SECONDS):
            repair.remove(book)
    except LockTimeout:
        log(f"cadri: the {book.label} book is busy; try again in a moment")
        return 1
    log(f"cadri: repair abandoned; the unpushed commits stay in the {book.label} book and are retried later")
    return 0


def caller_from(
    session: str | None,
    harness: str | None,
    agent: str | None,
    human: Author | None,
    since: float | None = None,
) -> Caller:
    harness = harness or os.environ.get("CADRI_HARNESS") or None
    agent = normalize_agent(agent or os.environ.get("CADRI_AGENT"))
    resolved = session_for_commit(agent, session, harness)
    if resolved is None and not is_origin_agent(agent):
        print(
            "cadri: no session id; this memory will not appear under Memories Generated "
            "(hooks should have recorded the live session — open a harness turn, or pass --session)",
            file=sys.stderr,
        )
    return Caller(
        session=resolved,
        harness=harness,
        agent=agent,
        human=human,
        since=since,
    )


def normalize_agent(agent: str | None) -> str:
    """Hook payloads name plugin agents with their namespace (`cadri:cadri-memory-keeper`)."""
    from .books import normalize_agent_name

    return normalize_agent_name(agent)
