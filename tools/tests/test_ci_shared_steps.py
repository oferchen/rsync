"""Guards that keep common CI operations in one place.

Copied CI steps drift apart: each copy gets its own fixes, and some miss them.
These cases are checked here:

- Building upstream rsync went through eight hand-copied cache, fetch and build
  sequences. Four of their cache keys ignored the tarball pins, so a re-pinned
  release kept using the old build, and the benchmarks configured upstream
  with flags of their own. The build-upstream-rsync action is now the only
  place that builds or caches upstream rsync.
- Installing APT packages was a cache step plus a hand-written verify step,
  copied eight times, and a dozen more steps ran apt-get directly, skipping
  the dpkg check. The apt-packages action and ensure_apt_packages.sh are now
  the only ways in.
- Rust caches were saved from every ref. A pull request's entries can be
  restored only by that pull request, yet they count against the 10 GB
  repository cap, and they pushed master's entries out (issue #9007). The
  rust-cache action is now the only place Swatinem/rust-cache runs, and it
  saves only from refs/heads/master.
- Third-party actions were pinned to different commits in different files,
  because Dependabot only scanned .github/workflows and the composite actions'
  pins lagged months behind.
- `rsync --version | head` closes the pipe early. rsync 3.5.3 reports the
  failed write and exits 13, which stopped the macOS interop job the day
  Homebrew shipped it. Version and help text must be read to the end.
- The Windows jobs of ci.yml use the ci-setup-linux action, which downloaded
  cargo-nextest anew in every job. One failed download failed the job before
  anything was built. On Windows it now comes from the cached install.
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
RUST_CACHE_ACTION = GITHUB / "actions" / "rust-cache" / "action.yml"
SETUP_ACTION = GITHUB / "actions" / "ci-setup-linux" / "action.yml"
RUST_CACHE_USES = "./.github/actions/rust-cache"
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

    def test_only_the_rust_cache_action_runs_swatinem_rust_cache(self) -> None:
        offenders = [
            f"{path.relative_to(REPO)}: {step.get('name')}"
            for path in _yaml_files() if path != RUST_CACHE_ACTION
            for step in _steps(yaml.safe_load(path.read_text()) or {})
            if str(step.get("uses", "")).startswith("Swatinem/rust-cache")
        ]
        self.assertEqual(offenders, [], f"use {RUST_CACHE_USES}")

    def test_the_rust_cache_action_saves_only_from_master(self) -> None:
        step = next(s for s in yaml.safe_load(RUST_CACHE_ACTION.read_text())["runs"]["steps"]
                    if str(s.get("uses", "")).startswith("Swatinem/rust-cache"))
        # A pull request ref cannot restore another ref's entries, so saving
        # there only evicts master's entries. A caller's save-if: 'false'
        # still turns saving off on master too.
        self.assertEqual(step["with"].get("save-if"),
                         "${{ inputs.save-if == 'true' && github.ref == 'refs/heads/master' }}")

    def test_the_rust_cache_action_forwards_what_its_callers_pass(self) -> None:
        action = yaml.safe_load(RUST_CACHE_ACTION.read_text())
        declared = set(action["inputs"])
        forwarded = next(s for s in action["runs"]["steps"]
                         if str(s.get("uses", "")).startswith("Swatinem/rust-cache"))["with"]
        dropped = sorted(name for name in declared if f"inputs.{name}" not in str(forwarded.get(name)))
        self.assertEqual(dropped, [], "every input must reach Swatinem/rust-cache")
        # An input the action does not declare is ignored with only a warning,
        # so a caller would silently lose it.
        undeclared = sorted(
            f"{path.relative_to(REPO)}: {step.get('name')}: {name}"
            for path in _yaml_files()
            for step in _steps(yaml.safe_load(path.read_text()) or {})
            if step.get("uses") == RUST_CACHE_USES
            for name in (step.get("with") or {}) if name not in declared
        )
        self.assertEqual(undeclared, [], "declare the input in the rust-cache action")

    def test_each_third_party_action_has_one_pin(self) -> None:
        pins: dict[str, set[str]] = defaultdict(set)
        for path in _yaml_files():
            for action, sha in PIN.findall(path.read_text()):
                pins[action].add(sha)
        self.assertTrue(pins, "the scan found no pinned actions")
        drift = {a: sorted(s) for a, s in pins.items() if len(s) > 1}
        self.assertEqual(drift, {}, "pin every use of an action to the same commit")

    def test_the_shared_setup_takes_the_cached_nextest_on_windows(self) -> None:
        doc = yaml.safe_load(SETUP_ACTION.read_text(encoding="utf-8"))
        conditions = {
            step["uses"].split("@")[0]: step["if"]
            for step in _steps(doc)
            if "nextest" in step.get("name", "")
        }
        self.assertEqual(
            conditions,
            {
                "./.github/actions/install-cargo-nextest-windows": (
                    "${{ inputs.install_nextest == 'true' && runner.os == 'Windows' }}"
                ),
                "taiki-e/install-action": (
                    "${{ inputs.install_nextest == 'true' && runner.os != 'Windows' }}"
                ),
            },
        )

    def test_version_and_help_text_is_read_to_the_end(self) -> None:
        early = re.compile(r"--(?:version|help)\b[^|#]*\|\s*(?:head\b|grep\s+-\w*q)")
        for line in ("rsync --version | head -3", "$X --help 2>&1 | grep -q quic"):
            self.assertRegex(line, early)
        found = [
            f"{path.relative_to(REPO)}:{number}: {line.strip()}"
            for path in [*_yaml_files(), *(REPO / "tools" / "ci").glob("*.sh")]
            for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1)
            if not line.lstrip().startswith("#") and early.search(line)
        ]
        self.assertEqual(found, [], "these close the pipe before the program is done")

    def test_dependabot_updates_the_composite_actions(self) -> None:
        config = yaml.safe_load((GITHUB / "dependabot.yml").read_text())
        actions = next(u for u in config["updates"]
                       if u["package-ecosystem"] == "github-actions")
        dirs = actions.get("directories", [actions.get("directory")])
        self.assertIn("/.github/actions/*", dirs)


if __name__ == "__main__":
    unittest.main()
