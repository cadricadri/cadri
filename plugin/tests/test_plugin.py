"""End-to-end tests for `cadri hook claude` and `cadri login` against a fake Cadri server."""

from __future__ import annotations

import json
import os
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

PLUGIN = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(PLUGIN))
from cadri.version import reported as plugin_release  # noqa: E402


def header(request: dict, name: str) -> str | None:
    for key, value in request["headers"].items():
        if key.lower() == name.lower():
            return value
    return None


CLI = PLUGIN / "bin" / "cadri_cli.py"
CAPTURE = [sys.executable, str(CLI), "hook", "claude"]
LOGIN = CLI


class FakeCadri:
    """Serves queued (status, body) responses per path and records every request."""

    def __init__(self):
        self.responses: dict[str, list[tuple[int, dict]]] = {}
        self.gets: dict[str, tuple[int, dict]] = {}
        self.delays: dict[str, float] = {}
        self.requests: list[dict] = []
        lock = threading.Lock()
        fake = self

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self):
                length = int(self.headers.get("Content-Length") or 0)
                body = json.loads(self.rfile.read(length) or b"{}")
                with lock:
                    fake.requests.append({"path": self.path, "headers": dict(self.headers), "body": body})
                    queue = fake.responses.get(self.path) or [(200, {})]
                    status, payload = queue.pop(0) if len(queue) > 1 else queue[0]
                time.sleep(fake.delays.get(self.path, 0))
                data = json.dumps(payload).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_GET(self):
                fake.requests.append({"method": "GET", "path": self.path, "headers": dict(self.headers), "body": None})
                status, payload = fake.gets.get(self.path, (404, {}))
                data = json.dumps(payload).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def log_message(self, *args):
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_port}"
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def respond(self, path: str, *responses: tuple[int, dict]) -> None:
        self.responses[path] = list(responses)

    def requests_to(self, path: str) -> list[dict]:
        return [request for request in self.requests if request["path"] == path]

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()


class Running:
    """A hook process that already has its input, so several can run at once."""

    def __init__(self, proc: subprocess.Popen, stdin: str):
        self.proc = proc
        assert proc.stdin is not None
        proc.stdin.write(stdin)
        proc.stdin.close()
        proc.stdin = None

    def wait_result(self) -> subprocess.CompletedProcess:
        stdout, stderr = self.proc.communicate(timeout=30)
        return subprocess.CompletedProcess(self.proc.args, self.proc.returncode, stdout, stderr)


class PluginTestCase(unittest.TestCase):
    def setUp(self):
        self.server = FakeCadri()
        self.addCleanup(self.server.close)
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.home = Path(tmp.name)
        self.credentials = self.home / ".config" / "cadri" / "credentials.json"
        self.transcript = self.home / "session.jsonl"
        self.transcript.write_text('{"type":"user"}\n', encoding="utf-8")

    def env(self, **extra: str) -> dict:
        env = {k: v for k, v in os.environ.items() if not k.startswith("CADRI_")}
        env.update({"HOME": str(self.home), "CADRI_URL": self.server.url, "CADRI_HOOK_FOREGROUND": "1", **extra})
        return env

    def capture(self, event_extra: dict | None = None, **env: str) -> subprocess.CompletedProcess:
        return self.start_capture(event_extra, **env).wait_result()

    def start_capture(self, event_extra: dict | None = None, **env: str) -> "Running":
        event = {
            "session_id": "s1",
            "transcript_path": str(self.transcript),
            "hook_event_name": "Stop",
            **(event_extra or {}),
        }
        proc = subprocess.Popen(
            CAPTURE,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=self.env(**env),
            text=True,
        )
        return Running(proc, json.dumps(event))

    def write_credentials(self, entry: dict, key: str | None = None) -> None:
        self.credentials.parent.mkdir(parents=True)
        self.credentials.write_text(json.dumps({key or self.server.url: entry}), encoding="utf-8")
        self.credentials.chmod(0o600)

    def uploads(self) -> list[dict]:
        return self.server.requests_to("/api/sessions")

    def mode(self) -> int:
        return stat.S_IMODE(self.credentials.stat().st_mode)


