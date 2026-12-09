"""Dates and source sessions from git, so memory files stay free of inline metadata.

Agents read memory with grep and Read and rarely run blame themselves. Cadri fills
that in when it prints a search hit or the session-start tree: the last-change date
from git, and the session that wrote the line from `Cadri-Session-Id` or `Sources:`.

Search hits often touch several files. Spawning one `git blame` per line was the cost
(~15 ms each on macOS). A render batches lines per file, blames those files in
parallel, then loads every commit message in one `git log --no-walk`.
"""

from __future__ import annotations

import re
import time
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass

from .books import Book, git

HARNESSES = ("claude_code", "cursor", "codex", "opencode")
SESSION_TRAILER = "Cadri-Session-Id:"
SESSION_ID = re.compile(r"^[A-Za-z0-9._:-]{1,128}$")
BLAME_TIMEOUT = 5.0
# Enough to overlap one blame per search hit without flooding the machine.
BLAME_WORKERS = 8
_SHA = re.compile(r"^[0-9a-f]{40}")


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


def _parse_blame(porcelain: str, wanted: set[int]) -> dict[int, tuple[str, int]]:
    """Map final line number → (sha, author-time) for the lines we asked about."""
    found: dict[int, tuple[str, int]] = {}
    sha = ""
    result_line: int | None = None
    author_time: int | None = None
    for row in porcelain.splitlines():
        if row.startswith("\t"):
            if sha and result_line is not None and author_time is not None and result_line in wanted:
                found[result_line] = (sha, author_time)
            sha = ""
            result_line = None
            author_time = None
            continue
        if _SHA.match(row):
            parts = row.split()
            if len(parts) >= 3:
                sha = parts[0]
                try:
                    result_line = int(parts[2])
                except ValueError:
                    result_line = None
            continue
        if row.startswith("author-time "):
            try:
                author_time = int(row.split(" ", 1)[1])
            except ValueError:
                author_time = None
    return found


def _blame_file(book: Book, relative: str, lines: set[int]) -> dict[int, tuple[str, int]]:
    if not lines:
        return {}
    ranges = [f"-L{line},{line}" for line in sorted(lines)]
    try:
        blamed = git(
            book,
            "blame",
            *ranges,
            "--line-porcelain",
            "--",
            relative,
            check=False,
            timeout=BLAME_TIMEOUT,
        )
    except Exception:  # noqa: BLE001
        return {}
    if blamed.returncode != 0 or not blamed.stdout.strip():
        return {}
    return _parse_blame(blamed.stdout, lines)


def _commit_messages(book: Book, shas: list[str]) -> dict[str, str]:
    """One process for every commit body. Missing shas are omitted."""
    if not shas:
        return {}
    try:
        logged = git(
            book,
            "log",
            "--no-walk",
            "--pretty=format:%H%x1e%B%x1e",
            *shas,
            check=False,
            timeout=BLAME_TIMEOUT,
        )
    except Exception:  # noqa: BLE001
        return {}
    if logged.returncode != 0 or not logged.stdout:
        return {}
    found: dict[str, str] = {}
    parts = logged.stdout.split("\x1e")
    index = 0
    while index + 1 < len(parts):
        sha = parts[index].strip()
        body = parts[index + 1]
        index += 2
        if _SHA.match(sha):
            found[sha] = body
    return found


def line_infos(
    book: Book,
    locations: list[tuple[str, int]],
    messages: dict[str, str] | None = None,
) -> dict[tuple[str, int], LineInfo]:
    """Blame many lines at once: one git per file (in parallel), then one log for messages."""
    if not locations or not book.path.is_dir():
        return {}
    by_file: dict[str, set[int]] = {}
    for relative, line in locations:
        if relative and line >= 1:
            by_file.setdefault(relative, set()).add(line)
    if not by_file:
        return {}

    blamed: dict[str, dict[int, tuple[str, int]]] = {}
    workers = min(BLAME_WORKERS, len(by_file))
    if workers == 1:
        relative, lines = next(iter(by_file.items()))
        blamed[relative] = _blame_file(book, relative, lines)
    else:
        with ThreadPoolExecutor(max_workers=workers) as pool:
            futures = {
                pool.submit(_blame_file, book, relative, lines): relative
                for relative, lines in by_file.items()
            }
            for future, relative in futures.items():
                try:
                    blamed[relative] = future.result()
                except Exception:  # noqa: BLE001
                    blamed[relative] = {}

    shas = sorted({sha for lines in blamed.values() for sha, _time in lines.values()})
    cache = messages if messages is not None else {}
    missing = [sha for sha in shas if sha not in cache]
    if missing:
        cache.update(_commit_messages(book, missing))

    out: dict[tuple[str, int], LineInfo] = {}
    for relative, lines in blamed.items():
        for line, (sha, author_time) in lines.items():
            out[(relative, line)] = LineInfo(_day(author_time), source_from_message(cache.get(sha, "")))
    return out


def line_info(book: Book, relative: str, line: int, messages: dict[str, str] | None = None) -> LineInfo | None:
    """Blame one line. Prefer `line_infos` when annotating a search result set."""
    return line_infos(book, [(relative, line)], messages).get((relative, line))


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
