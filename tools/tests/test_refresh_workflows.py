"""The weekly pin refresh workflows run on the built-in token.

A stored personal token expires, and both workflows failed every week while
theirs was missing. The built-in token needs no renewal, but it must be granted
the two write scopes the job uses, and it cannot push a workflow file.
"""

from __future__ import annotations

import unittest
from pathlib import Path

import yaml

REPO = Path(__file__).resolve().parents[2]
WORKFLOWS = ("cross-image-refresh.yml", "rust-toolchain-refresh.yml")


class RefreshWorkflowTokenTests(unittest.TestCase):
    def workflows(self):
        for name in WORKFLOWS:
            text = (REPO / ".github/workflows" / name).read_text()
            with self.subTest(workflow=name):
                yield text, yaml.safe_load(text)

    def test_no_stored_secret_is_needed(self) -> None:
        for text, _ in self.workflows():
            self.assertNotIn("secrets.", text)

    def test_the_built_in_token_may_push_and_open_the_pull_request(self) -> None:
        for _, workflow in self.workflows():
            self.assertEqual(
                workflow["permissions"], {"contents": "write", "pull-requests": "write"}
            )

    def test_the_pull_request_step_uses_the_built_in_token(self) -> None:
        for _, workflow in self.workflows():
            steps = workflow["jobs"]["refresh"]["steps"]
            opens = [s for s in steps if "gh pr create" in s.get("run", "")]
            self.assertEqual([s["env"]["GH_TOKEN"] for s in opens], ["${{ github.token }}"])


if __name__ == "__main__":
    unittest.main()
