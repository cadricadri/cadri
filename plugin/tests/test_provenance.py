"""Dates and source sessions come from git, not from dates written into the files."""

from __future__ import annotations

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

import support  # noqa: F401

from cadri.memory import context, provenance, recall


class Book:
    def __init__(self, path: Path, label: str = "team"):
        self.path = path
        self.label = label
        self.base = "http://127.0.0.1:9"
        self.project_id = None

    def sibling(self, name: str) -> Path:
        return self.path.parent / f"{self.path.name}{name}"


def run(cwd: Path, *args: str, env: dict[str, str] | None = None) -> None:
    merged = {**os.environ, **(env or {})}
    subprocess.run(
        ["git", "-c", "user.name=Ada", "-c", "user.email=ada@example.com", *args],
        cwd=cwd,
        check=True,
        capture_output=True,
        text=True,
        env=merged,
    )


def write(root: Path, relative: str, text: str) -> None:
    path = root / relative
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


class ProvenanceTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name) / "team"
        self.root.mkdir()
        run(self.root, "init", "--quiet", "-b", "main")
        write(
            self.root,
            "operations/deploys.md",
            "---\ndescription: How the API is deployed.\n---\n"
            "Deploys happen on Wednesday, before the release cut.\n",
        )
        run(self.root, "add", "operations/deploys.md")
        message = (
            "Deploys happen on Wednesday\n\n"
            "Sources: cursor:7a9e\n"
            "- cursor:7a9e (2026-11-13): the deploy day was corrected\n\n"
            "Cadri-Session-Id: writer-session\n"
        )
        run(
            self.root,
            "commit",
            "--quiet",
            "-m",
            message,
            env={
                "GIT_AUTHOR_DATE": "2026-11-13T12:00:00",
                "GIT_COMMITTER_DATE": "2026-11-13T12:00:00",
            },
        )
        self.book = Book(self.root)

    def test_sources_beat_the_writer_session(self):
        self.assertEqual(provenance.source_from_message("x\n\nSources: cursor:7a9e\nCadri-Session-Id: writer\n"), "cursor:7a9e")
        self.assertEqual(provenance.source_from_message("x\n\nCadri-Session-Id: writer-session\n"), "writer-session")

    def test_blame_annotates_a_search_hit(self):
        text = recall.render([self.book], "Wednesday deploy")
        self.assertIn("operations/deploys.md:", text)
        self.assertRegex(text, r"\(2026-11-13, cursor:7a9e\):")

    def test_the_session_start_tree_shows_the_file_date(self):
        entries = recall.build(self.book)
        self.assertEqual(entries["operations/deploys.md"].get("updated"), "2026-11-13")
        tree = context.tree(self.book, per_dir=12)
        self.assertIn("operations/deploys.md — How the API is deployed. (2026-11-13)", tree)

    def test_a_book_without_git_still_searches(self):
        loose = Path(self.tmp.name) / "loose"
        write(loose, "notes.md", "Payment is authorized before the receipt.\n")
        text = recall.render([Book(loose)], "authorized payment")
        self.assertIn("[team] ", text)
        self.assertIn("notes.md:1:", text)
        self.assertNotIn("notes.md:1 (", text)


if __name__ == "__main__":
    unittest.main()
