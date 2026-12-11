from __future__ import annotations

import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

PLUGIN = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(PLUGIN))

from cadri import telemetry  # noqa: E402


class FailureTelemetryTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.env = mock.patch.dict(
            os.environ,
            {
                "CADRI_HOME": str(Path(self.tmp.name) / "home"),
                "CADRI_URL": "http://127.0.0.1:8080",
                "CADRI_NO_TELEMETRY": "",
            },
        )
        self.env.start()
        self.addCleanup(self.env.stop)

    def test_failure_is_queued_offline_and_drained_later(self):
        with mock.patch("cadri.telemetry._send_failure", return_value=False):
            telemetry.report_failure("memory_push", None, "network", "offline_queued", "automatic_retry")

        files = list(telemetry._failure_queue().glob("*.json"))
        self.assertEqual(len(files), 1)
        event = json.loads(files[0].read_text())
        self.assertEqual(event["reason"], "offline_queued")
        self.assertEqual(event["recovery"], "automatic_retry")

        with mock.patch("cadri.telemetry._send_failure", return_value=True) as send:
            telemetry.drain_failure_queue()
        self.assertEqual(send.call_args.args[0], event)
        self.assertEqual(list(telemetry._failure_queue().glob("*.json")), [])

    def test_unknown_reason_is_reduced_to_bounded_category(self):
        with mock.patch("cadri.telemetry._send_failure", return_value=True) as send:
            telemetry.report_failure("memory_push", 400, "client_error", "private/path", "raw command")
        self.assertEqual(send.call_args.args[0]["reason"], "other")
        self.assertEqual(send.call_args.args[0]["recovery"], "none")


if __name__ == "__main__":
    unittest.main()
