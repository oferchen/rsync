"""Tests for tools/dev: the pre-push gate runner and the mutation checker.

The gate runner exists so one pass reports every broken gate; the tests pin
that a failure never stops later gates and that a gate which could not run is
never counted as passed.  The mutation checker exists to prove tests can fail;
the tests pin that a surviving mutant fails the run and that the source file
is always restored.
"""

from __future__ import annotations

import contextlib
import io
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from tools.dev import gates, mutate


def quiet(fn, *args):
    with contextlib.redirect_stdout(io.StringIO()):
        return fn(*args)


class GateListTest(unittest.TestCase):
    def names(self, **kwargs):
        defaults = dict(crates=[], filter_expr=None, windows_gnu=True, upstream_tree=Path("/"))
        return [g.name for g in gates.build_gates(**{**defaults, **kwargs})]

    def test_windows_gnu_clippy_is_on_by_default(self):
        self.assertIn("clippy-windows-gnu", self.names())
        self.assertNotIn("clippy-windows-gnu", self.names(windows_gnu=False))

    def test_nextest_runs_only_when_asked_and_after_building_the_binary(self):
        self.assertNotIn("nextest", self.names())
        names = self.names(crates=["engine"])
        self.assertLess(names.index("build-bin"), names.index("nextest"))

    def test_nextest_targets_the_named_crates_or_the_workspace(self):
        built = gates.build_gates(["engine", "core"], None, False, Path("/"))
        self.assertEqual(built[-1].argv[-4:], ("-p", "engine", "-p", "core"))
        filtered = gates.build_gates([], "test(/x/)", False, Path("/"))
        self.assertIn("--workspace", filtered[-1].argv)
        self.assertEqual(filtered[-1].argv[-2:], ("-E", "test(/x/)"))

    def test_surface_diff_is_skipped_without_the_upstream_tree(self):
        with tempfile.TemporaryDirectory() as tmp:
            missing = Path(tmp) / "absent"
            gate = next(g for g in gates.build_gates([], None, True, missing) if g.name == "surface-diff")
        self.assertIn(str(missing), gate.skip_reason)


class NoDefaultFeaturesClippyTest(unittest.TestCase):
    """The no-default-features clippy gate must check what the CI job checks.

    The job in ci.yml loops over its own crate list; if the gate's list drifts
    from it, a crate CI lints is never linted before a push, and the PR goes red
    on a finding the gates reported clean (#9020).
    """

    WORKFLOW = gates.ROOT / ".github/workflows/ci.yml"

    def ci_step(self) -> str:
        text = self.WORKFLOW.read_text()
        job = re.search(r"^  clippy-no-default-features:\n(.*?)(?=^  [\w-]+:\n)", text, re.M | re.S)
        self.assertIsNotNone(job, "ci.yml has no clippy-no-default-features job")
        return job.group(1)

    def test_one_gate_per_named_crate_after_the_other_clippy_gates(self):
        names = [g.name for g in gates.build_gates([], None, True, Path("/"), ndf_crates=["core", "engine"])]
        self.assertEqual(names[names.index("clippy-windows-gnu") + 1:][:2],
                         ["clippy-ndf:core", "clippy-ndf:engine"])
        self.assertFalse(any(n.startswith("clippy-ndf:") for n in
                             (g.name for g in gates.build_gates([], None, True, Path("/")))))

    def test_the_gate_runs_the_ci_command_and_denies_warnings(self):
        command = re.search(r"cargo clippy ([^;\n]+?); then", self.ci_step())
        self.assertIsNotNone(command, "the CI step no longer runs `cargo clippy ...; then`")
        ci_args = command.group(1).replace('"${crate}"', "CRATE").split()
        argv = gates.no_default_features_clippy("CRATE").argv
        self.assertEqual(argv[:2], ("cargo", "clippy"))
        self.assertEqual(sorted(argv[2:-3]), sorted(ci_args))
        self.assertEqual(argv[-3:], gates.CLIPPY_DENY)

    def test_the_gate_and_the_ci_job_list_the_same_crates(self):
        missing = [tool for tool in ("cargo", "jq") if shutil.which(tool) is None]
        if missing:
            message = f"needs {', '.join(missing)} on PATH"
            if os.environ.get("CI") == "true":
                self.fail(f"{message}; the tools unit tests job must provide it")
            self.skipTest(message)
        source = re.search(r"for crate in \$\((.+?)\); do", self.ci_step())
        self.assertIsNotNone(source, "the CI step no longer loops `for crate in $(...)`")
        listed = subprocess.run(("bash", "-c", f"set -euo pipefail; {source.group(1)}"),
                                cwd=gates.ROOT, capture_output=True, text=True, check=True).stdout
        self.assertEqual(sorted(listed.split()), gates.workspace_crates())


