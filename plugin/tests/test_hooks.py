"""Each harness's hooks end to end: what the agent sees, what Cadri records, and crash safety."""

from __future__ import annotations

import io
import json
import os
import subprocess
import sys
import time
import unittest
from pathlib import Path
from contextlib import redirect_stdout
from unittest import mock

from support import PLUGIN, BooksTestCase

from cadri import auth, capture, mcp, plans
from cadri.hooks import adapters, core, run
from cadri.version import reported as plugin_release
from cadri.hooks.adapters.codex import patch_paths
from cadri.memory import digests, edits, sync
from cadri.state import Session


class HookTestCase(BooksTestCase):
    seed_team = {
        "MEMORY.md": "# Team memory\n\nDeploys happen on Tuesdays.\n",
        "components/MEMORY.md": "# Components\n\n- [billing](billing.md) — rate limits and retries\n",
        "components/billing.md": "---\ndescription: Billing service rate limits and retries\n---\n# Billing\n\nRetries back off.\n",
    }

    def setUp(self):
        super().setUp()
        os.environ["CADRI_HOOK_FOREGROUND"] = "1"
        self.uploads = []
        patchers = [
            mock.patch.object(sync, "server_has_new", return_value=False),
            mock.patch.object(capture, "upload", side_effect=self.uploads.append),
        ]
        for patcher in patchers:
            patcher.start()
            self.addCleanup(patcher.stop)

    def hook(self, harness, event, payload):
        out = io.StringIO()
        with redirect_stdout(out):
            self.assertEqual(run.run(event, harness, json.dumps(payload)), 0)
        return out.getvalue()

    def json_hook(self, harness, event, payload):
        text = self.hook(harness, event, payload)
        return json.loads(text) if text.strip() else {}


