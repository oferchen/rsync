"""Public files name a GitHub issue or say the thing in words.

The number of an internal task list means nothing to a reader here, and
written with a `#` it points at an unrelated issue.
"""
from __future__ import annotations

import re
import subprocess
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
SCANNED = ("tools", "scripts", ".github")
TASK_NUMBER = re.compile(r"\btasks?[ -]?#?\d{2,}\b", re.I)


class NoInternalTaskNumbersTest(unittest.TestCase):
    def test_the_pattern_finds_each_spelling(self) -> None:
        for number in ("146", "2597"):
            for text in ("task-", "task ", "Task #", "tasks "):
                self.assertRegex(f"see {text}{number} for it", TASK_NUMBER)
        self.assertNotRegex("a task that 12 jobs share, #8423", TASK_NUMBER)

    def test_ci_and_tool_files_have_none(self) -> None:
        names = subprocess.run(["git", "ls-files", "-z", "--", *SCANNED], cwd=REPO,
                               capture_output=True, text=True, check=True).stdout.split("\0")
        files = [REPO / name for name in names if name]
        self.assertGreater(len(files), 100, "the file list is not the repository's")
        found = []
        for path in files:
            if not path.is_file():
                continue
            text = path.read_text(encoding="utf-8", errors="replace")
            found += [f"{path.relative_to(REPO)}:{n}: {line.strip()}"
                      for n, line in enumerate(text.splitlines(), 1)
                      if TASK_NUMBER.search(line)]
        self.assertEqual(found, [], "name the GitHub issue, or say it in words")


if __name__ == "__main__":
    unittest.main()
