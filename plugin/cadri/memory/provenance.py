"""Dates and source sessions from git, so memory files stay free of inline metadata.

Agents read memory with grep and Read and rarely run blame themselves. Cadri fills
that in when it prints a search hit or the session-start tree: the last-change date
from git, and the session that wrote the line from `Cadri-Session-Id` or `Sources:`.
"""

from __future__ import annotations

import re
import time
from dataclasses import dataclass

from .books import Book, git

HARNESSES = ("claude_code", "cursor", "codex", "opencode")
SESSION_TRAILER = "Cadri-Session-Id:"
SESSION_ID = re.compile(r"^[A-Za-z0-9._:-]{1,128}$")
BLAME_TIMEOUT = 5.0


@dataclass(frozen=True)
class LineInfo:
    """When a line last changed, and the session that wrote that change when known."""

    date: str
    source: str | None


def _valid(session: str) -> bool:
    return bool(SESSION_ID.fullmatch(session))


def _normalize(message: str) -> str:
    return message.replace("\\r\\n", "\n").replace("\\n", "\n")


def source_from_message(message: str) -> str | None:
    """Prefer `Sources: harness:id`; else the `Cadri-Session-Id` trailer."""
    text = _normalize(message)
    for line in text.splitlines():
        trimmed = line.strip()
        index = trimmed.find("Sources:")
        if index < 0:
            continue
        rest = trimmed[index + len("Sources:") :]
        for token in re.split(r"[,\s]+", rest):
            if not token:
                continue
            for harness in HARNESSES:
                prefix = f"{harness}:"
                if token.startswith(prefix):
                    session = token[len(prefix) :]
                    if _valid(session):
                        return f"{harness}:{session}"
    for line in reversed(text.splitlines()):
        if line.startswith(SESSION_TRAILER):
            session = line[len(SESSION_TRAILER) :].strip()
            if _valid(session):
                return session
            return None
    return None


def _day(epoch: int) -> str:
    return time.strftime("%Y-%m-%d", time.localtime(epoch))


def annotate(info: LineInfo | None) -> str:
    """`(2026-11-13, cursor:7a9e)` or `(2026-11-13)`, empty when git has nothing."""
    if info is None:
        return ""
    if info.source:
        return f"({info.date}, {info.source})"
    return f"({info.date})"


def line_info(book: Book, relative: str, line: int, messages: dict[str, str] | None = None) -> LineInfo | None:
    """Blame one line. `messages` caches commit bodies by sha within one search render."""
    if line < 1 or not relative or not book.path.is_dir():
        return None
    try:
        blamed = git(
            book,
            "blame",
            f"-L{line},{line}",
            "--line-porcelain",
            "--",
            relative,
            check=False,
            timeout=BLAME_TIMEOUT,
        )
    except Exception:  # noqa: BLE001 — missing git or an empty book must not break search
        return None
    if blamed.returncode != 0 or not blamed.stdout.strip():
        return None
    sha = ""
    author_time: int | None = None
    for row in blamed.stdout.splitlines():
        if not sha and len(row) >= 40 and " " in row and row[0] != "\t":
            maybe = row.split(" ", 1)[0]
            if len(maybe) >= 40 and all(ch in "0123456789abcdef" for ch in maybe[:40]):
                sha = maybe
                continue
        if row.startswith("author-time "):
            try:
                author_time = int(row.split(" ", 1)[1])
            except ValueError:
                pass
    if not sha or author_time is None:
        return None
    cache = messages if messages is not None else {}
    if sha not in cache:
        try:
            shown = git(book, "show", "-s", "--format=%B", sha, check=False, timeout=BLAME_TIMEOUT)
            cache[sha] = shown.stdout if shown.returncode == 0 else ""
        except Exception:  # noqa: BLE001
            cache[sha] = ""
    return LineInfo(_day(author_time), source_from_message(cache[sha]))


def file_dates(book: Book, paths: list[str]) -> dict[str, str]:
    """Last-change day for each path, newest commit first. Missing paths are omitted."""
    if not paths or not book.path.is_dir():
        return {}
    try:
        logged = git(
            book,
            "log",
            "--pretty=format:%ct",
            "--name-only",
            "--diff-filter=ACMR",
            "--",
            *paths,
            check=False,
            timeout=BLAME_TIMEOUT,
        )
    except Exception:  # noqa: BLE001
        return {}
    if logged.returncode != 0 or not logged.stdout.strip():
        return {}
    found: dict[str, str] = {}
    pending: int | None = None
    wanted = set(paths)
    for row in logged.stdout.splitlines():
        row = row.strip()
        if not row:
            continue
        if row.isdigit():
            pending = int(row)
            continue
        if pending is None or row not in wanted or row in found:
            continue
        found[row] = _day(pending)
        if len(found) == len(wanted):
            break
    return found
