"""Past sessions from the server: read one, and search them next to the memory books."""

from __future__ import annotations

import io
import tempfile
import unittest
import urllib.error
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

import support  # noqa: F401  (puts the plugin on sys.path)

from cadri import cli, mcp, sessions

DETAIL = {
    "session_id": "abc",
    "harness": "cursor",
    "user_id": "ada",
    "started_at": "2026-11-03T10:00:00.000Z",
    "messages": [
        {"role": "user", "text": "why did we drop redis"},
        {"role": "assistant", "notes": ["Reading cache.rs."], "text": "The TTLs drifted."},
    ],
    "plans": [{"title": "Cache", "overview": "Drop Redis", "body": "Use an LRU.", "after_message": 0}],
    "canvases": [{"title": "Latency", "body": "p99 fell", "after_message": 9}],
}


class Book:
    def __init__(self, path: Path):
        self.path = path
        self.label = "team"


class DocumentTests(unittest.TestCase):
    def test_matches_the_server_index_layout(self):
        self.assertEqual(
            sessions.document(DETAIL),
            "[user]\nwhy did we drop redis\n\n"
            "[plan: Cache]\nDrop Redis\nUse an LRU.\n\n"
            "[assistant]\nReading cache.rs.\nThe TTLs drifted.\n\n"
            "[canvas: Latency]\np99 fell",
        )

    def test_heading_names_the_session(self):
        self.assertEqual(sessions.heading(DETAIL), "session abc · cursor · ada · 2026-11-03T10:00:00.000Z")
        self.assertEqual(sessions.heading({"session_id": "x"}), "session x")


class ServerTests(unittest.TestCase):
    def test_fetch_returns_none_for_a_session_this_account_cannot_see(self):
        missing = urllib.error.HTTPError("u", 404, "not found", {}, None)
        with mock.patch.object(sessions, "get_json", side_effect=missing):
            self.assertIsNone(sessions.fetch("https://cadri.test", "abc"))

    def test_fetch_and_search_report_an_unreachable_server(self):
        with mock.patch.object(sessions, "get_json", side_effect=urllib.error.URLError("offline")):
            with self.assertRaises(sessions.Unavailable):
                sessions.fetch("https://cadri.test", "abc")
            with self.assertRaises(sessions.Unavailable):
                sessions.search("https://cadri.test", "redis")

    def test_search_sends_the_query_project_and_limit(self):
        with mock.patch.object(sessions, "get_json", return_value=[{"session_id": "abc"}]) as get:
            self.assertEqual(sessions.search("https://cadri.test", "redis ttl", "p1"), [{"session_id": "abc"}])
        path = get.call_args.args[1]
        self.assertTrue(path.startswith("/api/search/sessions?"), path)
        self.assertIn("q=redis+ttl", path)
        self.assertIn("limit=3", path)
        self.assertIn("project_id=p1", path)


class RenderSearchTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        root = Path(self.tmp.name) / "team"
        (root / "architecture").mkdir(parents=True)
        (root / "architecture" / "cache.md").write_text("Redis was removed from the cache layer.\n", encoding="utf-8")
        self.books = [Book(root)]

    def render(self, hits=None, error=None):
        search = mock.patch.object(sessions, "search", side_effect=error, return_value=hits or [])
        books = mock.patch.object(sessions.bk, "local_books", return_value=self.books)
        project = mock.patch.object(sessions.bk, "resolve_project_id", return_value="p1")
        with search as searched, books, project:
            text = sessions.render_search("https://cadri.test", "redis")
        return text, searched

    def test_lists_memory_lines_and_sessions_for_this_project(self):
        hit = {"session_id": "abc", "harness": "cursor", "text": "[user]\nwhy did we drop redis", "truncated": True}
        text, searched = self.render(hits=[hit])
        self.assertEqual(searched.call_args.args, ("https://cadri.test", "redis", "p1"))
        self.assertIn("## Memory", text)
        self.assertIn("architecture/cache.md:1: Redis was removed", text)
        self.assertIn("### session abc · cursor", text)
        self.assertIn("[user]\nwhy did we drop redis", text)
        self.assertIn("`cadri memory session abc`", text)

    def test_still_shows_memory_when_the_server_is_unreachable(self):
        text, _ = self.render(error=sessions.Unavailable("offline"))
        self.assertIn("## Memory", text)
        self.assertIn("Past sessions could not be searched: offline", text)

    def test_says_so_when_nothing_matches(self):
        with mock.patch.object(sessions, "search", return_value=[]), mock.patch.object(
            sessions.bk, "local_books", return_value=[]
        ), mock.patch.object(sessions.bk, "resolve_project_id", return_value=None):
            text = sessions.render_search("https://cadri.test", "kafka")
        self.assertEqual(text, "Nothing in memory or past sessions matches 'kafka'.\n")


class CliTests(unittest.TestCase):
    def test_show_falls_back_to_the_server(self):
        out = io.StringIO()
        with mock.patch.object(cli, "discover_all", return_value=[]), mock.patch.object(
            cli.sessions, "fetch", return_value=DETAIL
        ), redirect_stdout(out):
            self.assertEqual(cli.print_session("abc", "https://cadri.test"), 0)
        self.assertTrue(out.getvalue().startswith("session abc · cursor"))
        self.assertIn("The TTLs drifted.", out.getvalue())

    def test_show_names_a_session_no_one_can_find(self):
        with mock.patch.object(cli, "discover_all", return_value=[]), mock.patch.object(
            cli.sessions, "fetch", return_value=None
        ):
            with self.assertRaises(cli.CliError):
                cli.print_session("abc", "https://cadri.test")

    def test_memory_search_and_session_commands_parse(self):
        parser = cli.build_parser()
        args = parser.parse_args(["memory", "search", "--query", "redis ttl", "--all-projects"])
        self.assertEqual((args.query, args.all_projects), ("redis ttl", True))
        args = parser.parse_args(["memory", "session", "abc"])
        self.assertEqual((args.memory_command, args.thread_id), ("session", "abc"))


class McpTests(unittest.TestCase):
    def test_query_searches_memory_and_past_sessions(self):
        message = {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "cadri_search", "arguments": {"query": "redis"}},
        }
        with mock.patch.object(mcp.sessions, "render_search", return_value="## Past sessions\n") as render, mock.patch.object(
            mcp.telemetry, "report"
        ):
            response = mcp.handle(message)
        self.assertEqual(response["result"]["content"][0]["text"], "## Past sessions\n")
        self.assertEqual(render.call_args.args[1], "redis")

    def test_the_tool_advertises_query(self):
        self.assertIn("query", mcp._tool()["inputSchema"]["properties"])


if __name__ == "__main__":
    unittest.main()