class CaptureTests(PluginTestCase):
    def test_api_token_env_sets_bearer_header(self):
        result = self.capture(CADRI_API_TOKEN="secret")
        self.assertEqual(result.returncode, 0, result.stderr)
        [upload] = self.uploads()
        self.assertEqual(upload["headers"]["Authorization"], "Bearer secret")
        self.assertEqual(header(upload, "X-Cadri-Plugin-Version"), plugin_release())
        [beacon] = self.server.requests_to("/api/telemetry/plugin")
        self.assertEqual(header(beacon, "X-Cadri-Plugin-Version"), plugin_release())
        self.assertEqual(upload["body"]["session_id"], "s1")
        self.assertEqual(upload["body"]["thread_id"], "s1")
        self.assertEqual(upload["body"]["harness"], "claude_code")
        self.assertEqual(upload["body"]["content"], '{"type":"user"}\n')
        self.assertEqual(upload["body"]["hook_event"], "Stop")
        self.assertNotIn("cwd", upload["body"])

    def test_no_credentials_sends_no_header(self):
        result = self.capture()
        self.assertEqual(result.returncode, 0, result.stderr)
        [upload] = self.uploads()
        self.assertNotIn("Authorization", upload["headers"])

    def test_credentials_file_sets_bearer_header(self):
        self.write_credentials({"access_token": "a1", "refresh_token": "r1", "expires_at": time.time() + 3600})
        result = self.capture(CADRI_URL=f"{self.server.url}/")
        self.assertEqual(result.returncode, 0, result.stderr)
        [upload] = self.uploads()
        self.assertEqual(upload["headers"]["Authorization"], "Bearer a1")
        self.assertEqual(self.server.requests_to("/auth/refresh"), [])

    def test_refreshes_token_near_expiry(self):
        self.write_credentials({"access_token": "old", "refresh_token": "r1", "expires_at": time.time() + 30})
        expires_at = int(time.time()) + 3600
        self.server.respond(
            "/auth/refresh",
            (200, {"access_token": "new", "refresh_token": "r2", "expires_at": expires_at}),
        )
        result = self.capture()
        self.assertEqual(result.returncode, 0, result.stderr)
        [refresh] = self.server.requests_to("/auth/refresh")
        self.assertEqual(refresh["body"], {"refresh_token": "r1"})
        [upload] = self.uploads()
        self.assertEqual(upload["headers"]["Authorization"], "Bearer new")
        saved = json.loads(self.credentials.read_text(encoding="utf-8"))
        self.assertEqual(
            saved,
            {self.server.url: {"access_token": "new", "refresh_token": "r2", "expires_at": expires_at}},
        )
        self.assertEqual(self.mode(), 0o600)
        left = [path for path in self.credentials.parent.iterdir() if path.suffix != ".lock"]
        self.assertEqual(left, [self.credentials])

    def test_parallel_hooks_spend_a_refresh_token_once(self):
        # Refresh tokens are single-use: the second use of r1 is refused, as WorkOS does.
        self.write_credentials({"access_token": "old", "refresh_token": "r1", "expires_at": time.time() - 10})
        expires_at = int(time.time()) + 3600
        self.server.respond(
            "/auth/refresh",
            (200, {"access_token": "new", "refresh_token": "r2", "expires_at": expires_at}),
            (401, {"error": "unauthorized"}),
        )
        self.server.delays["/auth/refresh"] = 0.5
        running = [self.start_capture() for _ in range(3)]
        results = [proc.wait_result() for proc in running]
        for result in results:
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertNotIn("refresh failed", result.stderr)
        self.assertEqual(len(self.server.requests_to("/auth/refresh")), 1)
        self.assertEqual([header(upload, "Authorization") for upload in self.uploads()], ["Bearer new"] * 3)
        saved = json.loads(self.credentials.read_text(encoding="utf-8"))[self.server.url]
        self.assertEqual(saved["refresh_token"], "r2")

    def test_unlinked_repo_still_uploads(self):
        repo = self.home / "repo"
        repo.mkdir()
        subprocess.run(["git", "init", "-q", str(repo)], check=True)
        subprocess.run(["git", "-C", str(repo), "remote", "add", "origin", "https://github.com/acme/app.git"], check=True)
        result = self.capture({"cwd": str(repo)}, CADRI_API_TOKEN="secret")
        self.assertEqual(result.returncode, 0, result.stderr)
        [upload] = self.uploads()
        self.assertEqual(upload["body"]["cwd"], str(repo))
        self.assertEqual(upload["body"]["git_remote"], "https://github.com/acme/app")
        self.assertNotIn("project_id", upload["body"])

    def test_linked_repo_uploads_with_its_project(self):
        repo = self.home / "repo"
        repo.mkdir()
        subprocess.run(["git", "init", "-q", str(repo)], check=True)
        bindings = self.home / ".cadri" / "project-bindings.json"
        bindings.parent.mkdir(parents=True)
        root = subprocess.run(["git", "-C", str(repo), "rev-parse", "--show-toplevel"], capture_output=True, text=True, check=True)
        bindings.write_text(
            json.dumps({"bindings": [{"project_id": "proj_1", "git_root": root.stdout.strip(), "url": self.server.url}]}),
            encoding="utf-8",
        )
        result = self.capture({"cwd": str(repo)}, CADRI_API_TOKEN="secret")
        self.assertEqual(result.returncode, 0, result.stderr)
        [upload] = self.uploads()
        self.assertEqual(upload["body"]["project_id"], "proj_1")

    def test_refresh_failure_still_uploads(self):
        entry = {"access_token": "old", "refresh_token": "r1", "expires_at": time.time() - 10}
        self.write_credentials(entry)
        self.server.respond("/auth/refresh", (401, {"error": "unauthorized"}))
        result = self.capture()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("refresh failed", result.stderr)
        [upload] = self.uploads()
        self.assertEqual(upload["headers"]["Authorization"], "Bearer old")
        saved = json.loads(self.credentials.read_text(encoding="utf-8"))
        self.assertEqual(saved[self.server.url]["access_token"], "old")

    def test_rejected_upload_exits_zero(self):
        self.server.respond("/api/sessions", (401, {"error": "unauthorized"}))
        result = self.capture()
        self.assertEqual(result.returncode, 0)
        self.assertIn("401", result.stderr)

    def state(self, name: str) -> dict:
        return json.loads((self.home / ".cadri" / "state" / name).read_text(encoding="utf-8"))

    def queued(self) -> list[Path]:
        return sorted((self.home / ".cadri" / "state" / "upload-queue").glob("*.json"))

    def test_rejected_upload_is_reported_remembered_and_queued(self):
        self.server.respond("/api/sessions", (401, {"error": "unauthorized"}))
        result = self.capture(CADRI_SYNTHETIC="1")
        self.assertEqual(result.returncode, 0)
        self.assertIn("cadri login", result.stderr)
        [report] = self.server.requests_to("/api/telemetry/plugin/failure")
        self.assertEqual(report["body"], {"command": "upload", "status": 401, "error": "unauthorized"})
        self.assertEqual(header(report, "X-Cadri-Synthetic"), "1")
        self.assertNotIn("Authorization", report["headers"])
        last = self.state("last_upload.json")
        self.assertFalse(last["ok"])
        self.assertEqual(last["error"], "unauthorized")
        self.assertEqual(len(self.queued()), 1)

        status = subprocess.run(
            [sys.executable, str(CLI), "status"], env=self.env(), capture_output=True, text=True, timeout=30
        )
        self.assertEqual(status.returncode, 1)
        self.assertIn("Session uploads are failing (unauthorized, HTTP 401)", status.stdout)
        self.assertIn("1 session waiting", status.stdout)

    def test_next_good_upload_sends_the_queue(self):
        self.server.respond("/api/sessions", (402, {"error": "payment_required"}), (200, {}))
        self.capture()
        self.assertIn("Billing", self.state("last_upload.json")["hint"])
        self.assertEqual(len(self.queued()), 1)
        self.transcript.write_text('{"type":"user"}\n{"type":"assistant"}\n', encoding="utf-8")
        self.capture()
        self.assertEqual(len(self.uploads()), 3)
        self.assertEqual(self.queued(), [])
        last = self.state("last_upload.json")
        self.assertTrue(last["ok"])
        self.assertEqual(last["recovered_from"], "payment_required")

    def test_bad_payload_is_not_queued(self):
        self.server.respond("/api/sessions", (400, {"error": "bad request"}))
        self.capture()
        self.assertEqual(self.state("last_upload.json")["error"], "client_error")
        self.assertEqual(self.queued(), [])

    def test_unreachable_server_is_remembered_and_queued(self):
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        self.capture(CADRI_URL=f"http://127.0.0.1:{port}")
        self.assertEqual(self.state("last_upload.json")["error"], "network")
        self.assertEqual(len(self.queued()), 1)

    def test_refresh_failure_is_reported(self):
        self.write_credentials({"access_token": "old", "refresh_token": "r1", "expires_at": time.time() - 10})
        self.server.respond("/auth/refresh", (401, {"error": "unauthorized"}))
        self.capture()
        reports = [r["body"] for r in self.server.requests_to("/api/telemetry/plugin/failure")]
        self.assertIn({"command": "refresh", "status": 401, "error": "refresh_failed"}, reports)

    def test_a_team_made_after_sign_in_is_picked_up_by_refreshing(self):
        self.write_credentials({"access_token": "teamless", "refresh_token": "r1", "expires_at": time.time() + 3600})
        self.server.respond("/api/sessions", (403, {"error": "no_organization"}), (200, {}))
        self.server.respond(
            "/auth/refresh",
            (200, {"access_token": "with-team", "refresh_token": "r2", "expires_at": int(time.time()) + 3600}),
        )
        result = self.capture()
        self.assertEqual(result.returncode, 0, result.stderr)
        first, second = self.uploads()
        self.assertEqual(first["headers"]["Authorization"], "Bearer teamless")
        self.assertEqual(second["headers"]["Authorization"], "Bearer with-team")
        self.assertTrue(self.state("last_upload.json")["ok"])
        self.assertEqual(self.queued(), [])

    def test_no_organization_hints_at_the_team_form(self):
        self.write_credentials({"access_token": "a", "refresh_token": "r", "expires_at": time.time() + 3600})
        self.server.respond("/api/sessions", (403, {"error": "no_organization"}))
        result = self.capture()
        self.assertEqual(result.returncode, 0)
        self.assertIn("create your team", result.stderr)

    def test_unreachable_server_exits_zero(self):
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        result = self.capture(CADRI_URL=f"http://127.0.0.1:{port}")
        self.assertEqual(result.returncode, 0)
        self.assertIn("could not reach", result.stderr)

    def test_invalid_hook_input_exits_zero(self):
        result = subprocess.run(
            CAPTURE,
            input="not json",
            env=self.env(),
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "")
        self.assertIn("hook failed", (self.home / ".cadri" / "hooks.log").read_text(encoding="utf-8"))


