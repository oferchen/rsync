"""Behavioural tests for the PR labeller in .github/workflows/labeler.yml.

The script under test is EXTRACTED from the committed YAML and executed, never
retyped here. A hand copy would keep passing after a YAML-level quoting change
broke the real workflow, which is the failure mode these tests exist to catch.

The labeller runs on `edited`, so it sees a PR whose title has been corrected.
It used to only ever add, leaving the previous category label in place; GitHub
files a PR under the FIRST matching category of .github/release.yml, so a
corrected `feat:` -> `fix:` was still released under Features.

Every case runs in ONE node process. Node start-up is the only slow part of a
run (the labeller itself takes milliseconds), and on a loaded host a single
start-up was measured at 35 s; starting node once per case multiplied that
exposure and a per-call wall-clock bound turned it into failures (issue
#9025). The tests assert behaviour only: a hang is left to the CI job's
timeout.
"""

import json
import os
import shutil
import subprocess
import tempfile
import unittest

import yaml

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
WORKFLOW = os.path.join(REPO_ROOT, ".github", "workflows", "labeler.yml")

# The workflow script is the body of `label`; github-script supplies `github`
# and `context` the same way, as names in scope of an async function.
HARNESS = """
async function label(github, context) {
SCRIPT
}

const results = {};
for (const [name, pullRequest] of Object.entries(CASES)) {
  const calls = { added: [], removed: [] };
  const github = {
    rest: {
      issues: {
        addLabels: async (a) => { calls.added.push(...a.labels); },
        removeLabel: async (a) => { calls.removed.push(a.name); },
      },
    },
  };
  const context = {
    repo: { owner: 'oferchen', repo: 'rsync' },
    payload: { pull_request: pullRequest },
  };
  await label(github, context);
  results[name] = calls;
}
console.log(JSON.stringify(results));
"""

PREFIX_LABELS = {
    "feat": "enhancement",
    "perf": "performance",
    "fix": "bug",
    "docs": "documentation",
    "ci": "ci",
    "test": "test",
    "refactor": "refactor",
    "chore": "chore",
    "style": "style",
}

# name -> (title, labels already on the PR)
CASES = {
    "corrected": ("fix(transfer): confine the rename", ["enhancement"]),
    "already_correct": ("fix: something", ["bug"]),
    "hand_applied": ("fix: something", ["enhancement", "security"]),
    "unrecognised": ("wip: still thinking", ["enhancement"]),
    "scoped": ("feat(engine): add a thing", []),
    **{f"prefix:{prefix}": (f"{prefix}: subject", []) for prefix in PREFIX_LABELS},
}


def extract_script():
    with open(WORKFLOW, encoding="utf-8") as handle:
        workflow = yaml.safe_load(handle)
    steps = workflow["jobs"]["label"]["steps"]
    scripts = [s["with"]["script"] for s in steps if "with" in s and "script" in s["with"]]
    if len(scripts) != 1:
        raise AssertionError(f"expected exactly one github-script step, found {len(scripts)}")
    return scripts[0]


def run_labeler(cases):
    """Run the extracted script once per PR payload in one node process.

    `cases` maps a name to (title, labels); returns name -> recorded API calls.
    """
    payloads = {
        name: {"title": title, "number": 1, "labels": [{"name": n} for n in labels]}
        for name, (title, labels) in cases.items()
    }
    program = HARNESS.replace("CASES", json.dumps(payloads)).replace("SCRIPT", extract_script())
    with tempfile.TemporaryDirectory() as tmp:
        path = os.path.join(tmp, "harness.mjs")
        with open(path, "w", encoding="utf-8") as handle:
            handle.write(program)
        out = subprocess.run(["node", path], capture_output=True, text=True)
    if out.returncode != 0:
        raise AssertionError(f"node exited {out.returncode}: {out.stderr}")
    return json.loads(out.stdout)


@unittest.skipUnless(shutil.which("node"), "node is required to execute the workflow script")
class LabelerTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.calls = run_labeler(CASES)

    def test_every_case_ran(self):
        self.assertEqual(sorted(self.calls), sorted(CASES))

    def test_a_corrected_prefix_drops_the_previous_category_label(self):
        # The defect: `enhancement` used to survive and win the release category.
        calls = self.calls["corrected"]
        self.assertEqual(calls["added"], ["bug"])
        self.assertEqual(calls["removed"], ["enhancement"])

    def test_an_already_correct_label_set_is_left_alone(self):
        calls = self.calls["already_correct"]
        self.assertEqual(calls["added"], [])
        self.assertEqual(calls["removed"], [])

    def test_labels_applied_by_hand_survive_the_reconcile(self):
        # Only the prefix table's own labels are managed; `security` is not one.
        calls = self.calls["hand_applied"]
        self.assertEqual(calls["removed"], ["enhancement"])
        self.assertNotIn("security", calls["removed"])

    def test_an_unrecognised_prefix_touches_nothing(self):
        # A title without a conventional prefix is a policy problem, not a
        # licence to strip whatever a human put there.
        calls = self.calls["unrecognised"]
        self.assertEqual(calls["added"], [])
        self.assertEqual(calls["removed"], [])

    def test_a_scoped_prefix_is_recognised(self):
        calls = self.calls["scoped"]
        self.assertEqual(calls["added"], ["enhancement"])

    def test_every_documented_prefix_maps_to_a_label(self):
        for prefix, label in PREFIX_LABELS.items():
            with self.subTest(prefix=prefix):
                self.assertEqual(self.calls[f"prefix:{prefix}"]["added"], [label])


if __name__ == "__main__":
    unittest.main()
