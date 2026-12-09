"""Turn digests: what happened in a turn, kept until a memory keeper reflects on it.

Stop saves one per turn. The next prompt adds the user's reply to it — the best evidence
of what was worth remembering — and asks whether it is time to wake the keeper.

`gate` only decides *when* to wake the keeper. *What* to remember is not decided here:
the cadri-memory-keeper subagent reads the digest and follows
`skills/cadri-memory/references/maintain.md`. Often the answer is nothing.

Strong signals (a plan, a canvas, a clear correction, or a memory edit already made)
wake the keeper on the next prompt. Weaker ones (a durable preference or decision, or a
discovery where a command failed and then succeeded) collect until a few of them are
ready, compaction asks to flush, or another session's digests go idle. A turn that is
only an operational exchange is released without a keeper. Explicit "remember" /
"forget" language is a separate path: the main agent edits and pushes with `--human`.

    Digests from sessions that ended without another prompt are picked up by the next
    session's first gate. Nothing here leaves the machine.
"""

from __future__ import annotations

import json
import os
import re
import shutil
import time
from dataclasses import dataclass, field
from pathlib import Path

from ..secrets import redact
from ..state import read_json, safe_part, state_dir, write_json, write_text

PROMPT_CHARS = 2000
REPLY_HEAD = 1200
REPLY_TAIL = 1800
REACTION_CHARS = 1500
ORPHAN_IDLE_SECONDS = 30 * 60
CLAIM_SECONDS = 30 * 60
KEEP_SECONDS = 7 * 24 * 60 * 60
MAX_CLAIM = 8
# Weaker signals wait until this many ready turns pile up, unless compaction or an
# orphan session asks to flush sooner.
BATCH_WEAK = 3

# Cheap hints for the *main agent* when the user explicitly asks to remember/forget.
# They do not decide what the keeper writes into memory.
REMEMBER = re.compile(
    r"\b(remember|don'?t forget|forget that|note that|keep in mind|make a note|save this|write this down)\b",
    re.IGNORECASE,
)

# Clear corrections in the user's *next* message. Ordinary words like "no" or "should"
# anywhere in a sentence do not count; most matches are at the start of the message.
CORRECTION = re.compile(
    r"(?:"
    r"^\s*(?:no|nope|nah)\b"
    r"|^\s*(?:actually|instead)\b"
    r"|\bthat(?:'s| is| was) (?:not|wrong|incorrect)\b"
    r"|\b(?:you are|you're) wrong\b"
    r"|\bi meant\b"
    r"|\bnot what i\b"
    r"|\b(?:please )?(?:revert|undo)\b"
    r"|\bdon'?t use\b"
    r"|\bdo not use\b"
    r")",
    re.IGNORECASE | re.MULTILINE,
)

# Durable preferences and decisions in either the prompt or the reaction.
DECISION = re.compile(
    r"(?:"
    r"\bfrom now on\b"
    r"|\bgoing forward\b"
    r"|\bwe (?:decided|should always|should never)\b"
    r"|\blet'?s go with\b"
    r"|\bi (?:prefer|always|never)\b"
    r"|\balways\b.+\b(?:use|do|prefer|run)\b"
    r"|\bnever\b.+\b(?:use|do|run)\b"
    r")",
    re.IGNORECASE,
)

STRONG = frozenset({"plan", "canvas", "correction", "memory_edit"})
WEAK = frozenset({"decision", "discovery"})


@dataclass
class Claim:
    directory: Path
    file: Path
    turns: int
    reasons: list[str] = field(default_factory=list)


def root() -> Path:
    return state_dir() / "digests"


def pending_dir() -> Path:
    return root() / "pending"


def claimed_dir() -> Path:
    return root() / "claimed"


_DOCUMENT_SKIP = {"path", "source", "slug", "file", "id", "hash"}


def _scrub_document(item: dict) -> dict:
    """Drop credential values from a plan or canvas before it is kept for the keeper."""
    return {
        key: redact(value) if isinstance(value, str) and key not in _DOCUMENT_SKIP else value
        for key, value in item.items()
    }


