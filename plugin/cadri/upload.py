"""POST sessions to a Cadri server.

Secret values are removed from the transcript before it is sent. The local
transcript file is left as the harness wrote it.
"""

from __future__ import annotations

import json
import sys
import urllib.error
import urllib.request
from typing import Any

from . import auth as cadri_auth
from . import secrets

REFRESH_TIMEOUT_SECONDS = 5
UPLOAD_TIMEOUT_SECONDS = 30
# Leave room below the engine's 32 MiB body limit for JSON framing and proxies.
MAX_REQUEST_BYTES = 24 * 1024 * 1024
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


def bounded_payload(payload: dict[str, Any]) -> tuple[dict[str, Any], int]:
    """Redact then bound the encoded request, preserving a useful transcript prefix and suffix."""
    safe = without_secrets(payload)
    content = safe.get("content")
    encoded = json.dumps(safe, ensure_ascii=False).encode("utf-8")
    if len(encoded) <= MAX_REQUEST_BYTES or not isinstance(content, str):
        return safe, len(encoded)

    # JSON escaping can expand arbitrary text. Binary search on character boundaries
    # measures the actual encoded request, not an unreliable estimate of raw text size.
    marker = TRUNCATION_MARKER
    # A bounded number of measurements avoids quadratic work on huge transcripts.
    low, high = 0, len(content)
    best: dict[str, Any] | None = None
    for _ in range(12):
        keep = (low + high) // 2
        left = (keep + 1) // 2
        right = keep // 2
        shortened = content[:left] + marker + (content[-right:] if right else "")
        candidate = {**safe, "content": shortened}
        size = len(json.dumps(candidate, ensure_ascii=False).encode("utf-8"))
        if size <= MAX_REQUEST_BYTES:
            best = candidate
            low = keep + 1
        else:
            high = keep - 1
    # Refine downward if the final interval was larger than one character.
    if best is not None:
        low = (len(best["content"]) - len(marker))
        for keep in range(min(high, low + 64), low, -1):
            left, right = (keep + 1) // 2, keep // 2
            candidate = {**safe, "content": content[:left] + marker + (content[-right:] if right else "")}
            if len(json.dumps(candidate, ensure_ascii=False).encode("utf-8")) <= MAX_REQUEST_BYTES:
                best = candidate
                break
    if best is None:
        # Metadata alone exceeded the cap. Keep a minimal, valid request body.
        best = {key: value for key, value in safe.items() if key != "content"}
        best["content"] = marker.strip()
    print("cadri: session transcript was truncated to fit the upload limit", file=sys.stderr)
    return best, len(json.dumps(best, ensure_ascii=False).encode("utf-8"))


def post_session(
    base: str,
    payload: dict[str, Any],
    timeout: float = UPLOAD_TIMEOUT_SECONDS,
    account: str | None = None,
) -> tuple[int, dict]:
    payload, _ = bounded_payload(payload)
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
