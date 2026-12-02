"""Guards that keep common CI operations in one place.

Copied CI steps drift apart: each copy gets its own fixes, and some miss them.
Three cases are checked here:

- Building upstream rsync went through eight hand-copied cache, fetch and build
  sequences. Four of their cache keys ignored the tarball pins, so a re-pinned
  release kept using the old build, and the benchmarks configured upstream
  with flags of their own. The build-upstream-rsync action is now the only
  place that builds or caches upstream rsync.
- Installing APT packages was a cache step plus a hand-written verify step,
  copied eight times, and a dozen more steps ran apt-get directly, skipping
  the dpkg check. The apt-packages action and ensure_apt_packages.sh are now
  the only ways in.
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
APT_ACTION = GITHUB / "actions" / "apt-packages" / "action.yml"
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
        # An xxhash build restored into the interop matrix would change the
        # negotiated checksum under every scenario.
        self.assertIn("inputs.xxhash", key)

    def test_upstream_rsync_is_built_only_by_the_harness(self) -> None:
        offenders = [
            f"{path.relative_to(REPO)}: {step.get('name')}"
            for path in _yaml_files()
            for step in _steps(yaml.safe_load(path.read_text()) or {})
            if re.search(r"(?m)^[^#\n]*\./configure\b", str(step.get("run", "")))
        ]
        self.assertEqual(offenders, [],
                         "build upstream rsync with ./.github/actions/build-upstream-rsync "
                         "(run_interop.sh build-only), not a hand-written configure")

    def test_only_the_apt_action_uses_the_apt_cache(self) -> None:
        offenders = [
            f"{path.relative_to(REPO)}: {step.get('name')}"
            for path in _yaml_files() if path != APT_ACTION
            for step in _steps(yaml.safe_load(path.read_text()) or {})
            if str(step.get("uses", "")).startswith("awalsh128/cache-apt-pkgs-action")
        ]
        self.assertEqual(offenders, [], "use ./.github/actions/apt-packages")

    def test_packages_are_installed_only_through_the_checked_script(self) -> None:
        # --download-only only fills the archive cache; it installs nothing.
        offenders = [
            f"{path.relative_to(REPO)}: {step.get('name')}"
            for path in _yaml_files()
            for step in _steps(yaml.safe_load(path.read_text()) or {})
            if re.search(r"(?m)^[^#\n]*apt-get\s+install(?![^\n]*--download-only)", str(step.get("run", "")))
        ]
        self.assertEqual(offenders, [],
                         "install APT packages with tools/ci/ensure_apt_packages.sh "
                         "(or ./.github/actions/apt-packages for a cached install)")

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