class ClaudeTests(HookTestCase):
    def setUp(self):
        super().setUp()
        os.environ["CLAUDE_PLUGIN_ROOT"] = str(self.tmp / "plugin")

    def test_without_the_plugin_names_are_not_namespaced(self):
        del os.environ["CLAUDE_PLUGIN_ROOT"]
        context = self.start()["hookSpecificOutput"]["additionalContext"]
        self.assertIn("`cadri-memory-keeper`", context)
        self.assertNotIn("cadri:", context)

    def start(self, **extra):
        return self.json_hook(
            "claude",
            "session-start",
            {"session_id": "c1", "source": "startup", "cwd": str(self.work), **extra},
        )

    def test_session_start_shows_an_update_notice_once(self):
        path = Path(os.environ["CADRI_HOME"]) / "state" / "update-notice"
        path.parent.mkdir(parents=True)
        path.write_text("Cadri updated. Reload Cursor to load the new skills.\n", encoding="utf-8")
        data = self.start()
        self.assertIn("Reload Cursor", data["systemMessage"])
        self.assertNotIn("Reload Cursor", data["hookSpecificOutput"]["additionalContext"])
        self.assertNotIn("systemMessage", self.start())

    def test_session_start_loads_both_books_and_the_instructions(self):
        env_file = self.tmp / "claude.env"
        with mock.patch.dict(os.environ, {"CLAUDE_ENV_FILE": str(env_file)}):
            data = self.start()
        context = data["hookSpecificOutput"]["additionalContext"]
        self.assertEqual(data["hookSpecificOutput"]["hookEventName"], "SessionStart")
        self.assertIn("Deploys happen on Tuesdays", context)
        self.assertIn("Prefers short answers", context)
        self.assertIn("components/billing.md — Billing service rate limits and retries", context)
        self.assertIn("`cadri:cadri-memory-keeper`", context)
        self.assertIn("Session id: `c1`", context)
        self.assertNotIn("{{", context)
        self.assertLessEqual(len(context), 9500)
        self.assertEqual(env_file.read_text(), "export CADRI_SESSION_ID=c1\nexport CADRI_HARNESS=claude\n")

    def test_expired_sign_in_shows_a_link_and_polls_in_the_background(self):
        entry = {"device_code": "d", "user_code": "ABCD", "url": "https://cadri.example/activate", "expires_at": time.time() + 600}
        with mock.patch.object(auth, "check", return_value=auth.EXPIRED), mock.patch.object(
            auth, "begin_background_login", return_value=entry
        ), mock.patch.object(auth, "finish_background_login", return_value=True) as finish:
            data = self.start()
        self.assertIn("https://cadri.example/activate", data["systemMessage"])
        self.assertIn("ABCD", data["systemMessage"])
        self.assertIn("local copy", data["hookSpecificOutput"]["additionalContext"])
        finish.assert_called_once()

    def test_a_server_without_sign_in_counts_as_signed_in(self):
        with mock.patch.object(auth, "check", return_value=auth.MISSING), mock.patch.object(
            auth, "begin_background_login", side_effect=auth.SignInUnsupported("no sign-in")
        ):
            data = self.start()
        self.assertNotIn("systemMessage", data)
        context = data["hookSpecificOutput"]["additionalContext"]
        self.assertNotIn("not signed in", context)
        self.assertIn("Deploys happen on Tuesdays", context)

    def test_prompt_lists_relevant_memory_and_the_search_reminder(self):
        self.start()
        data = self.json_hook("claude", "prompt", {"session_id": "c1", "prompt": "Why do billing retries hit the rate limits?"})
        context = data["hookSpecificOutput"]["additionalContext"]
        self.assertIn("Cadri remembered ", context)
        self.assertIn("cadri_search", context)
        self.assertIn("--session c1", context)
        self.assertIn("bin/cadri", context)
        self.assertIn("memory search", context)
        self.assertIn("same batch", context)
        self.assertNotIn("Before any other tool", context)
        self.assertNotIn("Retries back off.", context)

    def test_unrelated_prompt_adds_nothing(self):
        self.start()
        self.assertEqual(self.hook("claude", "prompt", {"session_id": "c1", "prompt": "hello"}), "")

    def search_cli(self, *args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(PLUGIN / "bin" / "cadri_cli.py"), *args],
            capture_output=True,
            text=True,
            env=os.environ.copy(),
            check=False,
        )

    def test_memory_search_prints_the_sentence_and_the_lines(self):
        self.start()
        self.hook("claude", "prompt", {"session_id": "c1", "prompt": "Why do billing retries hit the rate limits?"})
        out = self.search_cli("memory", "search", "--session", "c1", "--harness", "claude")
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertTrue(out.stdout.startswith("Cadri remembered "))
        self.assertIn("Retries back off.", out.stdout)
        self.assertIn(str(self.team.path / "components/billing.md"), out.stdout)

    def test_memory_search_prints_nothing_when_nothing_matches(self):
        self.start()
        self.hook("claude", "prompt", {"session_id": "c1", "prompt": "hello"})
        out = self.search_cli("memory", "search", "--session", "c1", "--harness", "claude")
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertEqual(out.stdout, "")

    def test_mcp_search_uses_the_cwd_saved_for_its_session(self):
        self.start()
        self.hook("claude", "prompt", {"session_id": "c1", "prompt": "billing retries and rate limits"})
        elsewhere = self.tmp / "elsewhere"
        elsewhere.mkdir()
        previous = Path.cwd()
        os.chdir(elsewhere)
        try:
            text = mcp.search_text("c1", "claude", None)
        finally:
            os.chdir(previous)
        self.assertIn(str(self.team.path / "components/billing.md"), text)

    def test_stop_crash_still_runs_capture_and_pending_push_fallback(self):
        self.start()
        self.hook("claude", "prompt", {"session_id": "c1", "prompt": "Why do billing retries hit the rate limits?"})
        transcript = self.tmp / "nested-event.jsonl"
        transcript.write_text(json.dumps({"event": {"type": {"name": "metadata"}}}) + "\n", encoding="utf-8")
        with mock.patch.object(plans, "extract", side_effect=TypeError("unhashable type: 'dict'")):
            self.hook("claude", "stop", {"session_id": "c1", "transcript_path": str(transcript)})
        self.assertEqual(len(self.uploads), 1)
        [(_, digest)] = digests.pending()
        self.assertEqual(digest["prompt"], "Why do billing retries hit the rate limits?")
        self.assertFalse(digest.get("plans"))
        log = (Path(os.environ["CADRI_HOME"]) / "hooks.log").read_text(encoding="utf-8")
        self.assertIn("could not find plans", log)
        self.assertNotIn("hook failed", log)

    def test_the_search_tool_answers_over_mcp(self):
        self.start()
        self.hook("claude", "prompt", {"session_id": "c1", "prompt": "Why do billing retries hit the rate limits?"})
        proc = subprocess.Popen(
            [sys.executable, str(PLUGIN / "bin" / "cadri_cli.py"), "mcp"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env=os.environ.copy(),
        )
        assert proc.stdin and proc.stdout

        def send(message: dict) -> None:
            body = json.dumps(message).encode()
            proc.stdin.write(f"Content-Length: {len(body)}\r\n\r\n".encode() + body)
            proc.stdin.flush()

        def read() -> dict:
            header = proc.stdout.readline()
            self.assertTrue(header.lower().startswith(b"content-length:"), header)
            length = int(header.split(b":", 1)[1].strip())
            self.assertEqual(proc.stdout.readline(), b"\r\n")
            return json.loads(proc.stdout.read(length))

        try:
            send({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}})
            self.assertEqual(read()["result"]["serverInfo"]["name"], "cadri")
            send({"jsonrpc": "2.0", "method": "notifications/initialized"})
            send({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
            names = [tool["name"] for tool in read()["result"]["tools"]]
            self.assertEqual(names, ["cadri_search"])
            send({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "cadri_search", "arguments": {"session": "c1", "harness": "claude"}},
            })
            text = read()["result"]["content"][0]["text"]
            self.assertTrue(text.startswith("Cadri remembered "))
            self.assertIn("Retries back off.", text)
            send({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "cadri_search", "arguments": {"prompt": "hello"}}})
            self.assertEqual(read()["result"]["content"][0]["text"], "")
        finally:
            proc.stdin.close()
            proc.stdout.close()
            proc.terminate()
            proc.wait(timeout=5)

    def test_a_turn_becomes_a_digest_and_a_correction_asks_for_the_keeper(self):
        self.start()
        self.hook("claude", "prompt", {"session_id": "c1", "prompt": "When do we deploy?"})
        memory_file = self.team.path / "MEMORY.md"
        self.hook("claude", "edit", {"session_id": "c1", "tool_name": "Edit", "tool_input": {"file_path": str(memory_file)}})
        self.hook("claude", "edit", {"session_id": "c1", "tool_name": "Write", "tool_input": {"file_path": str(self.tmp / "app.py")}})
        self.assertEqual(edits.latest(self.team)["MEMORY.md"].session, "c1")
        self.hook("claude", "stop", {"session_id": "c1", "last_assistant_message": "On Tuesdays.", "transcript_path": "/nonexistent"})
        [(_, digest)] = digests.pending()
        self.assertEqual(digest["prompt"], "When do we deploy?")
        self.assertEqual(digest["reply"], "On Tuesdays.")
        self.assertEqual(digest["memory_edits"], ["team:MEMORY.md"])
        self.assertEqual(digest["edit_count"], 2)
        [upload] = self.uploads
        self.assertEqual((upload["thread_id"], upload["content"]), ("c1", "On Tuesdays."))

        data = self.json_hook("claude", "prompt", {"session_id": "c1", "prompt": "No, that's wrong: we deploy on Thursdays now."})
        context = data["hookSpecificOutput"]["additionalContext"]
        self.assertIn("launch the `cadri:cadri-memory-keeper` subagent in the background", context)
        claim_file = context.split("Reflect on ", 1)[1].split(" for session", 1)[0]
        text = Path(claim_file).read_text(encoding="utf-8")
        self.assertIn("we deploy on Thursdays now", text)
        self.assertEqual(digests.pending(), [])

    def test_an_operational_follow_up_does_not_wake_the_keeper(self):
        # Starting and stopping work is not feedback. The keeper still judges a turn that is.
        self.start()
        self.hook("claude", "prompt", {"session_id": "c1", "prompt": "How do retries work?"})
        self.hook("claude", "stop", {"session_id": "c1", "last_assistant_message": "They back off."})
        data = self.json_hook("claude", "prompt", {"session_id": "c1", "prompt": "Thanks — and what about timeouts?"})
        context = (data.get("hookSpecificOutput") or {}).get("additionalContext") or ""
        self.assertNotIn("cadri-memory-keeper", context)
        self.assertEqual(digests.pending(), [])

    def test_a_spoken_correction_wakes_the_keeper_without_an_edit(self):
        self.start()
        self.hook("claude", "prompt", {"session_id": "c1", "prompt": "When do we deploy?"})
        self.hook("claude", "stop", {"session_id": "c1", "last_assistant_message": "On Tuesdays."})
        data = self.json_hook("claude", "prompt", {"session_id": "c1", "prompt": "No, that's wrong: we deploy on Thursdays now."})
        context = data["hookSpecificOutput"]["additionalContext"]
        self.assertIn("launch the `cadri:cadri-memory-keeper` subagent", context)
        self.assertIn("we deploy on Thursdays now", Path(context.split("Reflect on ", 1)[1].split(" for session", 1)[0]).read_text())

    def test_a_spoken_preference_waits_until_a_few_turns_pile_up(self):
        # One weaker signal alone is not enough; three ready decision turns wake it.
        self.start()
        for index in range(digests.BATCH_WEAK):
            session = "c1"
            self.hook(
                "claude",
                "prompt",
                {"session_id": session, "prompt": f"From now on, leave finished tasks on the page ({index})."},
            )
            self.hook("claude", "stop", {"session_id": session, "last_assistant_message": "I will."})
            data = self.json_hook("claude", "prompt", {"session_id": session, "prompt": "Thanks."})
            context = (data.get("hookSpecificOutput") or {}).get("additionalContext") or ""
            if index + 1 < digests.BATCH_WEAK:
                self.assertNotIn("cadri-memory-keeper", context, f"turn {index}")
                self.assertEqual(len(digests.pending()), index + 1)
            else:
                self.assertIn("launch the `cadri:cadri-memory-keeper` subagent", context)
                self.assertIn("From now on, leave finished tasks on the page", Path(context.split("Reflect on ", 1)[1].split(" for session", 1)[0]).read_text())

    def test_an_edit_alone_does_not_wake_the_keeper(self):
        self.start()
        self.hook("claude", "prompt", {"session_id": "c1", "prompt": "Fix the typo."})
        self.hook("claude", "edit", {"session_id": "c1", "tool_name": "Write", "tool_input": {"file_path": str(self.tmp / "app.py")}})
        self.hook("claude", "stop", {"session_id": "c1", "last_assistant_message": "Done."})
        data = self.json_hook("claude", "prompt", {"session_id": "c1", "prompt": "Thanks."})
        context = (data.get("hookSpecificOutput") or {}).get("additionalContext") or ""
        self.assertNotIn("cadri-memory-keeper", context)
        self.assertEqual(digests.pending(), [])

    def test_remember_language_is_only_a_main_agent_hint(self):
        self.assertEqual(digests.signals('"Remember this: we use vitest."'), {"remember"})
        self.assertEqual(digests.signals("Wrong again: Orchard uses vitest."), set())

    def test_stop_twice_in_one_turn_saves_one_digest(self):
        self.start()
        self.hook("claude", "prompt", {"session_id": "c1", "prompt": "Explain the billing service"})
        for _ in range(2):
            self.hook("claude", "stop", {"session_id": "c1", "last_assistant_message": "It bills."})
        self.assertEqual(len(digests.pending()), 1)

    def test_a_subagent_never_triggers_reflection(self):
        self.start()
        self.hook("claude", "prompt", {"session_id": "c1", "prompt": "x"})
        self.hook("claude", "stop", {"session_id": "c1", "agent_type": "cadri:cadri-memory-keeper", "last_assistant_message": "Saved."})
        self.assertEqual(digests.pending(), [])

    def test_explicit_remember_asks_the_main_agent_to_write_it(self):
        self.start()
        data = self.json_hook("claude", "prompt", {"session_id": "c1", "prompt": "Remember that I like tabs."})
        self.assertIn("cadri memory push --human", data["hookSpecificOutput"]["additionalContext"])

    def test_cursor_running_claude_hooks_gets_nothing(self):
        self.assertEqual(self.hook("claude", "session-start", {"session_id": "x", "cursor_version": "2.0"}), "")
        self.assertFalse(Session("claude", "x").path.exists())

    def test_legacy_command_names_the_harness_only(self):
        out = io.StringIO()
        with redirect_stdout(out):
            run.run(None, "claude", json.dumps({"session_id": "c1", "hook_event_name": "Stop", "transcript_path": "/x"}))
        self.assertEqual(out.getvalue(), "")