def signals(text: str | None) -> set[str]:
    """Hints that the *main agent* should edit memory this turn (not the keeper gate)."""
    if not text:
        return set()
    return {"remember"} if REMEMBER.search(text) else set()


def clip(text: str | None, limit: int) -> str:
    text = redact(text or "").strip()
    return text if len(text) <= limit else text[:limit].rstrip() + " …"


def clip_reply(text: str | None) -> str:
    text = redact(text or "").strip()
    if len(text) <= REPLY_HEAD + REPLY_TAIL:
        return text
    return f"{text[:REPLY_HEAD].rstrip()}\n…\n{text[-REPLY_TAIL:].lstrip()}"


def save(
    harness: str,
    session: str,
    prompt: str | None,
    reply: str | None,
    edit_count: int,
    memory_edits: list[str],
    plans: list[dict] | None = None,
    canvases: list[dict] | None = None,
    discovery: dict | None = None,
) -> Path | None:
    plans = [_scrub_document(plan) for plan in (plans or []) if plan.get("body")]
    canvases = [_scrub_document(canvas) for canvas in (canvases or []) if canvas.get("body")]
    if not (prompt or reply or plans or canvases):
        return None
    now = time.time()
    path = pending_dir() / f"{time.time_ns()}-{safe_part(harness)}-{safe_part(session)}.json"
    write_json(
        path,
        {
            "harness": harness,
            "session": session,
            "at": now,
            "prompt": clip(prompt, PROMPT_CHARS),
            "reply": clip_reply(reply),
            "reply_chars": len(reply or ""),
            "edit_count": edit_count,
            "memory_edits": memory_edits,
            "reaction": None,
            **({"plans": plans} if plans else {}),
            **({"canvases": canvases} if canvases else {}),
            **({"discovery": discovery} if discovery else {}),
        },
    )
    return path


def pending() -> list[tuple[Path, dict]]:
    found = []
    cutoff = time.time() - KEEP_SECONDS
    try:
        entries = sorted(pending_dir().glob("*.json"))
    except OSError:
        return []
    for path in entries:
        data = read_json(path)
        if not data or float(data.get("at") or 0) < cutoff:
            path.unlink(missing_ok=True)
            continue
        found.append((path, data))
    return found


def add_reaction(session: str, prompt: str) -> dict | None:
    """Attach the user's next message to this session's latest digest that has none."""
    for path, data in reversed(pending()):
        if data.get("session") != session:
            continue
        if data.get("reaction") is not None:
            return None
        data["reaction"] = clip(prompt, REACTION_CHARS)
        if data.get("plans"):
            # The person may have edited the plan file before this reply.
            from ..plans import absorb_files

            data["plans"] = [
                _scrub_document(plan) for plan in absorb_files(data["plans"], data.get("harness"), data.get("session"))
            ]
        if data.get("canvases"):
            from ..canvases import absorb_files as absorb_canvases

            data["canvases"] = [
                _scrub_document(canvas) for canvas in absorb_canvases(data["canvases"], data.get("harness"), data.get("session"))
            ]
        write_json(path, data)
        return data
    return None


def release_stale(now: float) -> None:
    try:
        claims = list(claimed_dir().iterdir())
    except OSError:
        return
    for claim in claims:
        try:
            if now - claim.stat().st_mtime < CLAIM_SECONDS:
                continue
        except OSError:
            continue
        for path in claim.glob("*.json"):
            try:
                os.replace(path, pending_dir() / path.name)
            except OSError:
                pass
        shutil.rmtree(claim, ignore_errors=True)


def triggers(data: dict) -> set[str]:
    """Why a turn might be worth a keeper. Empty means release it."""
    found: set[str] = set()
    if data.get("memory_edits"):
        found.add("memory_edit")
    if data.get("plans"):
        found.add("plan")
    if data.get("canvases"):
        found.add("canvas")
    if data.get("discovery"):
        found.add("discovery")
    reaction = data.get("reaction") or ""
    if CORRECTION.search(reaction):
        found.add("correction")
    user = f"{data.get('prompt') or ''}\n{reaction}"
    if DECISION.search(user):
        found.add("decision")
    return found


