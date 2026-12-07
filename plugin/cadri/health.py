"""Whether uploads are working, told to the user and to the Cadri team.

A failed upload used to be one stderr line inside an agent hook. Now it also:

- reports itself to the engine (`/api/telemetry/plugin/failure`, unauthenticated
  on purpose: the failure may be that this machine cannot authenticate),
- leaves `state/last_upload.json` so `cadri status` and the next session start
  can tell the user what is wrong and how to fix it,
- keeps the session in `state/upload-queue/` so it is sent once the problem is
  fixed (next successful upload, or `cadri login`).
"""

from __future__ import annotations

import hashlib
import json
import os
import time
import urllib.request
from pathlib import Path
from typing import Callable

from . import state
from . import version as plugin_version

REPORT_TIMEOUT_SECONDS = 1.0
QUEUE_MAX_FILES = 200
QUEUE_MAX_AGE_SECONDS = 14 * 24 * 60 * 60

# Hints for the person at the keyboard, keyed by `classify()`.
HINTS = {
    "unauthorized": "run `cadri login`",
    "refresh_failed": "run `cadri login`",
    "payment_required": "your Cadri team's trial or subscription has ended; open Billing in the Cadri web app",
    "no_organization": "create your team in the Cadri web app, then run `cadri login`",
    "forbidden": "this account cannot write here; check `cadri account list` and the repo's project",
    "server_error": "the Cadri server had an error; sessions are kept and will be sent automatically",
    "network": "could not reach the Cadri server; sessions are kept and will be sent automatically",
}

# Statuses where sending the same payload later can succeed.
RETRYABLE = {"unauthorized", "refresh_failed", "payment_required", "no_organization", "server_error", "network"}


def classify(status: int | None, body: dict | None = None) -> str:
    """The engine's `PLUGIN_FAILURE_ERRORS` label for what the server answered."""
    error = (body or {}).get("error")
    if status is None:
        return "network"
    if status == 401:
        return "unauthorized"
    if status == 402:
        return "payment_required"
    if status == 403:
        return "no_organization" if error == "no_organization" else "forbidden"
    if status >= 500:
        return "server_error"
    return "client_error"


def hint(error: str) -> str:
    return HINTS.get(error, "")


def report(base: str, command: str, status: int | None, error: str) -> None:
    """Best effort; never raises and never waits more than a second."""
    if os.environ.get("CADRI_NO_TELEMETRY"):
        return
    request = urllib.request.Request(
        f"{base.rstrip('/')}/api/telemetry/plugin/failure",
        data=json.dumps({"command": command, "status": status, "error": error}).encode(),
        headers={"Content-Type": "application/json", **plugin_version.headers()},
        method="POST",
    )
    try:
        with urllib.request.urlopen(request, timeout=REPORT_TIMEOUT_SECONDS):
            return
    except Exception:
        return


# --- last upload ----------------------------------------------------------------


def last_upload_path() -> Path:
    return state.state_dir() / "last_upload.json"


def last_upload() -> dict:
    return state.read_json(last_upload_path())


def record_success(base: str) -> None:
    record = {"ok": True, "at": time.time(), "url": base}
    previous = last_upload()
    if previous.get("ok") is False:
        record["recovered_from"] = previous.get("error")
    try:
        state.write_json(last_upload_path(), record)
    except OSError:
        pass


def record_failure(base: str, command: str, status: int | None, error: str) -> None:
    previous = last_upload()
    failures = int(previous.get("failures") or 0) + 1 if previous.get("ok") is False else 1
    record = {
        "ok": False,
        "at": time.time(),
        "url": base,
        "command": command,
        "status": status,
        "error": error,
        "hint": hint(error),
        "failures": failures,
        "first_failed_at": previous.get("first_failed_at") if previous.get("ok") is False else time.time(),
    }
    try:
        state.write_json(last_upload_path(), record)
    except OSError:
        pass


