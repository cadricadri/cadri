"""The plugin release the running code came from.

A GitHub release stamps `VERSION` with its tag (`0.3.0`). That file is the
installed release, which is the identifier sent to the engine. A source
checkout has no stamp and reports `source`.
"""

from __future__ import annotations

import os
import re
from pathlib import Path

HEADER = "X-Cadri-Plugin-Version"
_ROOT = Path(__file__).resolve().parents[1]
_TOKEN = re.compile(r"^[A-Za-z0-9._-]{1,32}$")


def current() -> str:
    """`VERSION`, or `source` when this tree was not cut from a release."""
    try:
        text = (_ROOT / "VERSION").read_text(encoding="utf-8").strip()
    except OSError:
        return "source"
    return text or "source"


def header_value(text: str) -> str:
    """A release tag such as `0.3.0`, or `source` when the text cannot be a header."""
    return text if _TOKEN.fullmatch(text) else "source"


def reported() -> str:
    """Header value for the release this process is running."""
    return header_value(current())


def headers() -> dict[str, str]:
    # Journey and smoke runs set CADRI_SYNTHETIC=1 so their failures skip the real-user alerts.
    if os.environ.get("CADRI_SYNTHETIC") == "1":
        return {HEADER: reported(), "X-Cadri-Synthetic": "1"}
    return {HEADER: reported()}


def note(message: str) -> str:
    """Prefix a log line with the release the running code came from."""
    return f"plugin={reported()} {message}"