def release_unreviewed(items: list[tuple[Path, dict]]) -> None:
    """Drop a turn the keeper will not see. Same end state as an empty reflection."""
    for path, _data in items:
        path.unlink(missing_ok=True)


def _flush_path(session: str) -> Path:
    return pending_dir() / f".flush-{safe_part(session)}"


def request_flush(session: str) -> None:
    """Ask the next gate for this session to claim any weaker turns it has."""
    pending_dir().mkdir(parents=True, exist_ok=True)
    write_json(_flush_path(session), {"at": time.time()})


def take_flush(session: str) -> bool:
    path = _flush_path(session)
    if not path.exists():
        return False
    path.unlink(missing_ok=True)
    return True


def log_gate(event: dict) -> None:
    """Append one gate decision. Used to tune wake rate per trigger later."""
    path = root() / "gate.jsonl"
    path.parent.mkdir(parents=True, exist_ok=True)
    line = json.dumps({"at": time.time(), **event}, ensure_ascii=False)
    try:
        with path.open("a", encoding="utf-8") as handle:
            handle.write(line + "\n")
    except OSError:
        pass


def gate(session: str, now: float | None = None, books: dict[str, Path] | None = None) -> Claim | None:
    """Wake the keeper when ready turns clear the bar.

    This is not a classifier of what belongs in memory. The keeper reads the claimed
    digest and applies `references/maintain.md`; most turns it does see change nothing.

    Ready means: this session has at least one digest whose next user message is
    attached, or digests from another session have been idle long enough that no
    further reply is coming. Strong triggers claim immediately. Weaker ones wait
    for a few turns, a compaction flush, or those idle orphans.
    """
    now = time.time() if now is None else now
    release_stale(now)
    flush = take_flush(session)
    waiting = pending()
    mine = [(path, data) for path, data in waiting if data.get("session") == session]
    orphans = [
        (path, data)
        for path, data in waiting
        if data.get("session") != session and now - float(data.get("at") or 0) >= ORPHAN_IDLE_SECONDS
    ]
    ready = [(path, data) for path, data in mine if data.get("reaction") is not None]
    ready_paths = {path for path, _data in ready}
    review: list[tuple[Path, dict, set[str]]] = []
    skip: list[tuple[Path, dict]] = []
    for path, data in ready + orphans:
        found = triggers(data)
        if found:
            review.append((path, data, found))
        else:
            skip.append((path, data))
    release_unreviewed(skip)
    if skip:
        log_gate(
            {
                "session": session,
                "action": "release",
                "released": len(skip),
                "triggers": [],
            }
        )
    if not review:
        return None

    all_triggers = set().union(*(found for _path, _data, found in review))
    weak_only = all_triggers <= WEAK
    strong = bool(all_triggers & STRONG)
    # Orphans are a session boundary: flush whatever is still worth reviewing.
    has_orphan = any(path not in ready_paths for path, _data, _found in review)
    if weak_only and not strong and not flush and not has_orphan and len(review) < BATCH_WEAK:
        log_gate(
            {
                "session": session,
                "action": "batch_wait",
                "pending": len(review),
                "need": BATCH_WEAK,
                "triggers": sorted(all_triggers),
            }
        )
        return None

    reasons: list[str] = []
    if strong:
        reasons.append("a strong signal is ready for the keeper")
    elif flush:
        reasons.append("compaction asked to flush pending turns")
    elif has_orphan:
        reasons.append("turns from an earlier session were never reflected on")
    else:
        reasons.append(f"{len(review)} weaker turns are ready for the keeper")

    directory = claimed_dir() / f"{time.time_ns()}-{safe_part(session)}"
    directory.mkdir(parents=True, exist_ok=True)
    taken: list[dict] = []
    claimed_triggers: list[str] = []
    for path, data, found in review[:MAX_CLAIM]:
        try:
            os.replace(path, directory / path.name)
        except OSError:
            continue
        taken.append(data)
        claimed_triggers.extend(sorted(found))
    if not taken:
        shutil.rmtree(directory, ignore_errors=True)
        return None
    file = directory / "reflect.md"
    write_text(file, render(taken, books or {}))
    log_gate(
        {
            "session": session,
            "action": "claim",
            "turns": len(taken),
            "triggers": claimed_triggers,
            "reasons": reasons,
            "digest": str(file),
        }
    )
    return Claim(directory, file, len(taken), reasons)


