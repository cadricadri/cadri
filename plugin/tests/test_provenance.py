"""Dates and source sessions come from git, not from dates written into the files."""

from __future__ import annotations

import os
import subprocess
import tempfile
import time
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


# Session-start and search sit on the prompt path. These sizes match a working team
# book; the budgets are "the user should not notice." Run with:
#   CADRI_BENCH=1 python -m unittest tests.test_provenance.ProvenanceBench -v
FILES = 80
HITS = 9
# Budgets leave headroom over a quiet local run (about 15 ms cold build, 60 ms
# for nine blames). Fail when something on the prompt path gets several times slower.
BUILD_COLD_MS = 100
BUILD_WARM_MS = 20
FILE_DATES_MS = 50
# Nine files blamed in parallel plus one commit-message fetch (~28 ms local).
RENDER_MS = 45
LINE_INFO_MS = 30
# Many lines in one file should stay near a single git blame (~14 ms local).
SAME_FILE_HITS = 9
SAME_FILE_MS = 35


@unittest.skipUnless(os.environ.get("CADRI_BENCH"), "set CADRI_BENCH=1 to run")
class ProvenanceBench(unittest.TestCase):
    """Times provenance on the session-start and search hot paths."""

    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.TemporaryDirectory()
        cls.root = Path(cls.tmp.name) / "team"
        cls.root.mkdir()
        run(cls.root, "init", "--quiet", "-b", "main")
        paths: list[str] = []
        for index in range(FILES):
            relative = f"components/svc-{index // 10}/gotchas-{index}.md"
            write(
                cls.root,
                relative,
                "---\ndescription: Gotchas for this service.\n---\n"
                f"Unique token token{index} lives here so search can find this file.\n"
                "Deploys need a freeze notice before the cut.\n",
            )
            paths.append(relative)
        run(cls.root, "add", "-A")
        run(
            cls.root,
            "commit",
            "--quiet",
            "-m",
            "Seed gotchas\n\nSources: cursor:bench1\n\nCadri-Session-Id: bench-session\n",
            env={
                "GIT_AUTHOR_DATE": "2026-11-13T12:00:00",
                "GIT_COMMITTER_DATE": "2026-11-13T12:00:00",
            },
        )
        cls.book = Book(cls.root)
        cls.paths = paths

    @classmethod
    def tearDownClass(cls):
        cls.tmp.cleanup()

    def _ms(self, started: float) -> float:
        return (time.perf_counter() - started) * 1000

    def test_file_dates_for_a_full_book(self):
        # Warm the OS cache once, then time the call the index uses.
        provenance.file_dates(self.book, self.paths)
        started = time.perf_counter()
        found = provenance.file_dates(self.book, self.paths)
        ms = self._ms(started)
        print(f"\nfile_dates ({FILES} files): {ms:.1f} ms")
        self.assertEqual(len(found), FILES)
        self.assertLess(ms, FILE_DATES_MS, f"file_dates took {ms:.1f} ms")

    def test_index_build_cold_and_warm(self):
        sibling = self.book.sibling(".index.json")
        sibling.unlink(missing_ok=True)
        started = time.perf_counter()
        cold = recall.build(self.book)
        cold_ms = self._ms(started)
        print(f"\nrecall.build cold ({FILES} files): {cold_ms:.1f} ms")
        self.assertEqual(len(cold), FILES)
        self.assertTrue(all(entry.get("updated") for entry in cold.values()))
        self.assertLess(cold_ms, BUILD_COLD_MS, f"cold build took {cold_ms:.1f} ms")

        started = time.perf_counter()
        warm = recall.build(self.book)
        warm_ms = self._ms(started)
        print(f"recall.build warm ({FILES} files): {warm_ms:.1f} ms")
        self.assertEqual(len(warm), FILES)
        self.assertLess(warm_ms, BUILD_WARM_MS, f"warm build took {warm_ms:.1f} ms")

    def test_search_render_blames_a_handful_of_hits(self):
        # Prompt words that each hit a different file, the way a real search spreads.
        prompt = " ".join(f"token{index}" for index in range(HITS))
        # Warm git once.
        recall.render([self.book], prompt)
        started = time.perf_counter()
        text = recall.render([self.book], prompt)
        ms = self._ms(started)
        print(f"\nrecall.render ({HITS} blamed hits): {ms:.1f} ms")
        self.assertGreaterEqual(text.count("cursor:bench1"), 1)
        self.assertLess(ms, RENDER_MS, f"render took {ms:.1f} ms")

    def test_one_line_blame(self):
        relative = self.paths[0]
        provenance.line_info(self.book, relative, 4)
        started = time.perf_counter()
        info = provenance.line_info(self.book, relative, 4)
        ms = self._ms(started)
        print(f"\nline_info (1 line): {ms:.1f} ms")
        self.assertIsNotNone(info)
        self.assertLess(ms, LINE_INFO_MS, f"line_info took {ms:.1f} ms")

    def test_many_lines_in_one_file_share_a_blame(self):
        relative = "components/batch/many-lines.md"
        write(
            self.root,
            relative,
            "---\ndescription: Many lines in one file.\n---\n"
            + "\n".join(f"batch line {index}" for index in range(1, SAME_FILE_HITS + 1))
            + "\n",
        )
        run(self.root, "add", relative)
        run(self.root, "commit", "--quiet", "-m", "More lines\n\nSources: cursor:bench2\n")
        locations = [(relative, line) for line in range(4, 4 + SAME_FILE_HITS)]
        provenance.line_infos(self.book, locations)
        started = time.perf_counter()
        found = provenance.line_infos(self.book, locations)
        ms = self._ms(started)
        print(f"\nline_infos ({SAME_FILE_HITS} lines, 1 file): {ms:.1f} ms")
        self.assertEqual(len(found), SAME_FILE_HITS)
        self.assertLess(ms, SAME_FILE_MS, f"same-file line_infos took {ms:.1f} ms")


if __name__ == "__main__":
    unittest.main()