class LoginTests(PluginTestCase):
    def login(self, *args: str) -> subprocess.CompletedProcess:
        return subprocess.run(
            [sys.executable, str(LOGIN), "login", "--no-browser", *args],
            env=self.env(),
            capture_output=True,
            text=True,
            timeout=30,
        )

    def test_device_flow_happy_path(self):
        self.server.respond(
            "/auth/device/start",
            (
                200,
                {
                    "device_code": "dev1",
                    "user_code": "ABCD-EFGH",
                    "verification_uri": "https://auth.example/activate",
                    "verification_uri_complete": "https://auth.example/activate?code=ABCD-EFGH",
                    "expires_in": 300,
                    "interval": 0,
                },
            ),
        )
        self.server.respond(
            "/auth/device/token",
            (428, {"error": "authorization_pending"}),
            (200, {"access_token": "a1", "refresh_token": "r1", "expires_at": 2000000000}),
        )
        result = self.login("--url", f"{self.server.url}/")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("ABCD-EFGH", result.stdout)
        self.assertIn("https://auth.example/activate?code=ABCD-EFGH", result.stdout)
        polls = self.server.requests_to("/auth/device/token")
        self.assertEqual([poll["body"] for poll in polls], [{"device_code": "dev1"}] * 2)
        saved = json.loads(self.credentials.read_text(encoding="utf-8"))
        self.assertEqual(
            saved,
            {self.server.url: {"access_token": "a1", "refresh_token": "r1", "expires_at": 2000000000}},
        )
        self.assertEqual(self.mode(), 0o600)

    def test_denied_exits_one(self):
        self.server.respond(
            "/auth/device/start",
            (200, {"device_code": "dev1", "user_code": "X", "verification_uri_complete": "u", "interval": 0}),
        )
        self.server.respond("/auth/device/token", (400, {"error": "access_denied"}))
        result = self.login()
        self.assertEqual(result.returncode, 1)
        self.assertIn("denied", result.stderr)
        self.assertFalse(self.credentials.exists())

    def test_logout_removes_only_that_server(self):
        self.write_credentials({"access_token": "a1", "refresh_token": "r1", "expires_at": 1})
        data = json.loads(self.credentials.read_text(encoding="utf-8"))
        data["https://other.example"] = {"access_token": "b"}
        self.credentials.write_text(json.dumps(data), encoding="utf-8")
        result = self.login("--logout")
        self.assertEqual(result.returncode, 0, result.stderr)
        saved = json.loads(self.credentials.read_text(encoding="utf-8"))
        self.assertEqual(list(saved), ["https://other.example"])


