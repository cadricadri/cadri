"""Session capture: turn a hook payload into a session row and upload it.

The hooks call this from a detached process after answering the harness, so a slow
network never stalls the agent.
"""

from __future__ import annotations

import os
import sys
import time
from pathlib import Path

from . import auth, canvases, health, projects
from . import version as plugin_version
from .discover import cursor, opencode
from .files import read_utf8
from .upload import post_session, without_secrets

HARNESSES = ("claude_code", "cursor", "codex", "opencode")
ALIASES = {"claude": "claude_code"}
UPLOAD_TIMEOUT_SECONDS = 30


def text(event: dict, *keys: str) -> str | None:
    for key in keys:
        value = event.get(key)
        if isinstance(value, str) and value:
            return value
    return None


def read_file(path: str | None) -> str:
    if not path:
        return ""
    try:
        return read_utf8(Path(path))
    except OSError:
        return ""


def cursor_transcript(conversation_id: str) -> str | None:
    root = Path.home() / ".cursor" / "projects"
    if not root.is_dir():
        return None
    for project in root.iterdir():
        folder = project / "agent-transcripts"
        for candidate in (folder / conversation_id / f"{conversation_id}.jsonl", folder / f"{conversation_id}.jsonl"):
            if candidate.is_file():
                return str(candidate)
    return None


def transcript_text(harness: str, event: dict) -> str:
    """The session blob this event would upload, or "" when there is nothing yet."""
    harness = ALIASES.get(harness, harness)
    if harness == "cursor":
        thread_id = text(event, "conversation_id", "session_id")
        if thread_id is None:
            return ""
        return read_file(text(event, "transcript_path") or cursor_transcript(thread_id))
    if harness == "opencode":
        thread_id = text(event, "session_id")
        if thread_id is None:
            return ""
        db = opencode.database(Path.home())
        return opencode.export_session_json(db, thread_id) if db else ""
    if text(event, "session_id") is None:
        return ""
    content = read_file(text(event, "transcript_path"))
    last = text(event, "last_assistant_message")
    if last and last not in content:
        content = f"{content}\n{last}" if content else last
    return content


def build_payload(harness: str, event: dict) -> dict | None:
    """The session row for this event, or None when there is nothing to upload yet."""
    harness = ALIASES.get(harness, harness)
    hook_event = text(event, "hook_event_name")
    if harness == "cursor":
        thread_id = text(event, "conversation_id", "session_id")
    else:
        thread_id = text(event, "session_id")
    if thread_id is None:
        return None
    content = canvases.refresh(transcript_text(harness, event), Path.home())
    if not content.strip():
        return None
    payload = {
        "thread_id": thread_id,
        "content": content,
        "hook_event": hook_event,
        "harness": harness,
        "timestamp": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
    }
    model = text(event, "model")
    if model is None and harness == "cursor":
        # Stop hooks usually carry `model`. Backfill and older payloads do not;
        # the transcript file never does either.
        model = cursor.model_name(Path.home(), thread_id)
    if model:
        payload["model"] = model
    if harness == "claude_code":
        payload["session_id"] = thread_id
    cwd = text(event, "cwd", "working_directory", "workspace_roots")
    payload.update(projects.context_for_cwd(cwd))
    return payload


def rebind(base: str, account: str | None) -> bool:
    """Refresh a token issued before the user had a team; the server binds the team on refresh."""
    if os.environ.get("CADRI_API_TOKEN"):
        return False
    entry = auth.token_slot(base, account=account)
    if not isinstance(entry, dict):
        return False
    return auth.refresh_entry(base, entry, UPLOAD_TIMEOUT_SECONDS, account=account) is not None


def upload(payload: dict) -> None:
    base = auth.server_url()
    # Unbound live sessions stay local until the user links a project.
    if "cwd" in payload and "project_id" not in payload:
        print(
            "cadri: session not uploaded — this repo is not linked to a Cadri project. "
            "Follow cadri-project-link or run `cadri project link --create` "
            "(or `cadri project skip` to silence reminders).",
            file=sys.stderr,
        )
        return
    account = None
    binding = projects.resolve_from_cwd(payload.get("cwd") or payload.get("git_root"), url=base)
    if binding and isinstance(binding.get("user_id"), str):
        account = binding["user_id"]
    try:
        status, body = post_session(base, payload, UPLOAD_TIMEOUT_SECONDS, account=account)
    except (OSError, ValueError) as exc:
        print(f"cadri: {plugin_version.note(f'could not reach {base}: {exc}')}", file=sys.stderr)
        health.failed(base, "upload", None, "network")
        health.enqueue(base, without_secrets(payload), account)
        return
    error = health.classify(status, body)
    if error == "no_organization" and rebind(base, account):
        try:
            status, body = post_session(base, payload, UPLOAD_TIMEOUT_SECONDS, account=account)
        except (OSError, ValueError):
            status, body = None, {}
        error = health.classify(status, body)
    if status in (200, 201):
        health.record_success(base)
        health.drain(base, lambda url, queued, who: post_session(url, queued, UPLOAD_TIMEOUT_SECONDS, account=who))
        return
    fix = health.hint(error)
    detail = f"; {fix}" if fix else ""
    print(
        f"cadri: {plugin_version.note(f'{base}/api/sessions returned {status}{detail}')}",
        file=sys.stderr,
    )
    health.failed(base, "upload", status, error)
    if error in health.RETRYABLE:
        health.enqueue(base, without_secrets(payload), account)


def capture(harness: str, event: dict) -> None:
    payload = build_payload(harness, event)
    if payload is not None:
        upload(payload)
