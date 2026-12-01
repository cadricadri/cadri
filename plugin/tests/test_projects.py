"""Project bindings, session filtering, unbound skip, multi-account corner cases."""

from __future__ import annotations

import os
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

from cadri import auth, projects
from cadri.discover.types import SessionRef
from cadri.memory import books as bk


def run_git(cwd: Path, *args: str) -> None:
    import subprocess

    subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True)


class ProjectBookPathTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        home = Path(self.tmp.name) / "home"
        patcher = mock.patch.dict(os.environ, {"CADRI_HOME": str(home), "CADRI_URL": "http://127.0.0.1:8080"})
        patcher.start()
        self.addCleanup(patcher.stop)

    def test_project_team_book_lives_under_the_project_id(self):
        book = bk.Book("http://127.0.0.1:8080", "org1", "u1", "team", project_id="proj_abc")
        root = Path(os.environ["CADRI_HOME"]) / "memory" / "127.0.0.1-8080" / "org1" / "proj_abc"
        self.assertEqual(book.path, root / "team")
        self.assertEqual(book.lock_path, root / "team.lock")
        self.assertTrue(book.remote.endswith("/git/team.git"))
        self.assertNotIn("?", book.remote)
        self.assertEqual(book.query, "?project=proj_abc")

    def test_personal_book_ignores_project(self):
        book = bk.Book("http://127.0.0.1:8080", "org1", "u1", "personal", project_id="proj_abc")
        self.assertIsNone(book.project_id)
        self.assertEqual(book.query, "?scope=personal")
        self.assertTrue(book.remote.endswith("/git/personal.git"))

    def test_team_book_without_project_is_rejected(self):
        with self.assertRaisesRegex(bk.MemoryFailure, "requires a project"):
            bk.Book("http://127.0.0.1:8080", "org1", "u1", "team")

    def test_two_projects_do_not_share_a_team_path(self):
        a = bk.Book("http://127.0.0.1:8080", "org1", "u1", "team", project_id="proj_a")
        b = bk.Book("http://127.0.0.1:8080", "org1", "u1", "team", project_id="proj_b")
        self.assertNotEqual(a.path, b.path)
        self.assertEqual(a.query, "?project=proj_a")
        self.assertEqual(b.query, "?project=proj_b")

    def test_same_user_in_two_orgs_keeps_separate_personal_books(self):
        left = bk.Book("http://127.0.0.1:8080", "org_a", "user_1", "personal")
        right = bk.Book("http://127.0.0.1:8080", "org_b", "user_1", "personal")
        self.assertNotEqual(left.path, right.path)