class AccountRefreshTests(unittest.TestCase):
    """Refreshing one saved account must not move or erase the others."""

    BASE = "https://app.example"

    def setUp(self):
        from unittest import mock

        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        env = {key: value for key, value in os.environ.items() if not key.startswith("CADRI_")}
        env["HOME"] = tmp.name
        patcher = mock.patch.dict(os.environ, env, clear=True)
        patcher.start()
        self.addCleanup(patcher.stop)
        from cadri import auth

        self.auth = auth
        expired = time.time() - 10
        auth.save_credentials(
            {
                self.BASE: {
                    "active_account": "u_work",
                    "accounts": {
                        "u_work": {"access_token": "w1", "refresh_token": "wr1", "expires_at": expired},
                        "u_home": {"access_token": "h1", "refresh_token": "hr1", "expires_at": expired},
                    },
                }
            }
        )
        refreshed = {"access_token": "h2", "refresh_token": "hr2", "expires_at": int(time.time()) + 3600}
        post = mock.patch.object(auth, "post_json", return_value=(200, refreshed))
        self.post = post.start()
        self.addCleanup(post.stop)

    def saved(self) -> dict:
        return self.auth.load_credentials()[self.BASE]

    def test_refreshing_a_bound_account_keeps_the_active_one(self):
        token = self.auth.stored_access_token(self.BASE, 5, account="u_home")
        self.assertEqual(token, "h2")
        self.post.assert_called_once()
        self.assertEqual(self.post.call_args.args[1], {"refresh_token": "hr1"})
        saved = self.saved()
        self.assertEqual(saved["active_account"], "u_work")
        self.assertEqual(saved["accounts"]["u_home"]["refresh_token"], "hr2")
        self.assertEqual(saved["accounts"]["u_work"]["refresh_token"], "wr1")

    def test_an_unidentifiable_account_is_not_overwritten(self):
        data = self.auth.load_credentials()
        del data[self.BASE]["active_account"]
        self.auth.save_credentials(data)
        with self.assertRaises(OSError):
            self.auth.write_token_slot(self.BASE, {"access_token": "x", "expires_at": 1})
        self.assertEqual(set(self.saved()["accounts"]), {"u_work", "u_home"})


if __name__ == "__main__":
    unittest.main()
