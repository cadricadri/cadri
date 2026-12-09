"""Find a discovery in one turn's transcript: a command that failed, then later succeeded.

Stop already reads the transcript for plans. The same text can show that the agent
struggled and learned something. Cursor's agent transcripts omit tool results, so a
Cursor turn usually has no discovery; Claude Code and Codex do.
"""

from __future__ import annotations

import json
import re
from typing import Any

# Leading env assignments and `cd … &&` / `cd … ;` are stripped before the key is taken.
_PREFIX = re.compile(
    r"^(?:(?:export\s+)?[A-Za-z_][\w]*=\S+\s+|cd\s+\S+\s*(?:&&|;)\s*)+"
)


def command_key(command: str) -> str:
    """The first one or two non-flag words, after a leading `cd` or env prefix."""
    text = _PREFIX.sub("", (command or "").strip())
    words: list[str] = []
    for word in re.split(r"\s+", text):
        if not word or word.startswith("-"):
            continue
        words.append(word.lower())
        if len(words) == 2:
            break
    return " ".join(words)


def _command_from_payload(value: Any) -> str | None:
    if isinstance(value, str) and value.strip():
        try:
            value = json.loads(value)
        except json.JSONDecodeError:
            return value.strip()
    if isinstance(value, dict):
        command = value.get("command")
        if isinstance(command, list):
            return " ".join(str(part) for part in command)
        if isinstance(command, str) and command.strip():
            return command.strip()
    return None


def _failed_output(text: str) -> bool:
    lower = text.lower()
    if re.search(r"\bexit(?:\s+code)?\s*[:=]?\s*[1-9]\d*\b", lower):
        return True
    if re.search(r"\b(failed|error|traceback|panic)\b", lower) and not re.search(
        r"\b0 failed\b|\bno error\b", lower
    ):
        return True
    return False


def _first_error_line(text: str) -> str:
    for line in text.splitlines():
        line = line.strip()
        if line:
            return line[:240]
    return text.strip()[:240]


def _claude_events(lines: list[dict]) -> list[tuple[str, str, bool, str]]:
    """`(tool_id_or_key, command, failed, detail)` for Bash/Shell in Claude Code JSONL."""
    commands: dict[str, str] = {}
    events: list[tuple[str, str, bool, str]] = []
    for row in lines:
        if row.get("isSidechain"):
            continue
        message = row.get("message") if isinstance(row.get("message"), dict) else {}
        content = message.get("content")
        if row.get("type") == "assistant" and isinstance(content, list):
            for block in content:
                if not isinstance(block, dict) or block.get("type") != "tool_use":
                    continue
                name = str(block.get("name") or "")
                if name not in {"Bash", "Shell", "bash", "shell"}:
                    continue
                command = _command_from_payload(block.get("input"))
                tool_id = str(block.get("id") or "")
                if command and tool_id:
                    commands[tool_id] = command
            continue
        if row.get("type") == "user" and isinstance(content, list):
            for block in content:
                if not isinstance(block, dict) or block.get("type") != "tool_result":
                    continue
                tool_id = str(block.get("tool_use_id") or "")
                command = commands.get(tool_id)
                if not command:
                    continue
                detail = block.get("content")
                text = detail if isinstance(detail, str) else json.dumps(detail)
                failed = bool(block.get("is_error")) or _failed_output(text)
                events.append((tool_id, command, failed, text))
    return events


def _codex_events(lines: list[dict]) -> list[tuple[str, str, bool, str]]:
    commands: dict[str, str] = {}
    events: list[tuple[str, str, bool, str]] = []
    for row in lines:
        payload = row.get("payload") if isinstance(row.get("payload"), dict) else row
        kind = payload.get("type") or row.get("type")
        if kind in {"function_call", "CommandExecution"}:
            name = str(payload.get("name") or payload.get("tool") or "")
            if name and name.lower() not in {"shell", "bash", "local_shell", "commandexecution"}:
                if kind != "CommandExecution":
                    continue
            command = _command_from_payload(payload.get("arguments") or payload.get("input") or payload)
            call_id = str(payload.get("call_id") or payload.get("id") or "")
            if command and call_id:
                commands[call_id] = command
            status = str(payload.get("status") or "").lower()
            if status in {"failed", "errored", "error"} and command:
                detail = str(payload.get("aggregated_output") or payload.get("output") or status)
                events.append((call_id or command, command, True, detail))
            elif status in {"completed", "success"} and command:
                exit_code = payload.get("exit_code")
                failed = isinstance(exit_code, int) and exit_code != 0
                detail = str(payload.get("aggregated_output") or payload.get("output") or "")
                events.append((call_id or command, command, failed, detail))
            continue
        if kind == "function_call_output":
            call_id = str(payload.get("call_id") or "")
            command = commands.get(call_id)
            if not command:
                continue
            detail = str(payload.get("output") or "")
            events.append((call_id, command, _failed_output(detail), detail))
    return events


def _after_last_prompt(lines: list[dict]) -> list[dict]:
    """Keep only the events after the last real user prompt (this turn)."""
    last = 0
    for index, row in enumerate(lines):
        message = row.get("message") if isinstance(row.get("message"), dict) else {}
        content = message.get("content")
        if row.get("type") == "user" and isinstance(content, str) and content.strip():
            if content.strip().startswith("<command-name>"):
                continue
            last = index + 1
            continue
        payload = row.get("payload") if isinstance(row.get("payload"), dict) else None
        if payload and payload.get("type") == "message" and payload.get("role") == "user":
            text = payload.get("content")
            if isinstance(text, str) and text.strip():
                last = index + 1
            elif isinstance(text, list):
                for block in text:
                    if isinstance(block, dict) and block.get("type") == "input_text" and block.get("text"):
                        last = index + 1
                        break
    return lines[last:]


def find(transcript: str) -> dict | None:
    """A short record when a command failed earlier in the turn and later succeeded."""
    lines: list[dict] = []
    for raw in (transcript or "").splitlines():
        raw = raw.strip()
        if not raw.startswith("{"):
            continue
        try:
            row = json.loads(raw)
        except json.JSONDecodeError:
            continue
        if isinstance(row, dict):
            lines.append(row)
    if not lines:
        return None
    turn = _after_last_prompt(lines)
    events = _claude_events(turn) or _codex_events(turn)
    failed: dict[str, tuple[str, str]] = {}
    for _id, command, is_failed, detail in events:
        key = command_key(command)
        if not key:
            continue
        if is_failed:
            failed.setdefault(key, (command, _first_error_line(detail)))
            continue
        if key in failed:
            earlier, error = failed[key]
            return {
                "command": earlier,
                "error": error,
                "fixed_by": command,
            }
    return None
