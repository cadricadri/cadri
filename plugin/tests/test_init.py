"""`cadri init` as one command: install the agents it found, upload the seed window, clone both books, name the next skill."""

from __future__ import annotations

import io
import os
import shutil
import subprocess
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

from test_plugin import FakeCadri
from support import FIXTURE_REMOTE, BooksTestCase, run_git

from cadri import cli
from cadri import projects
from cadri.memory import books as bk


class InitHarness:
    def setUp(self):
        super().setUp()
        self.server = FakeCadri()
        self.addCleanup(self.server.close)
        self.server.gets["/api/me"] = (200, {"org_id": "org1", "user_id": "u1", "email": "me@example.com"})
        self.server.respond("/api/sessions", (201, {"session_id": "thread-1"}))
        self.user_home = self.tmp / "user"
        self.user_home.mkdir()
        (self.user_home / ".claude").mkdir()
        (self.user_home / ".cursor").mkdir()
        git = shutil.which("git")
        assert git is not None
        bindir = self.tmp / "git-only"
        bindir.mkdir()
        os.symlink(git, bindir / "git")
        os.environ["HOME"] = str(self.user_home)
        os.environ["PATH"] = str(bindir)
        os.environ["CADRI_URL"] = self.server.url
        for key in ("CLAUDE_CONFIG_DIR", "CODEX_HOME", "XDG_CONFIG_HOME"):
            os.environ.pop(key, None)
        # Point the fixture binding at this FakeCadri URL (BooksTestCase used BASE).
        projects.upsert_binding(
            {
                "project_id": self.project_id,
                "name": "fixture",
                "git_root": str(self.work),
                "git_remote": FIXTURE_REMOTE,
                "url": self.server.url,
                "org_id": "org1",
                "user_id": "u1",
            }
        )
        self.plant_session()

    def plant_session(self, body: str = '{"type":"user","message":{"content":"hello from the session"}}\n') -> None:
        path = self.user_home / ".claude" / "projects" / "-tmp-repo" / "thread-1.jsonl"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(body, encoding="utf-8")

    def cadri(self, *argv: str) -> tuple[int, str, str]:
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            code = cli.main(list(argv))
        return code, out.getvalue(), err.getvalue()

    def init(self, *extra: str) -> tuple[int, str, str]:
        return self.cadri("init", "--local", "--url", self.server.url, *extra)