def render(turns: list[dict], books: dict[str, Path] | None = None) -> str:
    parts = [
        "# Turns to reflect on",
        "",
        "Each section is one agent turn: what the user asked, how the agent replied,",
        "and the user's next message when there was one.",
        "",
        "Decide what is worth keeping using the Cadri maintain rules (corrections, preferences,",
        "decisions, durable discoveries). Most turns change nothing — that is a fine outcome.",
        "Do not treat this file as a checklist of facts to copy in.",
    ]
    if any(turn.get("plans") for turn in turns):
        parts += [
            "",
            "A **Plan** is a design the agent wrote for the user to accept. It is the",
            "substance of that turn. The user's next message says whether they accepted",
            "it, revised it, or dropped it. Follow the maintain rules for plans.",
        ]
    if any(turn.get("canvases") for turn in turns):
        parts += [
            "",
            "A **Canvas** is a note the agent wrote beside the chat. The text below is",
            "the readable copy, including edits the user made on the canvas itself.",
            "Follow the maintain rules for canvases.",
        ]
    if books:
        parts += ["", "Memory books:", ""]
        parts += [f"- {label}: {path}" for label, path in books.items()]
    for number, data in enumerate(sorted(turns, key=lambda item: item.get("at") or 0), start=1):
        when = time.strftime("%Y-%m-%d %H:%M", time.localtime(float(data.get("at") or 0)))
        parts += ["", f"## Turn {number} — {data.get('harness')} session {data.get('session')} at {when}", ""]
        parts += ["**User asked:**", "", redact(data.get("prompt") or "") or "(not captured)", ""]
        parts += ["**Agent replied:**", "", redact(data.get("reply") or "") or "(not captured)", ""]
        for plan in data.get("plans") or []:
            plan = _scrub_document(plan)
            parts += ["", f"**Plan: {plan.get('title') or 'Plan'}**", ""]
            if plan.get("overview"):
                parts += [plan["overview"], ""]
            parts += [plan.get("body") or "", ""]
        for canvas in data.get("canvases") or []:
            canvas = _scrub_document(canvas)
            parts += ["", f"**Canvas: {canvas.get('title') or 'Canvas'}**", ""]
            parts += [canvas.get("body") or "", ""]
        if data.get("memory_edits"):
            parts += ["**Memory files the agent already edited:** " + ", ".join(data["memory_edits"]), ""]
        if data.get("edit_count"):
            parts += [f"**Files edited during the turn:** {data['edit_count']}", ""]
        if data.get("discovery"):
            found = data["discovery"]
            parts += [
                "**Discovery:** a command failed, then later succeeded.",
                "",
                f"- failed: `{found.get('command') or ''}`",
                f"- error: {found.get('error') or ''}",
                f"- later succeeded as: `{found.get('fixed_by') or ''}`",
                "",
            ]
        reaction = redact(data.get("reaction") or "")
        parts += ["**User's next message:**", "", reaction if reaction else "(none; the session ended or moved on)"]
    return "\n".join(parts) + "\n"


def finish(path: str | Path) -> bool:
    """Delete a claim once its keeper is done. Accepts the claim directory or its reflect.md."""
    target = Path(path).expanduser()
    directory = target.parent if target.name == "reflect.md" else target
    try:
        directory.resolve().relative_to(claimed_dir().resolve())
    except (ValueError, OSError):
        return False
    if not directory.is_dir():
        return False
    log_gate({"action": "finish", "digest": str(directory)})
    shutil.rmtree(directory, ignore_errors=True)
    return True