class TestBinariesBuildTest(unittest.TestCase):
    """A package-scoped test run must first build every binary its tests spawn.

    `cargo nextest run -p transfer` builds neither `oc-rsync` nor the
    `test-support` remote-shell stubs.  A test that finds its stub missing
    prints a SKIP line and passes, so a build step that leaves the stubs out
    reports the remote-shell tests green without running them.
    """

    WORKFLOW = gates.ROOT / ".github/workflows/_test-features.yml"

    def test_the_build_covers_the_binary_and_the_test_support_stubs(self):
        build = gates.TEST_BINARIES_BUILD
        packages = {build[i + 1] for i, arg in enumerate(build) if arg == "-p"}
        self.assertEqual(packages, {"bin", "test-support"})
        self.assertIn("--bins", build)
        self.assertNotIn("--bin", build, "naming one binary leaves the other stubs unbuilt")

    def test_the_gate_runs_that_build_before_nextest(self):
        built = gates.build_gates(["transfer"], None, False, Path("/"))
        gate = next(g for g in built if g.name == "build-bin")
        self.assertEqual(gate.argv[:len(gates.TEST_BINARIES_BUILD)], gates.TEST_BINARIES_BUILD)

    def test_every_feature_matrix_build_step_runs_the_same_build(self):
        steps = re.findall(r"if: matrix(?:\.row)?\.needs_bin\n\s+run: (.+)", self.WORKFLOW.read_text())
        self.assertEqual(len(steps), 2, "expected the cross-OS and the Linux matrix build steps")
        for command in steps:
            self.assertEqual(tuple(command.split()), gates.TEST_BINARIES_BUILD)


class GateRunTest(unittest.TestCase):
    def test_a_failure_does_not_stop_later_gates(self):
        ran = []
        plan = [gates.Gate("a", ("a",)), gates.Gate("b", ("b",)), gates.Gate("c", ("c",))]
        outcomes = quiet(gates.run_gates, plan, lambda g: ran.append(g.name) or (1 if g.name == "a" else 0))
        self.assertEqual(ran, ["a", "b", "c"])
        self.assertEqual([o.status for o in outcomes], ["FAIL", "ok", "ok"])
        self.assertEqual(gates.exit_code(outcomes), 1)

    def test_a_skipped_gate_is_not_run_and_not_counted_as_passed(self):
        ran = []
        plan = [gates.Gate("x", ("x",), "needs a tree"), gates.Gate("y", ("y",))]
        outcomes = quiet(gates.run_gates, plan, lambda g: ran.append(g.name) or 0)
        self.assertEqual(ran, ["y"])
        self.assertEqual(gates.summary(outcomes), "1 passed, 0 failed, 1 skipped")
        self.assertEqual(gates.exit_code(outcomes), 0)


class MutateTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.source = self.root / "lib.rs"
        self.source.write_text("fn f() -> u8 { 1 }\n")

    def spec(self, body: str) -> list[mutate.Mutant]:
        path = self.root / "spec.toml"
        path.write_text(body)
        return mutate.load_spec(path, self.root)

    def mutant(self, old="{ 1 }", new="{ 2 }"):
        return self.spec(f'nextest = ["-p", "x"]\n[[mutant]]\nname = "m"\nfile = "lib.rs"\n'
                         f'old = "{old}"\nnew = "{new}"\n')

    def test_verdicts_follow_the_nextest_exit_codes(self):
        self.assertEqual(mutate.verdict(0), "SURVIVED")
        self.assertEqual(mutate.verdict(100), "KILLED")
        self.assertEqual(mutate.verdict(101), "BUILD-FAILED")
        self.assertEqual(mutate.verdict(4), "ERROR(exit 4)")

    def test_the_test_run_sees_the_mutation_and_the_source_is_restored(self):
        seen = []
        results = quiet(mutate.run_mutants, self.mutant(), lambda args, label: seen.append(self.source.read_text()) or 100)
        self.assertEqual(seen, ["fn f() -> u8 { 2 }\n"])
        self.assertEqual(results, {"m": "KILLED"})
        self.assertEqual(self.source.read_text(), "fn f() -> u8 { 1 }\n")

    def test_the_source_is_restored_when_the_runner_raises(self):
        def boom(args, label):
            raise KeyboardInterrupt

        with self.assertRaises(KeyboardInterrupt):
            quiet(mutate.run_mutants, self.mutant(), boom)
        self.assertEqual(self.source.read_text(), "fn f() -> u8 { 1 }\n")

    def test_the_spawned_binaries_are_rebuilt_before_every_test_run(self):
        """Nextest does not rebuild `oc-rsync` for a package-scoped run.

        Without the build, a test that spawns the binary runs the unmutated
        program, so a mutant in code linked into it survives or is "killed"
        only by the stale-binary check - either way the verdict proves nothing.
        """
        ran = []
        rc = mutate.build_then_test(["-p", "x"], lambda argv: ran.append(tuple(argv)) or 0)
        self.assertEqual(rc, 0)
        self.assertEqual(ran[0], (*gates.TEST_BINARIES_BUILD, "--all-features"))
        self.assertEqual(ran[1][:3], ("cargo", "nextest", "run"))
        self.assertEqual(ran[1][-2:], ("-p", "x"))
        self.assertEqual(len(ran), 2)

    def test_a_failed_build_is_never_scored_by_tests_of_stale_binaries(self):
        ran = []
        rc = mutate.build_then_test(["-p", "x"], lambda argv: ran.append(argv) or 101)
        self.assertEqual(mutate.verdict(rc), "BUILD-FAILED")
        self.assertEqual(len(ran), 1)

    def test_each_mutant_keeps_its_own_log_of_what_failed(self):
        """A KILLED verdict must be traceable to the failing assertion."""
        labels = []
        mutants = self.spec('nextest = ["-p", "x"]\n'
                            '[[mutant]]\nname = "same name"\nfile = "lib.rs"\nold = "{ 1 }"\nnew = "{ 2 }"\n'
                            '[[mutant]]\nname = "same name"\nfile = "lib.rs"\nold = "u8"\nnew = "u16"\n')
        quiet(mutate.run_mutants, mutants, lambda args, label: labels.append(label) or 100)
        logs = [mutate.log_path(self.root, label) for label in labels]
        self.assertEqual(len(set(logs)), 2)
        self.assertEqual(logs[0].name, "01-same-name.log")

        log = mutate.log_path(self.root, "probe")
        say = [sys.executable, "-c", "import sys; print('assertion text'); sys.exit(100)"]
        self.assertEqual(mutate.run_child(say, cwd=self.root, log=log), 100)
        self.assertIn("assertion text", log.read_text().splitlines())
        self.assertIn("== exit 100", log.read_text().splitlines())

    def test_the_build_and_the_tests_of_one_mutant_share_its_log(self):
        logs = []
        check = mutate.logging_check(self.root / "logs", lambda argv, log: logs.append(log) or 0)
        self.assertEqual(check(["-p", "x"], "01-m"), 0)
        self.assertEqual(logs, [self.root / "logs/01-m.log"] * 2)
        self.assertTrue(logs[0].is_file())

    def test_an_anchor_must_match_exactly_once(self):
        with self.assertRaisesRegex(mutate.SpecError, "matches 0 times"):
            mutate.apply(self.mutant(old="{ 9 }")[0], self.source.read_text())
        with self.assertRaisesRegex(mutate.SpecError, "matches 2 times"):
            mutate.apply(self.mutant(old="fn ")[0], self.source.read_text() + "fn g() {}\n")

    def test_a_mutant_without_nextest_arguments_is_rejected(self):
        with self.assertRaisesRegex(mutate.SpecError, "no nextest arguments"):
            self.spec('[[mutant]]\nname = "m"\nfile = "lib.rs"\nold = "1"\nnew = "2"\n')

    def test_a_mutated_run_leaves_no_bytecode_for_a_later_import(self):
        """A same-length Python mutant must not outlive its restore as a .pyc.

        The restored file gets the mutated file's mtime back, which is what a
        restore inside the same second does: size and mtime then match the
        mutant's, so only the absence of its .pyc keeps the next import honest.
        """
        module = self.root / "tiny.py"
        module.write_text("VALUE = 1\n")
        mutants = self.spec('nextest = ["-p", "x"]\n[[mutant]]\nname = "m"\nfile = "tiny.py"\n'
                            'old = "VALUE = 1"\nnew = "VALUE = 2"\n')
        probe = "import sys, tiny; sys.exit(100 if tiny.VALUE == 2 else 0)"
        stamps = []

        def run(args, label):
            stamps.append(module.stat().st_mtime_ns)
            return mutate.run_child([sys.executable, "-c", probe], cwd=self.root)

        results = quiet(mutate.run_mutants, mutants, run)
        os.utime(module, ns=(stamps[0], stamps[0]))
        env = {k: v for k, v in os.environ.items()
               if k not in ("PYTHONDONTWRITEBYTECODE", "PYTHONPYCACHEPREFIX")}
        later = subprocess.run([sys.executable, "-c", "import tiny; print(tiny.VALUE)"],
                               cwd=self.root, env=env, capture_output=True, text=True, check=True)
        self.assertEqual(results, {"m": "KILLED"})
        self.assertEqual(later.stdout.strip(), "1")


if __name__ == "__main__":
    unittest.main()
