"""Codex sessions under ~/.codex/sessions/YYYY/MM/DD/rollout-<timestamp>-<id>.jsonl[.zst]."""

from __future__ import annotations

import re
from pathlib import Path

from ..files import read_utf8
from .types import SessionRef

SESSION_ID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$", re.IGNORECASE)
ROLL_SUFFIXES = (".jsonl.zst", ".jsonl")


def thread_id(path: Path) -> str:
    """The session id Codex hooks report, which is the UUID that ends the rollout file name."""
    name = path.name
    for suffix in ROLL_SUFFIXES:
        if name.endswith(suffix):
            name = name[: -len(suffix)]
            break
    else:
        name = path.stem
    match = SESSION_ID.search(name)
    return match.group(0) if match else name


def read_rollout(path: Path) -> str:
    """Plain JSONL text for a Codex rollout, decompressing `.jsonl.zst` when needed."""
    return read_utf8(path)


def _prefer(path: Path, other: Path) -> bool:
    """Prefer plain `.jsonl` over `.zst`; otherwise the newer mtime."""
    left_zst = path.name.endswith(".zst")
    right_zst = other.name.endswith(".zst")
    if left_zst != right_zst:
        return not left_zst
    try:
        return path.stat().st_mtime >= other.stat().st_mtime
    except OSError:
        return False


def list_sessions(home: Path, limit: int | None = None) -> list[SessionRef]:
    root = home / ".codex" / "sessions"
    if not root.is_dir():
        return []
    by_id: dict[str, SessionRef] = {}
    for path in (*root.rglob("*.jsonl"), *root.rglob("*.jsonl.zst")):
        if not path.is_file():
            continue
        try:
            updated = path.stat().st_mtime
        except OSError:
            continue
        tid = thread_id(path)
        ref = SessionRef(harness="codex", thread_id=tid, path=path, updated_at=updated)
        existing = by_id.get(tid)
        if existing is None or _prefer(path, existing.path):
            by_id[tid] = ref
    refs = sorted(by_id.values(), key=lambda item: item.updated_at, reverse=True)
    if limit is not None:
        return refs[:limit]
    return refs
