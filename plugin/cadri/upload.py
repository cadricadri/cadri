"""POST sessions to a Cadri server.

Secret values are removed from the transcript before it is sent. The local
transcript file is left as the harness wrote it.
"""

from __future__ import annotations

import json
import re
import sys
import urllib.error
import urllib.request
from typing import Any

from . import auth as cadri_auth
from . import secrets

REFRESH_TIMEOUT_SECONDS = 5
UPLOAD_TIMEOUT_SECONDS = 60
# Stay under the 32 MiB limit older engines and non-session routes still enforce.
# The hosted session route accepts more, then keeps the start and end of the transcript.
MAX_REQUEST_BYTES = 24 * 1024 * 1024
# One more try when a proxy closes the connection or answers 413. Small enough to
# finish inside the upload timeout on a slow link.
SHRINK_REQUEST_BYTES = 1 * 1024 * 1024
TRUNCATION_MARKER = "\n… [session transcript truncated by Cadri to fit the upload limit] …\n"


def without_secrets(payload: dict[str, Any]) -> dict[str, Any]:
    """The payload Cadri will store. Credential values in `content` are removed."""
    content = payload.get("content")
    if not isinstance(content, str):
        return payload
    cleaned = secrets.redact(content)
    if cleaned == content:
        return payload
    print("cadri: removed secrets from the session before upload", file=sys.stderr)
    return {**payload, "content": cleaned}


# Bytes that json.dumps writes as \u00XX. The short escapes (\n, \t, …) are counted apart.
_OTHER_CONTROLS = re.compile(r"[\x00-\x07\x0b\x0e-\x1f]")
# A partial JSONL line longer than this is kept cut, so one huge line does not
# pull the whole head or tail back to the previous break.
_SNAP_LIMIT = 65536


def _json_string_bytes(text: str) -> int:
    """Byte length of `json.dumps(text, ensure_ascii=False)`, quotes included.

    Counting is exact and stays in C. The upload path used to binary-search by
    re-encoding the whole request, which dominated a large session.
    """
    extra = (
        text.count('"')
        + text.count("\\")
        + text.count("\b")
        + text.count("\f")
        + text.count("\n")
        + text.count("\r")
        + text.count("\t")
    )
    if _OTHER_CONTROLS.search(text):
        extra += 5 * len(_OTHER_CONTROLS.findall(text))
    utf8 = len(text) if text.isascii() else len(text.encode("utf-8"))
    return utf8 + extra + 2


def _window(content: str, max_chars: int) -> str:
    """Head and tail, before redaction, so a huge transcript is not scanned whole."""
    if len(content) <= max_chars:
        return content
    marker = TRUNCATION_MARKER
    budget = max(0, max_chars - len(marker))
    left = (budget + 1) // 2
    right = budget // 2
    return content[:left] + marker + (content[-right:] if right else "")


def _snap_head(head: str) -> str:
    nl = head.rfind("\n")
    if nl == -1 or len(head) - (nl + 1) > _SNAP_LIMIT:
        return head
    return head[: nl + 1]


def _snap_tail(tail: str) -> str:
    nl = tail.find("\n")
    if nl == -1 or nl > _SNAP_LIMIT:
        return tail
    return tail[nl + 1 :]


def _fit_content(content: str, budget: int) -> str:
    """Head and tail whose JSON string encoding fits in `budget` bytes.

    Every character costs at least one encoded byte, so dropping that many
    characters from the middle cannot leave the result over the budget.
    """
    if budget < 2:
        return ""
    if _json_string_bytes(content) <= budget:
        return content
    marker = TRUNCATION_MARKER
    marker_body = _json_string_bytes(marker) - 2
    target = budget - 2 - marker_body
    if target <= 0:
        bare = marker.strip()
        return bare if _json_string_bytes(bare) <= budget else ""
    drop = max(1, (_json_string_bytes(content) - 2) + marker_body - target)
    if drop >= len(content):
        bare = marker.strip()
        return bare if _json_string_bytes(bare) <= budget else ""
    keep = len(content) - drop
    left = (keep + 1) // 2
    right = keep // 2
    head = _snap_head(content[:left])
    tail = _snap_tail(content[-right:] if right else "")
    return head + marker + tail