class CodexTests(HookTestCase):
    def test_session_start_and_prompt_use_additional_context(self):
        data = self.json_hook("codex", "session-start", {"session_id": "x1", "source": "startup"})
        context = data["hookSpecificOutput"]["additionalContext"]
        self.assertIn("`cadri-memory-keeper`", context)
        self.assertNotIn("cadri:cadri-memory-keeper", context)

    def test_stop_always_prints_json(self):
        self.assertEqual(self.hook("codex", "stop", {"session_id": "x1", "last_assistant_message": "done"}).strip(), "{}")

    def test_apply_patch_edits_are_recorded(self):
        patch = (
            "*** Begin Patch\n*** Update File: components/billing.md\n@@\n-a\n+b\n"
            "*** Add File: notes/new.md\n+x\n*** End Patch\n"
        )
        self.assertEqual(patch_paths(patch), ["components/billing.md", "notes/new.md"])
        patch = patch.replace("components/billing.md", str(self.team.path / "components/billing.md"))
        patch = patch.replace("notes/new.md", str(self.team.path / "notes/new.md"))
        self.hook("codex", "edit", {"session_id": "x1", "cwd": str(self.work), "tool_name": "apply_patch", "tool_input": {"command": patch}})
        self.assertEqual(sorted(edits.latest(self.team)), ["components/billing.md", "notes/new.md"])


