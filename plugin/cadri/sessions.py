"""Past sessions on the Cadri server: read one, or search them alongside the memory books.

The server decides what this account may see: sessions in projects it can open, and its
own sessions that have no project. A teammate's session is readable here when the project
is shared, even though it never ran on this machine.
"""

from __future__ import annotations

import json
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

from . import auth
from .memory import books as bk
from .memory import recall

TIMEOUT_SECONDS = 10
SESSION_HITS = 3
MEMORY_LINES = 3


class Unavailable(Exception):
    """The server could not answer: offline, signed out, or an error."""


def get_json(base: str, path: str, timeout: float = TIMEOUT_SECONDS) -> object:
    request = urllib.request.Request(
        f"{base}{path}",
        headers={"Accept": "application/json", **auth.auth_headers(base)},
        method="GET",
    )
    with urllib.request.urlopen(request, timeout=timeout) as response:
        return json.loads(response.read() or b"null")


def fetch(base: str, session_id: str) -> dict | None:
    """One session with its chat, or None when the server has none this account can see."""
    try:
        data = get_json(base, f"/api/sessions/{urllib.parse.quote(session_id, safe='')}")
    except urllib.error.HTTPError as exc:
        if exc.code == 404:
            return None
        raise Unavailable(f"the server answered {exc.code}") from exc
    except (OSError, ValueError) as exc:
        raise Unavailable(str(exc)) from exc
    return data if isinstance(data, dict) else None


def search(base: str, query: str, project_id: str | None = None, limit: int = SESSION_HITS) -> list[dict]:
    params = {"q": query, "limit": str(limit)}
    if project_id:
        params["project_id"] = project_id
    try:
        data = get_json(base, f"/api/search/sessions?{urllib.parse.urlencode(params)}")
    except urllib.error.HTTPError as exc:
        raise Unavailable(f"the server answered {exc.code}") from exc
    except (OSError, ValueError) as exc:
        raise Unavailable(str(exc)) from exc
    return [hit for hit in data if isinstance(hit, dict)] if isinstance(data, list) else []


def heading(session: dict) -> str:
    """`session <id> · <harness> · <user> · <start>`, leaving out what is unknown."""
    parts = [f"session {session.get('session_id')}"]
    for key in ("harness", "user_id", "started_at"):
        value = session.get(key)
        if isinstance(value, str) and value:
            parts.append(value)
    return " · ".join(parts)


def _block(label: str, *parts: object) -> str:
    text = "\n".join(part.strip() for part in parts if isinstance(part, str) and part.strip())
    return f"{label}\n{text}" if text else ""


def document(detail: dict) -> str:
    """The chat as the server indexes it: each message, plan, and canvas in order."""
    messages = [message for message in detail.get("messages") or [] if isinstance(message, dict)]
    documents = []
    for plan in detail.get("plans") or []:
        if isinstance(plan, dict):
            label = f"[plan: {plan.get('title') or 'Plan'}]"
            documents.append((plan.get("after_message") or 0, _block(label, plan.get("overview"), plan.get("body"))))
    for canvas in detail.get("canvases") or []:
        if isinstance(canvas, dict):
            label = f"[canvas: {canvas.get('title') or 'Canvas'}]"
            documents.append((canvas.get("after_message") or 0, _block(label, canvas.get("body"))))
    blocks = []
    for index, message in enumerate(messages):
        label = "[user]" if message.get("role") == "user" else "[assistant]"
        blocks.append(_block(label, *(message.get("notes") or []), message.get("text")))
        blocks += [block for after, block in documents if after == index]
    blocks += [block for after, block in documents if after >= len(messages)]
    return "\n\n".join(block for block in blocks if block)


def render_session(detail: dict) -> str:
    return f"{heading(detail)}\n\n{document(detail)}\n"


def render_search(base: str, query: str, cwd: str | Path | None = None, all_projects: bool = False) -> str:
    """A few memory lines and a few past sessions that match `query`."""
    parts = []
    books = [book for book in bk.local_books(base, cwd=cwd) if book.path.is_dir()]
    found = recall.mentions(
        books, query, per_term=1, max_terms=MEMORY_LINES, quiet=recall.quiet_paths(base)
    )
    if found:
        hits = [hit for mention in found for hit in mention.shown]
        infos = recall.hit_provenance(hits)
        lines = ["## Memory"]
        for hit in hits:
            info = infos.get((str(hit.book.path), hit.path, hit.line))
            lines.append(recall.format_hit(hit, info, indent=""))
        parts.append("\n".join(lines))
    project_id = None if all_projects else bk.resolve_project_id(base, cwd=cwd)
    try:
        hits = search(base, query, project_id)
    except Unavailable as exc:
        parts.append(f"## Past sessions\n\nPast sessions could not be searched: {exc}")
        return "\n\n".join(parts) + "\n"
    if hits:
        lines = ["## Past sessions"]
        for hit in hits:
            lines += ["", f"### {heading(hit)}", "", hit.get("text") or ""]
            if hit.get("truncated"):
                lines += ["", f"(cut to the matching part; read it all with `cadri memory session {hit.get('session_id')}`)"]
        parts.append("\n".join(lines))
    if not parts:
        return f"Nothing in memory or past sessions matches {query!r}.\n"
    return "\n\n".join(parts) + "\n"