def _measured(safe: dict[str, Any], max_bytes: int) -> tuple[dict[str, Any], int]:
    """Encode once. If the estimate was short, drop the overflow and encode again."""
    encoded = json.dumps(safe, ensure_ascii=False).encode("utf-8")
    if len(encoded) <= max_bytes:
        return safe, len(encoded)
    content = safe.get("content")
    if not isinstance(content, str) or not content:
        return safe, len(encoded)
    keep = max(0, len(content) - (len(encoded) - max_bytes))
    left = keep // 2
    right = keep - left
    shortened = content[:left] + TRUNCATION_MARKER + (content[-right:] if right else "")
    safe = {**safe, "content": shortened}
    encoded = json.dumps(safe, ensure_ascii=False).encode("utf-8")
    if len(encoded) <= max_bytes:
        return safe, len(encoded)
    safe = {**safe, "content": ""}
    encoded = json.dumps(safe, ensure_ascii=False).encode("utf-8")
    return safe, len(encoded)


def bounded_payload(payload: dict[str, Any], max_bytes: int = MAX_REQUEST_BYTES) -> tuple[dict[str, Any], int]:
    """Redact then bound the encoded request, preserving a useful transcript prefix and suffix."""
    content = payload.get("content")
    # Characters are a lower bound on the encoded size. Cut first so secret
    # redaction never walks a transcript the request cannot send.
    precut = isinstance(content, str) and len(content) > max_bytes
    if precut:
        payload = {**payload, "content": _window(content, max_bytes)}
    safe = without_secrets(payload)
    content = safe.get("content")
    if not isinstance(content, str):
        encoded = json.dumps(safe, ensure_ascii=False).encode("utf-8")
        return safe, len(encoded)
    overhead = len(json.dumps({**safe, "content": ""}, ensure_ascii=False).encode("utf-8")) - 2
    fitted = _fit_content(content, max_bytes - overhead)
    if fitted != content:
        safe = {**safe, "content": fitted}
        print("cadri: session transcript was truncated to fit the upload limit", file=sys.stderr)
    elif precut:
        print("cadri: session transcript was truncated to fit the upload limit", file=sys.stderr)
    return _measured(safe, max_bytes)


def _reason(exc: BaseException) -> BaseException:
    if isinstance(exc, urllib.error.URLError) and isinstance(exc.reason, BaseException):
        return exc.reason
    return exc


def size_reset(exc: BaseException) -> bool:
    """The server closed the socket while the body was still being written.

    nginx answers 413 that way. urllib raises Broken pipe, and that used to
    abort an entire install instead of skipping one session.
    """
    reason = _reason(exc)
    if isinstance(reason, (BrokenPipeError, ConnectionResetError)):
        return True
    text = str(reason).lower()
    return "broken pipe" in text or "connection reset" in text


def _slow(exc: BaseException) -> bool:
    reason = _reason(exc)
    return isinstance(reason, TimeoutError) or "timed out" in str(reason).lower()


def post_session(
    base: str,
    payload: dict[str, Any],
    timeout: float = UPLOAD_TIMEOUT_SECONDS,
    account: str | None = None,
    size: int | None = None,
) -> tuple[int, dict]:
    # Callers that already bounded the body (backfill accounting) pass `size`
    # so a large transcript is not redacted a second time.
    if size is None:
        payload, size = bounded_payload(payload)
    try:
        status, body = _post(base, payload, timeout, account)
    except OSError as exc:
        if size <= SHRINK_REQUEST_BYTES or not (size_reset(exc) or _slow(exc)):
            raise
        payload, _ = bounded_payload(payload, SHRINK_REQUEST_BYTES)
        return _post(base, payload, timeout, account)
    if status == 413 and size > SHRINK_REQUEST_BYTES:
        payload, _ = bounded_payload(payload, SHRINK_REQUEST_BYTES)
        return _post(base, payload, timeout, account)
    return status, body


def _post(
    base: str,
    payload: dict[str, Any],
    timeout: float,
    account: str | None,
) -> tuple[int, dict]:
    url = f"{base.rstrip('/')}/api/sessions"
    headers = {"Content-Type": "application/json", "Accept": "application/json"}
    headers.update(cadri_auth.auth_headers(base, REFRESH_TIMEOUT_SECONDS, account=account))
    request = urllib.request.Request(
        url,
        data=json.dumps(payload, ensure_ascii=False).encode("utf-8"),
        headers=headers,
        method="POST",
    )
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            body = response.read()
            try:
                parsed = json.loads(body or b"{}")
            except json.JSONDecodeError:
                parsed = {}
            return response.status, parsed if isinstance(parsed, dict) else {}
    except urllib.error.HTTPError as exc:
        try:
            parsed = json.loads(exc.read() or b"{}")
        except (OSError, json.JSONDecodeError):
            parsed = {}
        return exc.code, parsed if isinstance(parsed, dict) else {}
