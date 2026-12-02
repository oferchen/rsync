"""Guards that keep common CI operations in one place.

Copied CI steps drift apart: each copy gets its own fixes, and some miss them.
Two cases are checked here:

- Building upstream rsync went through eight hand-copied cache, fetch and build
  sequences. Four of their cache keys ignored the tarball pins, so a re-pinned
  release kept using the old build. The build-upstream-rsync action is now the
  only place that caches the harness's upstream install.
- Third-party actions were pinned to different commits in different files,
  because Dependabot only scanned .github/workflows and the composite actions'
  pins lagged months behind.
"""

from __future__ import annotations

import re
import unittest
from collections import defaultdict
from pathlib import Path

import yaml

REPO = Path(__file__).resolve().parents[2]
GITHUB = REPO / ".github"
BUILD_ACTION = GITHUB / "actions" / "build-upstream-rsync" / "action.yml"
PIN = re.compile(r"uses:\s*([\w.-]+/[\w./-]+)@([0-9a-f]{40})")


def _yaml_files() -> list[Path]:
    return sorted(p for p in GITHUB.rglob("*.yml") if p.is_file())


def _steps(doc: dict) -> list[dict]:
    if "runs" in doc:
        return doc["runs"].get("steps", [])
    return [s for job in (doc.get("jobs") or {}).values() for s in job.get("steps", [])]


class SharedStepTests(unittest.TestCase):
    def test_only_the_build_action_caches_the_upstream_install(self) -> None:
        offenders = []
        for path in _yaml_files():
            if path == BUILD_ACTION or path.name == "dependabot.yml":
                continue
            for step in _steps(yaml.safe_load(path.read_text()) or {}):
                cached = str((step.get("with") or {}).get("path", ""))
                if str(step.get("uses", "")).startswith("actions/cache") and \
                        "target/interop/upstream-install" in cached:
                    offenders.append(f"{path.relative_to(REPO)}: {step.get('name')}")
        self.assertEqual(offenders, [],
                         "use ./.github/actions/build-upstream-rsync instead of a "
                         "workflow-local cache of the upstream build")

    def test_the_build_cache_key_covers_the_pins_and_the_harness(self) -> None:
        key = next(s["with"]["key"] for s in yaml.safe_load(BUILD_ACTION.read_text())
                   ["runs"]["steps"] if s.get("id") == "cache")
        self.assertIn("tools/ci/upstream-tarballs.sha256", key)
        self.assertIn("tools/ci/run_interop.sh", key)

    def test_each_third_party_action_has_one_pin(self) -> None:
        pins: dict[str, set[str]] = defaultdict(set)
        for path in _yaml_files():
            for action, sha in PIN.findall(path.read_text()):
                pins[action].add(sha)
        self.assertTrue(pins, "the scan found no pinned actions")
        drift = {a: sorted(s) for a, s in pins.items() if len(s) > 1}
        self.assertEqual(drift, {}, "pin every use of an action to the same commit")

    def test_dependabot_updates_the_composite_actions(self) -> None:
        config = yaml.safe_load((GITHUB / "dependabot.yml").read_text())
        actions = next(u for u in config["updates"]
                       if u["package-ecosystem"] == "github-actions")
        dirs = actions.get("directories", [actions.get("directory")])
        self.assertIn("/.github/actions/*", dirs)


if __name__ == "__main__":
    unittest.main()
