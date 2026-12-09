"""Keeper gate triggers, batching, and discovery detection."""

from __future__ import annotations

import json
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

from cadri.memory import digests, discovery


class DiscoveryTests(unittest.TestCase):
    def test_command_key_strips_cd_and_env(self):
        self.assertEqual(discovery.command_key("cd /tmp && cargo test -p cadri"), "cargo test")
        self.assertEqual(discovery.command_key("FOO=1 BAR=2 npm test --watch"), "npm test")

    def test_claude_code_failed_then_passed_bash(self):
        transcript = "\n".join(
            [
                json.dumps(
                    {
                        "type": "user",
                        "message": {"role": "user", "content": "make tests pass"},
                        "timestamp": "2026-10-07T18:00:00.000Z",
                    }
                ),
                json.dumps(
                    {
                        "type": "assistant",
                        "message": {
                            "role": "assistant",
                            "content": [
                                {
                                    "type": "tool_use",
                                    "id": "c1",
                                    "name": "Bash",
                                    "input": {"command": "cargo test -p cadri"},
                                }
                            ],
                        },
                    }
                ),
                json.dumps(
                    {
                        "type": "user",
                        "message": {
                            "role": "user",
                            "content": [
                                {
                                    "type": "tool_result",
                                    "tool_use_id": "c1",
                                    "is_error": True,
                                    "content": "error: test failed\nassertion failed",
                                }
                            ],
                        },
                    }
                ),
                json.dumps(
                    {
                        "type": "assistant",
                        "message": {
                            "role": "assistant",
                            "content": [
                                {
                                    "type": "tool_use",
                                    "id": "c2",
                                    "name": "Bash",
                                    "input": {"command": "cargo test -p cadri -- --nocapture"},
                                }
                            ],
                        },
                    }
                ),
                json.dumps(
                    {
                        "type": "user",
                        "message": {
                            "role": "user",
                            "content": [
                                {
                                    "type": "tool_result",
                                    "tool_use_id": "c2",
                                    "is_error": False,
                                    "content": "ok",
                                }
                            ],
                        },
                    }
                ),
            ]
        )
        found = discovery.find(transcript)
        self.assertEqual(found["command"], "cargo test -p cadri")
        self.assertIn("error: test failed", found["error"])
        self.assertEqual(found["fixed_by"], "cargo test -p cadri -- --nocapture")

    def test_codex_shell_failure_then_success(self):
        transcript = "\n".join(
            [
                json.dumps(
                    {
                        "type": "response_item",
                        "payload": {"type": "message", "role": "user", "content": "fix tests"},
                    }
                ),
                json.dumps(
                    {
                        "type": "response_item",
                        "payload": {
                            "type": "function_call",
                            "name": "shell",
                            "call_id": "a",
                            "arguments": json.dumps({"command": ["pnpm", "test"]}),
                        },
                    }
                ),
                json.dumps(
                    {
                        "type": "response_item",
                        "payload": {
                            "type": "function_call_output",
                            "call_id": "a",
                            "output": "1 failed\nError: boom",
                        },
                    }
                ),
                json.dumps(
                    {
                        "type": "response_item",
                        "payload": {
                            "type": "function_call",
                            "name": "shell",
                            "call_id": "b",
                            "arguments": json.dumps({"command": ["pnpm", "test"]}),
                        },
                    }
                ),
                json.dumps(
                    {
                        "type": "response_item",
                        "payload": {
                            "type": "function_call_output",
                            "call_id": "b",
                            "output": "0 failed",
                        },
                    }
                ),
            ]
        )
        found = discovery.find(transcript)
        self.assertEqual(found["command"], "pnpm test")
        self.assertEqual(found["fixed_by"], "pnpm test")


class GateTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.home = Path(self.tmp.name)
        self.patches = [
            mock.patch("cadri.state.cadri_home", return_value=self.home),
            mock.patch("cadri.memory.digests.state_dir", return_value=self.home / "state"),
        ]
        for patch in self.patches:
            patch.start()
        (self.home / "state").mkdir()

    def tearDown(self):
        for patch in self.patches:
            patch.stop()
        self.tmp.cleanup()

    def _ready(self, session: str, prompt: str, reaction: str, **extra) -> None:
        path = digests.save("claude", session, prompt, "ok", 0, [], **extra)
        assert path is not None
        digests.add_reaction(session, reaction)

    def test_ordinary_words_no_longer_wake_the_keeper(self):
        self._ready("s1", "How do retries work?", "Shouldn't I see 7 total?")
        self.assertIsNone(digests.gate("s1"))
        self.assertEqual(digests.pending(), [])

    def test_frustration_is_not_a_correction(self):
        self._ready("s1", "Install Cadri.", "forget this, uninstall, this is too confusing")
        self.assertIsNone(digests.gate("s1"))
        self.assertEqual(digests.pending(), [])

    def test_a_correction_wakes_immediately(self):
        self._ready("s1", "When do we deploy?", "No, that's wrong: we deploy on Thursdays.")
        claim = digests.gate("s1")
        self.assertIsNotNone(claim)
        assert claim is not None
        self.assertIn("strong signal", claim.reasons[0])
        self.assertIn("No, that's wrong", claim.file.read_text())

    def test_weaker_signals_batch(self):
        for index in range(digests.BATCH_WEAK - 1):
            self._ready("s1", f"From now on use tabs ({index}).", "Thanks.")
            self.assertIsNone(digests.gate("s1"))
        self.assertEqual(len(digests.pending()), digests.BATCH_WEAK - 1)
        self._ready("s1", "From now on use tabs (last).", "Thanks.")
        claim = digests.gate("s1")
        self.assertIsNotNone(claim)
        assert claim is not None
        self.assertEqual(claim.turns, digests.BATCH_WEAK)

    def test_compaction_flushes_a_weaker_turn(self):
        self._ready("s1", "I prefer dark mode.", "Thanks.")
        self.assertIsNone(digests.gate("s1"))
        digests.request_flush("s1")
        claim = digests.gate("s1")
        self.assertIsNotNone(claim)
        assert claim is not None
        self.assertIn("compaction", claim.reasons[0])

    def test_file_edits_alone_are_not_a_trigger(self):
        path = digests.save("claude", "s1", "Fix the typo.", "Done.", 4, [])
        assert path is not None
        digests.add_reaction("s1", "Thanks.")
        self.assertEqual(digests.triggers(digests.pending()[0][1]), set())
        self.assertIsNone(digests.gate("s1"))

    def test_a_discovery_is_a_weak_trigger(self):
        path = digests.save(
            "claude",
            "s1",
            "Make tests pass.",
            "Fixed.",
            2,
            [],
            discovery={"command": "cargo test", "error": "failed", "fixed_by": "cargo test"},
        )
        assert path is not None
        digests.add_reaction("s1", "Nice.")
        self.assertEqual(digests.triggers(digests.pending()[0][1]), {"discovery"})
        self.assertIsNone(digests.gate("s1"))
        text = digests.render([digests.pending()[0][1]], {})
        self.assertIn("**Discovery:**", text)
        self.assertIn("cargo test", text)

    def test_gate_decisions_are_logged(self):
        self._ready("s1", "When do we deploy?", "No, that's wrong.")
        digests.gate("s1")
        lines = (digests.root() / "gate.jsonl").read_text().strip().splitlines()
        self.assertGreaterEqual(len(lines), 1)
        event = json.loads(lines[-1])
        self.assertEqual(event["action"], "claim")
        self.assertIn("correction", event["triggers"])


if __name__ == "__main__":
    unittest.main()