class CursorTests(HookTestCase):
    base = {"conversation_id": "k1", "generation_id": "g1", "cursor_version": "2.1"}

    def test_session_start_returns_context_and_env(self):
        data = self.json_hook("cursor", "session-start", self.base)
        self.assertIn("Deploys happen on Tuesdays", data["additional_context"])
        self.assertEqual(data["env"], {"CADRI_SESSION_ID": "k1", "CADRI_HARNESS": "cursor"})
        from cadri.state import get_active_session

        self.assertEqual(get_active_session("cursor"), "k1")

    def test_codex_session_start_records_the_active_session_without_shell_env(self):
        self.hook("codex", "session-start", {"session_id": "01a238fa-85d1-7d40-b35e-886d6d76f37e", "cwd": str(self.work)})
        from cadri.state import get_active_session
        from cadri.memory.books import session_for_commit

        self.assertEqual(get_active_session("codex"), "01a238fa-85d1-7d40-b35e-886d6d76f37e")
        with mock.patch.dict(os.environ, {"CADRI_HARNESS": "codex"}):
            os.environ.pop("CADRI_SESSION_ID", None)
            self.assertEqual(
                session_for_commit("main", None, "codex"),
                "01a238fa-85d1-7d40-b35e-886d6d76f37e",
            )
            # Seed still resolves the live id for push ownership; stamping is omitted later.
            self.assertEqual(
                session_for_commit("cadri-memory-seed", None, "codex"),
                "01a238fa-85d1-7d40-b35e-886d6d76f37e",
            )
            from cadri.memory.push import trailers, robot

            seed_msg = trailers(robot("codex", "cadri-memory-seed"), "01a238fa-85d1-7d40-b35e-886d6d76f37e")
            self.assertNotIn("Cadri-Session-Id:", seed_msg)
            self.assertIn("Cadri-Origin: seed", seed_msg)

    def test_prompt_context_arrives_with_the_first_tool_call(self):
        self.json_hook("cursor", "session-start", self.base)
        prompt = self.json_hook("cursor", "prompt", {**self.base, "prompt": "billing retries and rate limits"})
        self.assertEqual(prompt, {"continue": True})
        first = self.json_hook("cursor", "tool-after", {**self.base, "tool_name": "Read"})
        self.assertIn("Deploys happen on Tuesdays", first["additional_context"])
        self.assertIn("Cadri remembered ", first["additional_context"])
        self.assertIn("cadri_search", first["additional_context"])
        self.assertIn("A tool that already ran is fine", first["additional_context"])
        self.assertIn("bin/cadri", first["additional_context"])
        self.assertEqual(self.json_hook("cursor", "tool-after", {**self.base, "tool_name": "Read"}), {})

    def test_a_plan_is_in_the_digest_once_and_the_next_message_accepts_it(self):
        path = self.tmp / "k1.jsonl"
        body = (
            "# Widget checkout\n\n"
            "Charge only after the cart locks, so a price change cannot land mid-payment.\n"
        )
        path.write_text(
            json.dumps(
                {
                    "role": "assistant",
                    "message": {
                        "content": [
                            {
                                "type": "tool_use",
                                "name": "CreatePlan",
                                "input": {
                                    "name": "Widget checkout",
                                    "overview": "Charge after the cart locks.",
                                    "plan": body,
                                },
                            }
                        ]
                    },
                }
            )
            + "\n",
            encoding="utf-8",
        )
        self.json_hook("cursor", "prompt", {**self.base, "prompt": "Plan the checkout."})
        self.json_hook("cursor", "stop", {**self.base, "transcript_path": str(path)})
        [(_, digest)] = digests.pending()
        self.assertEqual(digest["plans"][0]["title"], "Widget checkout")
        self.assertIn("cart locks", digest["plans"][0]["body"])

        self.json_hook("cursor", "prompt", {**self.base, "prompt": "Implement the plan."})
        [reflect] = list((self.tmp / "home" / "state" / "digests" / "claimed").rglob("reflect.md"))
        text = reflect.read_text(encoding="utf-8")
        self.assertIn("**Plan: Widget checkout**", text)
        self.assertIn("Implement the plan.", text)
        self.assertIn("accepted", text)

        self.json_hook("cursor", "response", {**self.base, "text": "Shipped."})
        self.json_hook("cursor", "stop", {**self.base, "transcript_path": str(path)})
        [(_, again)] = digests.pending()
        self.assertNotIn("plans", again)

    def test_a_canvas_file_is_what_gets_uploaded_and_remembered(self):
        home = self.tmp / "cursor-home"
        folder = home / ".cursor" / "projects" / "app" / "canvases"
        folder.mkdir(parents=True)
        folder.joinpath("hosted-postgres.canvas.tsx").write_text(
            "<H1>Hosted Postgres</H1><Text>Keep the page in the database.</Text>",
            encoding="utf-8",
        )
        path = self.tmp / "k1.jsonl"
        path.write_text(
            json.dumps(
                {
                    "role": "assistant",
                    "message": {
                        "content": [
                            {
                                "type": "tool_use",
                                "name": "Write",
                                "input": {
                                    "path": "/Users/me/.cursor/projects/app/canvases/hosted-postgres.canvas.tsx",
                                    "contents": "<H1>Draft</H1><Text>First version of the note.</Text>",
                                },
                            }
                        ]
                    },
                }
            )
            + "\n",
            encoding="utf-8",
        )
        self.json_hook("cursor", "prompt", {**self.base, "prompt": "Write the decision."})
        with mock.patch.object(Path, "home", return_value=home):
            self.json_hook("cursor", "stop", {**self.base, "transcript_path": str(path)})
        [(_, digest)] = digests.pending()
        self.assertEqual(digest["canvases"][0]["title"], "Hosted Postgres")
        self.assertIn("Keep the page in the database.", digest["canvases"][0]["body"])
        self.assertIn("Keep the page in the database.", self.uploads[-1]["content"])
        self.assertNotIn("First version", self.uploads[-1]["content"])

        self.json_hook("cursor", "prompt", {**self.base, "prompt": "Use that decision."})
        [reflect] = list((self.tmp / "home" / "state" / "digests" / "claimed").rglob("reflect.md"))
        text = reflect.read_text(encoding="utf-8")
        self.assertIn("**Canvas: Hosted Postgres**", text)
        self.assertIn("Follow the maintain rules for canvases.", text)
        self.assertIn("Use that decision.", text)

    def test_an_edit_inside_a_book_is_recorded_and_compaction_uploads(self):
        target = self.team.path / "components" / "billing.md"
        self.assertEqual(
            self.json_hook(
                "cursor",
                "edit",
                {**self.base, "file_path": str(target), "workspace_roots": [str(self.work)]},
            ),
            {},
        )
        self.assertEqual(sorted(edits.latest(self.team)), ["components/billing.md"])
        outside = self.tmp / "notes.md"
        outside.write_text("not memory\n", encoding="utf-8")
        self.json_hook("cursor", "edit", {**self.base, "file_path": str(outside)})
        self.assertEqual(sorted(edits.latest(self.team)), ["components/billing.md"])

        transcript = self.tmp / "k1.jsonl"
        transcript.write_text('{"role":"user","content":"billing retries"}\n', encoding="utf-8")
        self.assertEqual(
            self.json_hook("cursor", "pre-compact", {**self.base, "transcript_path": str(transcript)}),
            {},
        )
        self.assertEqual(len(self.uploads), 1)
        self.assertEqual(self.uploads[0]["thread_id"], "k1")
        self.assertEqual(self.uploads[0]["harness"], "cursor")
        self.assertIn("billing retries", self.uploads[0]["content"])

    def test_the_reply_from_after_agent_response_reaches_the_digest(self):
        self.json_hook("cursor", "prompt", {**self.base, "prompt": "explain billing"})
        self.json_hook("cursor", "response", {**self.base, "text": "Billing retries back off."})
        self.assertEqual(self.json_hook("cursor", "stop", {**self.base, "status": "completed"}), {})
        [(_, digest)] = digests.pending()
        self.assertEqual(digest["reply"], "Billing retries back off.")
        self.assertEqual(digest["harness"], "cursor")


