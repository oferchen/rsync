# tools

Scripts used to build, check, measure and debug oc-rsync. Every script takes
`--help`. Python scripts need Python 3.11 or later and only the standard
library; tests for them live in `tests/` and run through
`bash tools/ci/run_tools_tests.sh`.

| Directory | Contents |
|-----------|----------|
| `ci/` | Scripts the CI workflows run: gates, interop harnesses, matrix generators. |
| `ci_diag/` | Reading CI state from the command line through `gh` (see below). |
| `dev/` | Local development checks (see below). |
| `bench/` | Benchmark drivers. |
| `oracle/` | Byte-level comparisons against upstream rsync. |
| `audit/` | Code audits: `unsafe` SAFETY comments, `#[must_use]`. |
| `parity/` | Option parity matrix against upstream. |
| `cross/` | Cross-compilation helpers (zig linker wrappers). |
| `dhat-profile/` | Heap profiling harness. |
| `tests/` | Unit tests for the Python tools. |

## dev

- `gates.py` - runs every pre-push gate from `CONTRIBUTING.md` in one pass. A
  failing gate never stops the rest; a gate that cannot run here (the surface
  diff without the upstream tree) is reported as SKIPPED, not as passed.
  `-p <crate>` / `-E <filter>` add a nextest run; `--no-windows-gnu` skips the
  windows-gnu clippy gate. Clippy also runs on each workspace crate alone with
  `--no-default-features`, mirroring the CI job of that name;
  `--ndf-crate <crate>` (repeatable) limits it to the named crates. Output goes to `target/gates.log` (`--log PATH`).
- `mutate.py SPEC.toml` - proves named tests fail when a fix is reverted. Each
  mutant replaces one unique text anchor, builds `oc-rsync` and the test stub
  binaries (nextest does not rebuild them for a package-scoped run), runs
  nextest and restores the file's original bytes. Each run's output is kept in
  `target/mutate/<NN>-<name>.log` (`--log-dir PATH`): read it to see which
  assertion killed a mutant. A baseline run must pass first (`--no-baseline` skips it when
  the tree is known green). Exits 0 only when every
  mutant is killed. The spec format is in the script's docstring.

## bench

- `ab_compare.py --a OLD --b NEW --src TREE [--mode local|push|pull]` -
  interleaved A/B wall-clock comparison with warm-up rounds dropped, median,
  IQR and delta. `push` and `pull` run through a loopback remote shell.
  `--syscalls` adds `strace -c` counts (Linux).

## oracle

- `wire_tap.py --sender BIN --receiver BIN --flags FLAGS SRC DST OUT` - joins a
  `--server --sender` and a `--server` process directly and saves the bytes the
  sender writes. With a fixed `--checksum-seed`, `cmp` on two captures shows
  whether two senders are wire-identical.

## ci (release)

- `release_kind.py` - classifies a Release-cross run: a tag run publishes and
  must equal `v` plus the workspace version; an `-rcN` suffix (`v0.6.5-rc1`) makes it
  a pre-release; any other run is a dry run at the workspace version.
- `verify_release_assets.py build|published` - compares asset names, not
  counts, with `release_assets.txt`: `build` checks the built files before the
  upload, `published` checks a GitHub release after the tag workflows
  (benchmark files, notes sections, pre-release flag).
- `release_tag_runs.py` - says whether every workflow a tag starts has
  succeeded; Release-verify checks the release only then.

## ci_diag

The repository is taken from `GH_REPO`, or from the checkout's remote.

- `pr_status.py` - one line per open PR: mergeability and pass/fail/pending
  check counts, with failed check names.
- `failure_lines.py --pr N | --run ID | --job ID` - the lines that explain each
  failed job (test failures, panics, compiler errors, cargo-deny advisories with
  their fields). The step scripts GitHub echoes into the log are skipped, so an
  `::error::` in a script's source is not reported; with no key line it prints
  the lines before `Process completed with exit code`.
- `watch_checks.py N...` - waits until no check is pending, printing each new
  failure once; exits 1 if any failed and 2 on `--timeout`.
- `branch_conflicts.py BASE BRANCH...` - files each branch would conflict on,
  from `git merge-tree`, without touching the worktree; `--hunks` prints the
  conflict regions.