class InitTests(InitHarness, BooksTestCase):
    def test_a_team_without_an_organization_stops_init(self):
        import json
        import time

        self.server.gets["/api/me"] = (403, {"error": "no_organization"})
        os.environ.pop("CADRI_API_TOKEN", None)
        creds = self.user_home / ".config" / "cadri" / "credentials.json"
        creds.parent.mkdir(parents=True, exist_ok=True)
        creds.write_text(
            json.dumps(
                {
                    self.server.url: {
                        "access_token": "naked",
                        "refresh_token": "r",
                        "expires_at": time.time() + 3600,
                    }
                }
            ),
            encoding="utf-8",
        )
        code, _out, err = self.cadri("init", "--url", self.server.url)
        self.assertEqual(code, 1)
        self.assertIn("create your team", err)
        self.assertIn("cadri init", err)

    def test_show_prints_one_local_session(self):
        code, out, err = self.cadri("show", "thread-1")
        self.assertEqual(code, 0, err)
        self.assertIn("hello from the session", out)
        code, _out, err = self.cadri("show", "missing-thread")
        self.assertEqual(code, 1)
        self.assertIn("no local session missing-thread", err)
        self.assertIn("cadri discover", err)

    def test_uninstall_removes_the_hooks_init_wrote(self):
        self.assertEqual(self.init()[0], 0)
        code, out, err = self.cadri("uninstall")
        self.assertEqual(code, 0, err)
        self.assertIn("Claude Code plugin", out)
        self.assertIn("Cursor plugin", out)
        self.assertIn("Memory books stay", out)
        settings = self.user_home / ".claude" / "settings.json"
        text = settings.read_text(encoding="utf-8") if settings.is_file() else ""
        self.assertNotIn("cadri", text)
        self.assertFalse((self.user_home / ".cursor" / "plugins" / "local" / "cadri").exists())

    def test_init_without_git_does_not_name_a_skill_yet(self):
        bk.git_ready.cache_clear()
        self.addCleanup(bk.git_ready.cache_clear)
        with mock.patch("cadri.memory.books.shutil.which", return_value=None):
            code, out, err = self.init()
        self.assertEqual(code, 0, err)
        self.assertIn("git is not installed", out)
        self.assertIn("Next: clone both books", out)
        self.assertIn("cadri memory clone", out)
        self.assertNotIn("Next: follow the cadri-memory-seed", out)
        self.assertIn("uploaded 1 sessions", out)

    def test_init_in_an_unlinked_repo_clones_personal_and_asks_to_link(self):
        repo = self.tmp / "unlinked"
        repo.mkdir()
        run_git(repo, "init", "--quiet", "-b", "main")
        previous = Path.cwd()
        os.chdir(repo)
        self.addCleanup(os.chdir, previous)
        code, out, err = self.cadri("init", "--url", self.server.url)
        self.assertEqual(code, 0, err + out)
        self.assertIn("uploaded 1 sessions", out)
        self.assertIn("Memory: cloned your personal book", out)
        self.assertIn("not linked to one yet", out)
        self.assertIn("cadri project link --create", out)
        self.assertNotIn("cadri-memory-seed", out)
        self.assertNotIn("clone both books", out)

    def test_init_installs_uploads_clones_and_names_the_seed_skill(self):
        code, out, err = self.init()
        self.assertEqual(err, "", err)
        self.assertEqual(code, 0, out)
        self.assertIn("Agents on this machine: Claude Code, Cursor", out)
        self.assertIn("Claude Code: hooks in", out)
        self.assertIn("Cursor: plugin at", out)
        self.assertIn("agent login", out)
        self.assertIn("Uploading 1 sessions", out)
        self.assertIn("uploaded 1 sessions", out)
        self.assertIn("Claude Code 1", out)
        self.assertIn("Memory: cloned", out)
        self.assertIn("Books stay empty until seeding", out)
        self.assertIn("Next: follow the cadri-memory-seed skill.", out)
        self.assertNotIn("cadri-memory-join", out)

        settings = (self.user_home / ".claude" / "settings.json").read_text(encoding="utf-8")
        self.assertIn("hook ", settings)
        self.assertIn("--harness claude", settings)
        hooks = self.user_home / ".cursor" / "plugins" / "local" / "cadri" / "hooks" / "hooks.json"
        self.assertTrue(hooks.is_file(), hooks)
        skills = self.user_home / ".claude" / "skills"
        self.assertEqual(sorted(path.name for path in skills.iterdir()), sorted(cli_shipped_skills()))

        [upload] = self.server.requests_to("/api/sessions")
        self.assertEqual(upload["body"]["thread_id"], "thread-1")
        self.assertEqual(upload["body"]["hook_event"], "backfill")
        self.assertEqual(upload["body"]["harness"], "claude_code")
        self.assertIn("hello from the session", upload["body"]["content"])
        cloned = bk.Book(self.server.url, "org1", "u1", "team", project_id=self.project_id)
        self.assertTrue((cloned.path / "MEMORY.md").is_file())


class LocalInitCreatesProject(InitHarness, BooksTestCase):
    def setUp(self):
        super().setUp()
        # Drop the fixture binding so local init must create one.
        projects.save_bindings([])
        self.server.respond(
            "/api/projects",
            (201, {"project_id": "proj_local_auto", "name": "repo", "visibility": "team"}),
        )

    def test_local_init_creates_and_links_a_project_when_unbound(self):
        code, out, err = self.init()
        self.assertEqual(code, 0, err or out)
        self.assertIn("Local init: created project proj_local_auto", out)
        self.assertIn("linked", out)
        self.assertIn("Memory: cloned", out)
        binding = projects.resolve_from_cwd(self.work, url=self.server.url)
        self.assertIsNotNone(binding)
        self.assertEqual(binding["project_id"], "proj_local_auto")
        posts = self.server.requests_to("/api/projects")
        self.assertTrue(posts)
        self.assertEqual(posts[0]["body"]["visibility"], "team")


