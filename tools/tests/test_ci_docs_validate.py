"""Guard that CI runs the documentation checks.

The validator checks README.md and docs/feature_matrix.md against the
branding metadata in Cargo.toml (version string, binary names, source URL,
cross-compile targets). It ran in no workflow, so it silently rotted until
it failed on master before checking anything. It lives in the rustdoc job
because `xtask docs` first runs the same `cargo doc --workspace --no-deps
--locked` that job already builds, so only the doctests and the checks are
extra work.

The rustdoc job is skipped on documentation-only changes, which are the
changes most likely to break those checks. `--static-only` runs the same
document checks without building anything, in the tools job, which has no
docs-only condition. The environment-reference gate (every `OC_*` name
production code reads has a row, every row is read) runs in the same job.
"""

from __future__ import annotations

import unittest
from pathlib import Path

import yaml

REPO = Path(__file__).resolve().parents[2]
CI_YML = REPO / ".github" / "workflows" / "ci.yml"
JOB = "rustdoc-links"
STATIC_JOB = "tools-tests"
DOC_BUILD = "cargo doc --workspace --no-deps --locked"
VALIDATE = "cargo run --locked -p xtask -- docs --validate"
STATIC = "cargo run --locked -p xtask -- docs --static-only"
ENV_GATE = "python3 tools/ci/env_reference.py gate"


def _commands(step: dict) -> str:
    return "\n".join(line for line in str(step.get("run", "")).splitlines()
                     if not line.lstrip().startswith("#"))


def _job(name: str) -> dict:
    return yaml.safe_load(CI_YML.read_text())["jobs"][name]


def _steps(job: str = JOB) -> list[dict]:
    return _job(job)["steps"]


def _index(needle: str, job: str = JOB) -> int:
    for i, step in enumerate(_steps(job)):
        if any(line.strip() == needle for line in _commands(step).splitlines()):
            return i
    raise AssertionError(f"no step in job {job!r} runs {needle!r}")


class DocsValidateStepTests(unittest.TestCase):
    def test_the_rustdoc_job_runs_the_docs_validator(self) -> None:
        step = _steps()[_index(VALIDATE)]
        self.assertNotIn("continue-on-error", step,
                         "a validator failure must fail the job")
        self.assertNotIn("if", step,
                         "the validator must run whenever the job runs")

    def test_the_validator_reuses_the_rustdoc_build(self) -> None:
        self.assertLess(_index(DOC_BUILD), _index(VALIDATE),
                        "run the validator after the default-features rustdoc "
                        "build so its own `cargo doc` is already fresh")

    def test_the_tools_job_runs_the_static_checks(self) -> None:
        step = _steps(STATIC_JOB)[_index(STATIC, STATIC_JOB)]
        self.assertNotIn("continue-on-error", step,
                         "a static-check failure must fail the job")
        self.assertNotIn("if", step,
                         "the static checks must run whenever the job runs")

    def test_the_tools_job_runs_the_env_reference_gate(self) -> None:
        step = _steps(STATIC_JOB)[_index(ENV_GATE, STATIC_JOB)]
        self.assertNotIn("continue-on-error", step,
                         "an env-reference failure must fail the job")
        self.assertNotIn("if", step,
                         "the env-reference gate must run whenever the job runs")

    def test_the_static_checks_run_on_docs_only_changes(self) -> None:
        job_if = str(_job(STATIC_JOB).get("if", ""))
        self.assertNotIn("docs_only", job_if,
                         "documentation-only changes must still run the "
                         "static document checks")


if __name__ == "__main__":
    unittest.main()
