"""Best-effort durations for CLI, hooks, and the MCP search tool.

The engine keeps an allowlist of command names. A missing server, a missing
login, or a slow post never changes the command's exit code.
"""

from __future__ import annotations

import hashlib
import json
import math
import os
import time
import urllib.error
import urllib.request
from pathlib import Path

from . import auth
from . import state
from . import version as plugin_version

TIMEOUT_SECONDS = 1.0
FAILURE_RETRY_SECONDS = 0.25
FAILURE_QUEUE_LIMIT = 100
FAILURE_REASONS = {
    "no_cloned_book", "no_project", "invalid_book", "busy", "offline_queued", "offline_no_work",
    "rejected", "conflict", "moving_target", "publish_failed", "commit_failed",
    "rollback_failed", "repair_pending", "repair_failed", "sweep_skipped", "clone_failed",
    "sync_failed", "other",
}
FAILURE_RECOVERY = {
    "automatic_retry", "clone_book", "edit_book", "retry", "repair", "inspect_status",
    "user_action", "none",
}


def report(command: str, seconds: float) -> None:
    if not math.isfinite(seconds) or seconds < 0 or not _configured():
        return
    try:
        url = f"{auth.server_url().rstrip('/')}/api/telemetry/plugin"
        body = json.dumps({"command": command, "duration_ms": seconds * 1000}).encode()
        request = urllib.request.Request(
            url,
            data=body,
            headers={"Content-Type": "application/json", **plugin_version.headers()},
            method="POST",
        )
        with urllib.request.urlopen(request, timeout=TIMEOUT_SECONDS):
            pass
    except Exception:
        # A beacon must not change the command's exit code.
        pass
    try:
        drain_failure_queue()
    except Exception:
        pass


def report_failure(
    command: str,
    status: int | None,
    error: str,
    reason: str = "other",
    recovery: str = "none",
) -> None:
    """Report a bounded diagnostic, retaining it locally if the server is offline."""
    try:
        if os.environ.get("CADRI_NO_TELEMETRY") or not _configured():
            return
        body = {
            "command": command,
            "status": status,
            "error": error,
            "reason": reason if reason in FAILURE_REASONS else "other",
            "recovery": recovery if recovery in FAILURE_RECOVERY else "none",
        }
        if _throttled(body):
            return
        if _send_failure(body, TIMEOUT_SECONDS):
            return
        _queue_failure(body)
    except Exception:
        # Diagnostics are never allowed to make the memory command fail.
        return


def _throttled(body: dict) -> bool:
    path = state.state_dir() / "plugin-failure-throttle.json"
    key = f"{body['command']}:{body['reason']}"
    now = time.time()
    try:
        with state.locked(path.with_suffix(".lock"), timeout=0):
            records = state.read_json(path)
            previous = float(records.get(key) or 0)
            if now - previous < 900:
                return True
            records = {item: at for item, at in records.items() if now - float(at) < 86400}
            records[key] = now
            state.write_json(path, records)
    except (OSError, state.LockTimeout):
        return False
    return False


def _send_failure(body: dict, timeout: float) -> bool:
    try:
        request = urllib.request.Request(
            f"{auth.server_url().rstrip('/')}/api/telemetry/plugin/failure",
            data=json.dumps(body).encode(),
            headers={"Content-Type": "application/json", **plugin_version.headers()},
            method="POST",
        )
        with urllib.request.urlopen(request, timeout=timeout):
            return True
    except urllib.error.HTTPError as exc:
        # A client error means this event cannot be accepted by this server version.
        return 400 <= exc.code < 500 and exc.code != 429
    except Exception:
        return False


def _failure_queue() -> Path:
    return state.state_dir() / "plugin-failure-queue"


def _queue_failure(body: dict) -> None:
    directory = _failure_queue()
    key = f"{time.time_ns()}\0{json.dumps(body, sort_keys=True)}"
    try:
        state.write_json(directory / f"{hashlib.sha256(key.encode()).hexdigest()}.json", body)
        files = sorted(directory.glob("*.json"), key=lambda path: path.stat().st_mtime)
        for path in files[:-FAILURE_QUEUE_LIMIT]:
            path.unlink(missing_ok=True)
    except OSError:
        pass


def drain_failure_queue() -> None:
    """Send at most one old diagnostic per command, with a short timeout."""
    if os.environ.get("CADRI_NO_TELEMETRY") or not _configured():
        return
    directory = _failure_queue()
    try:
        with state.locked(directory.with_name("plugin-failure-queue.lock"), timeout=0):
            for path in sorted(directory.glob("*.json"), key=lambda item: item.stat().st_mtime):
                body = state.read_json(path)
                if not body:
                    path.unlink(missing_ok=True)
                    continue
                if _send_failure(body, FAILURE_RETRY_SECONDS):
                    path.unlink(missing_ok=True)
                break
    except Exception:
        return


def _configured() -> bool:
    if os.environ.get("CADRI_URL") or os.environ.get("CADRI_API_TOKEN"):
        return True
    try:
        return bool(auth.load_credentials())
    except OSError:
        return False