class SessionFilterTests(unittest.TestCase):
    def test_sessions_matching_root_keeps_only_that_repo(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            one = home / "one"
            two = home / "two"
            one.mkdir()
            two.mkdir()
            run_git(one, "init", "--quiet", "--initial-branch=main")
            run_git(two, "init", "--quiet", "--initial-branch=main")
            refs = [
                SessionRef("cursor", "a", one / "agent-transcripts" / "a.jsonl", time.time()),
                SessionRef("cursor", "b", two / "agent-transcripts" / "b.jsonl", time.time()),
            ]
            with mock.patch("cadri.discover.repos.directory_for_session", side_effect=[one, two]):
                matched = projects.sessions_matching_root(refs, one)
            self.assertEqual([ref.thread_id for ref in matched], ["a"])

    def test_sessions_with_no_directory_hint_are_dropped(self):
        refs = [SessionRef("cursor", "x", Path("/tmp/x.jsonl"), time.time())]
        with mock.patch("cadri.discover.repos.directory_for_session", return_value=None):
            self.assertEqual(projects.sessions_matching_root(refs, Path("/tmp")), [])


class UnboundSkipTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        home = Path(self.tmp.name) / "home"
        patcher = mock.patch.dict(os.environ, {"CADRI_HOME": str(home)})
        patcher.start()
        self.addCleanup(patcher.stop)

    def test_skip_backs_off_reminders(self):
        root = Path(self.tmp.name) / "repo"
        root.mkdir()
        run_git(root, "init", "--quiet", "--initial-branch=main")
        self.assertIsNotNone(projects.unbound_guidance(root))
        projects.mark_unbound_skip(root)
        self.assertIsNone(projects.unbound_guidance(root))
        projects.clear_unbound_skip(root)
        self.assertIsNotNone(projects.unbound_guidance(root))

    def test_binding_clears_unbound_guidance(self):
        root = Path(self.tmp.name) / "repo"
        root.mkdir()
        run_git(root, "init", "--quiet", "--initial-branch=main")
        projects.upsert_binding(
            {
                "project_id": "proj_1",
                "name": "repo",
                "git_root": str(root.resolve()),
                "url": "https://app.cadri.io",
            }
        )
        self.assertIsNone(projects.unbound_guidance(root))

    def test_non_git_cwd_is_not_nagged(self):
        plain = Path(self.tmp.name) / "not-a-repo"
        plain.mkdir()
        self.assertIsNone(projects.unbound_guidance(plain))


class MultiAccountAuthTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        path_home = mock.patch("pathlib.Path.home", return_value=Path(self.tmp.name))
        path_home.start()
        self.addCleanup(path_home.stop)
        mock.patch.dict(os.environ, {"CADRI_HOME": str(Path(self.tmp.name) / ".cadri")}, clear=False).start()

    def test_save_login_stores_accounts_and_use_switches(self):
        base = "https://app.cadri.io"
        auth.save_login(
            base,
            {"access_token": "a1", "refresh_token": "r1", "expires_at": time.time() + 3600},
            {"user_id": "user_a", "org_id": "org_a", "email": "a@example.com"},
        )
        auth.save_login(
            base,
            {"access_token": "a2", "refresh_token": "r2", "expires_at": time.time() + 3600},
            {"user_id": "user_b", "org_id": "org_b", "email": "b@example.com"},
        )
        self.assertEqual(auth.stored_access_token(base, timeout=1), "a2")
        auth.use_account(base, "a@example.com")
        self.assertEqual(auth.stored_access_token(base, timeout=1), "a1")
        rows = auth.list_accounts(base)
        self.assertEqual({row["user_id"] for row in rows}, {"user_a", "user_b"})

    def test_org_id_in_credentials_is_not_an_auth_input(self):
        """Switching accounts only selects a stored token slot; org_id is metadata.

        Server authorization uses the Bearer access token (WorkOS / token auth),
        never a client-supplied org_id string. Knowing someone else's org_id
        without their token grants nothing.
        """
        base = "https://app.cadri.io"
        auth.save_login(
            base,
            {"access_token": "token-a", "refresh_token": "r", "expires_at": time.time() + 3600},
            {"user_id": "user_a", "org_id": "org_victim", "email": "a@example.com"},
        )
        # Attacker cannot "use" an org_id; selector is user id / email only.
        with self.assertRaises(auth.AuthFailure):
            auth.use_account(base, "org_victim")
        headers = auth.auth_headers(base, refresh_timeout=1)
        self.assertEqual(headers.get("Authorization"), "Bearer token-a")
        # CADRI_ACCOUNT overrides active slot by user id, not org id.
        with mock.patch.dict(os.environ, {"CADRI_ACCOUNT": "user_a"}):
            self.assertEqual(auth.stored_access_token(base, timeout=1), "token-a")

    def test_legacy_flat_credentials_still_authorize(self):
        base = "https://app.cadri.io"
        auth.update_entry(
            base,
            {"access_token": "legacy", "refresh_token": "r", "expires_at": time.time() + 3600},
        )
        self.assertEqual(auth.stored_access_token(base, timeout=1), "legacy")
        self.assertEqual(auth.check(base, timeout=1), auth.OK)


class BindingAccountTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        home = Path(self.tmp.name) / "home"
        patcher = mock.patch.dict(os.environ, {"CADRI_HOME": str(home)})
        patcher.start()
        self.addCleanup(patcher.stop)

    def test_bindings_for_different_accounts_do_not_collide_on_same_remote(self):
        projects.upsert_binding(
            {
                "project_id": "proj_personal",
                "name": "app",
                "git_remote": "https://github.com/acme/app",
                "git_root": "/Users/me/personal/app",
                "url": "https://app.cadri.io",
                "org_id": "org_personal",
                "user_id": "user_personal",
            }
        )
        projects.upsert_binding(
            {
                "project_id": "proj_work",
                "name": "app",
                "git_remote": "https://github.com/acme/app",
                "git_root": "/Users/me/work/app",
                "url": "https://app.cadri.io",
                "org_id": "org_work",
                "user_id": "user_work",
            }
        )
        # Same remote replaces prior binding (one machine binding per remote).
        rows = projects.load_bindings()
        remotes = [row.get("git_remote") for row in rows]
        self.assertEqual(remotes.count("https://github.com/acme/app"), 1)
        self.assertEqual(rows[-1]["project_id"], "proj_work")


if __name__ == "__main__":
    unittest.main()
