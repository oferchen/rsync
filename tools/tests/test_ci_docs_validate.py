"""Guard that CI runs `xtask docs --validate`.

The validator checks README.md and docs/feature_matrix.md against the
branding metadata in Cargo.toml (version string, binary names, source URL,
cross-compile targets). It ran in no workflow, so it silently rotted until
it failed on master before checking anything. It lives in the rustdoc job
because `xtask docs` first runs the same `cargo doc --workspace --no-deps
--locked` that job already builds, so only the doctests and the checks are
extra work.
"""

from __future__ import annotations

import unittest
from pathlib import Path

import yaml

REPO = Path(__file__).resolve().parents[2]
CI_YML = REPO / ".github" / "workflows" / "ci.yml"
JOB = "rustdoc-links"
DOC_BUILD = "cargo doc --workspace --no-deps --locked"
VALIDATE = "cargo run --locked -p xtask -- docs --validate"


def _commands(step: dict) -> str:
    return "\n".join(line for line in str(step.get("run", "")).splitlines()
                     if not line.lstrip().startswith("#"))


def _steps() -> list[dict]:
    return yaml.safe_load(CI_YML.read_text())["jobs"][JOB]["steps"]


def _index(needle: str) -> int:
    for i, step in enumerate(_steps()):
        if any(line.strip() == needle for line in _commands(step).splitlines()):
            return i
    raise AssertionError(f"no step in job {JOB!r} runs {needle!r}")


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


if __name__ == "__main__":
    unittest.main()
