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
  windows-gnu clippy gate. Output goes to `target/gates.log` (`--log PATH`).
- `mutate.py SPEC.toml` - proves named tests fail when a fix is reverted. Each
  mutant replaces one unique text anchor, runs nextest and restores the file's
  original bytes. A baseline run must pass first (`--no-baseline` skips it when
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