def failed(base: str, command: str, status: int | None, error: str) -> None:
    """Remember and report one failure."""
    record_failure(base, command, status, error)
    report(base, command, status, error)


def describe(record: dict | None = None, now: float | None = None) -> str:
    """One line for `cadri status` and session start, or "" when nothing ever ran."""
    record = last_upload() if record is None else record
    if not record:
        return ""
    now = time.time() if now is None else now
    ago = _ago(now - float(record.get("at") or now))
    queued = queue_size()
    waiting = f" {queued} session{'s' if queued != 1 else ''} waiting to upload." if queued else ""
    if record.get("ok"):
        return f"Last session upload succeeded {ago}.{waiting}"
    status = record.get("status")
    what = f"HTTP {status}" if status else "no connection"
    since = _ago(now - float(record.get("first_failed_at") or record.get("at") or now))
    fix = f" Fix: {record['hint']}." if record.get("hint") else ""
    return f"Session uploads are failing ({record.get('error')}, {what}) since {since}.{fix}{waiting}"


def warning() -> str:
    """The session-start notice, or "" while uploads work."""
    record = last_upload()
    if not record or record.get("ok"):
        return ""
    return f"Cadri: {describe(record)}"


def _ago(seconds: float) -> str:
    seconds = max(0, int(seconds))
    if seconds < 90:
        return "just now"
    if seconds < 90 * 60:
        return f"{seconds // 60} minutes ago"
    if seconds < 36 * 3600:
        return f"{seconds // 3600} hours ago"
    return f"{seconds // 86400} days ago"


# --- retry queue ----------------------------------------------------------------


def queue_dir() -> Path:
    return state.state_dir() / "upload-queue"


def queue_size() -> int:
    try:
        return sum(1 for path in queue_dir().glob("*.json"))
    except OSError:
        return 0


def enqueue(base: str, payload: dict, account: str | None = None) -> None:
    """Keep `payload` (already without secrets) for a later retry. Newer replaces older for the same session."""
    key = f"{base}\0{payload.get('session_id') or payload.get('thread_id') or json.dumps(payload, sort_keys=True)}"
    name = hashlib.sha256(key.encode()).hexdigest()[:32] + ".json"
    record = {"url": base, "account": account, "queued_at": time.time(), "payload": payload}
    try:
        state.write_json(queue_dir() / name, record)
        _trim()
    except OSError:
        pass


def _trim() -> None:
    files = sorted(queue_dir().glob("*.json"), key=lambda path: path.stat().st_mtime)
    cutoff = time.time() - QUEUE_MAX_AGE_SECONDS
    for index, path in enumerate(files):
        if len(files) - index > QUEUE_MAX_FILES or path.stat().st_mtime < cutoff:
            path.unlink(missing_ok=True)


Post = Callable[[str, dict, str | None], tuple[int, dict]]


def drain(base: str, post: Post, limit: int = 50) -> tuple[int, int]:
    """Send queued sessions for `base`, oldest first. Stops at the first failure.

    Returns (sent, left). Only one process drains at a time; others return (0, size).
    """
    try:
        with state.locked(queue_dir().with_name("upload-queue.lock"), timeout=0):
            return _drain(base, post, limit)
    except state.LockTimeout:
        return 0, queue_size()
    except OSError:
        return 0, queue_size()


def _drain(base: str, post: Post, limit: int) -> tuple[int, int]:
    sent = 0
    files = sorted(queue_dir().glob("*.json"), key=lambda path: path.stat().st_mtime)
    for path in files[:limit]:
        record = state.read_json(path)
        if record.get("url") != base or not isinstance(record.get("payload"), dict):
            continue
        try:
            status, _ = post(base, record["payload"], record.get("account"))
        except (OSError, ValueError):
            break
        if status in (200, 201):
            path.unlink(missing_ok=True)
            sent += 1
        elif classify(status) in RETRYABLE:
            break
        else:
            # The server rejected this payload itself; retrying cannot help.
            path.unlink(missing_ok=True)
    return sent, queue_size()