class OpenCodeTests(HookTestCase):
    def test_session_start_puts_both_books_in_context(self):
        data = self.json_hook("opencode", "session-start", {"session_id": "o1", "source": "startup"})
        self.assertIn("Deploys happen on Tuesdays", data["context"])
        self.assertIn("Prefers short answers", data["context"])
        self.assertIn("`cadri-memory-keeper`", data["context"])

    def test_the_next_prompt_asks_the_main_agent_for_the_keeper(self):
        self.json_hook("opencode", "prompt", {"session_id": "o1", "prompt": "how do retries work"})
        self.json_hook("opencode", "stop", {"session_id": "o1", "last_message": "They back off."})
        data = self.json_hook("opencode", "prompt", {"session_id": "o1", "prompt": "No, retry immediately instead."})
        self.assertIn("launch the `cadri-memory-keeper` subagent", data["context"])
        self.assertIn("Reflect on ", data["context"])


class CrashSafetyTests(HookTestCase):
    def test_every_harness_gets_its_empty_answer_when_cadri_fails(self):
        expected = {
            ("claude", "session-start"): "",
            ("claude", "stop"): "",
            ("codex", "stop"): "{}",
            ("codex", "prompt"): "",
            ("cursor", "prompt"): '{"continue": true}',
            ("cursor", "stop"): "{}",
            ("opencode", "prompt"): "{}",
        }
        with mock.patch.object(core, "handle", side_effect=RuntimeError("boom")):
            for (harness, event), answer in expected.items():
                with self.subTest(harness=harness, event=event):
                    self.assertEqual(self.hook(harness, event, {"session_id": "s"}).strip(), answer)
        log = (self.tmp / "home" / "hooks.log").read_text()
        self.assertIn("RuntimeError: boom", log)
        self.assertIn(f"plugin={plugin_release()}", log)

    def test_invalid_json_and_unknown_harness_are_harmless(self):
        out = io.StringIO()
        with redirect_stdout(out):
            self.assertEqual(run.run("stop", "codex", "not json"), 0)
            self.assertEqual(run.run("stop", "nope", "{}"), 0)
        self.assertEqual(out.getvalue().strip(), "{}")

    def test_a_failing_background_job_is_logged_not_raised(self):
        with mock.patch.object(capture, "capture", side_effect=OSError("disk full")):
            self.hook("claude", "pre-compact", {"session_id": "s", "transcript_path": "/x"})
        self.assertIn("disk full", (self.tmp / "home" / "hooks.log").read_text())

    def test_no_books_yet(self):
        from cadri.memory import books as bk

        bk.identity_path("http://127.0.0.1:8080").unlink()
        with mock.patch.object(bk, "identity", side_effect=bk.MemoryFailure("offline")):
            data = self.json_hook("claude", "session-start", {"session_id": "n1"})
        self.assertIn("not set up", data["hookSpecificOutput"]["additionalContext"])
        self.assertEqual(self.hook("claude", "prompt", {"session_id": "n1", "prompt": "billing"}), "")


class AdapterTests(unittest.TestCase):
    def test_every_harness_has_an_adapter(self):
        self.assertEqual(sorted(adapters.ADAPTERS), ["claude", "codex", "cursor", "opencode"])
        self.assertIs(adapters.get("claude_code"), adapters.get("claude"))


if __name__ == "__main__":
    unittest.main()