class LinkJoinsTheTeamsProject(InitHarness, BooksTestCase):
    def setUp(self):
        super().setUp()
        projects.save_bindings([])
        self.server.gets["/api/projects"] = (
            200,
            [{"project_id": self.project_id, "name": "fixture", "visibility": "team", "git_remote": FIXTURE_REMOTE}],
        )

    def assert_linked_to_existing(self, *argv: str) -> None:
        code, out, err = self.cadri("project", "link", *argv)
        self.assertEqual(code, 0, err or out)
        self.assertIn(f"found project {self.project_id}", out)
        self.assertEqual([r for r in self.server.requests_to("/api/projects") if r["method"] == "POST"], [])
        binding = projects.resolve_from_cwd(self.work, url=self.server.url)
        self.assertEqual(binding["project_id"], self.project_id)
        self.assertIn("Next: follow the cadri-memory-seed skill.", out)

    def test_link_without_flags_joins_the_project_for_this_remote(self):
        self.assert_linked_to_existing()

    def test_link_create_joins_instead_of_failing_on_a_taken_remote(self):
        self.assert_linked_to_existing("--create", "--name", "dup", "--visibility", "private")

    def test_link_without_flags_and_no_project_says_how_to_create_one(self):
        self.server.gets["/api/projects"] = (200, [])
        code, _out, err = self.cadri("project", "link")
        self.assertEqual(code, 1)
        self.assertIn("--create", err)


class InitJoinsAnExistingBook(InitHarness, BooksTestCase):
    seed_team = {
        "MEMORY.md": "# Team memory\n\nDeploys happen on Tuesdays.\n",
        "components/billing.md": "---\nname: Billing\ndescription: Rates\n---\n# Billing\n\nRetries.\n",
    }

    def test_init_names_the_join_skill_when_the_team_book_has_a_lesson(self):
        code, out, err = self.init()
        self.assertEqual(code, 0, err)
        self.assertIn("The team book already has memories", out)
        self.assertIn("Your personal book starts empty.", out)
        self.assertIn("Next: follow the cadri-memory-join skill.", out)
        self.assertNotIn("cadri-memory-seed", out)


class LocalEngineTests(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        self.previous_home = os.environ.get("HOME")
        os.environ["HOME"] = str(self.tmp)
        self.addCleanup(self.restore_home)

    def restore_home(self):
        if self.previous_home is None:
            os.environ.pop("HOME", None)
        else:
            os.environ["HOME"] = self.previous_home

    def test_database_matches_scripts_run(self):
        repo = Path("/tmp/cadri")
        self.assertEqual(cli.local_engine_db(repo), repo / "engine" / "data" / "transcripts.db")

    def test_an_engine_that_is_already_up_is_left_alone(self):
        with mock.patch.object(cli, "_curl_status", return_value=0), mock.patch.object(cli.subprocess, "run") as run:
            cli.start_local_engine()
        run.assert_not_called()

    def test_a_busy_port_does_not_start_a_second_engine(self):
        with mock.patch.object(cli, "_curl_status", side_effect=[22, 0]):
            with self.assertRaises(cli.CliError) as raised:
                cli.start_local_engine()
        self.assertIn("Port 8080 is in use", str(raised.exception))

    def test_start_engine_uses_the_scripts_run_database_and_waits(self):
        curls = iter([7, 7, 7, 0])
        started: list[list[str]] = []

        def run(cmd, **_kwargs):
            started.append(cmd)
            return subprocess.CompletedProcess(cmd, 0, stdout="42\n", stderr="")

        with (
            mock.patch.object(cli, "_curl_status", side_effect=lambda _url: next(curls)),
            mock.patch.object(cli.subprocess, "run", side_effect=run),
            mock.patch.object(cli.time, "sleep"),
            mock.patch.object(cli.time, "monotonic", side_effect=[0, 1, 2]),
        ):
            cli.start_local_engine()
        db = cli.local_engine_db(cli.PLUGIN_ROOT.parent)
        self.assertIn(f'CADRI_DB="{db}"', started[0][2])
        self.assertNotIn(".cadri/transcripts.db", started[0][2])
        self.assertTrue(db.parent.is_dir())


def cli_shipped_skills() -> tuple[str, ...]:
    from cadri.install.bundles import SHIPPED_SKILLS

    return SHIPPED_SKILLS
