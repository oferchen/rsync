"""Structural checks for the issue forms in .github/ISSUE_TEMPLATE.

GitHub does not report an invalid issue form: it leaves the form out of the
"New issue" chooser. With blank issues disabled, a broken form means that kind
of report cannot be filed at all, and nothing in CI would notice.
"""

import os
import re
import unittest

import yaml

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
FORMS_DIR = os.path.join(REPO_ROOT, ".github", "ISSUE_TEMPLATE")

# https://docs.github.com/en/communities/using-templates-to-encourage-useful-issues-and-pull-requests/syntax-for-githubs-form-schema
FIELD_TYPES = {"markdown", "textarea", "input", "dropdown", "checkboxes"}


def load(name):
    with open(os.path.join(FORMS_DIR, name), encoding="utf-8") as handle:
        return yaml.safe_load(handle)


def forms():
    names = sorted(n for n in os.listdir(FORMS_DIR) if n.endswith(".yml") and n != "config.yml")
    return [(n, load(n)) for n in names]


def heading_anchor(heading):
    return re.sub(r"[^a-z0-9 -]", "", heading.strip().lower()).replace(" ", "-")


class IssueFormTests(unittest.TestCase):
    def test_every_form_has_the_keys_github_requires(self):
        self.assertTrue(forms(), "no issue forms found")
        for name, form in forms():
            with self.subTest(form=name):
                self.assertIsInstance(form.get("name"), str)
                self.assertIsInstance(form.get("description"), str)
                self.assertIsInstance(form.get("body"), list)
                self.assertTrue(form["body"])

    def test_fields_have_valid_types_unique_ids_and_labels(self):
        for name, form in forms():
            ids = []
            for field in form["body"]:
                with self.subTest(form=name, field=field.get("id")):
                    self.assertIn(field.get("type"), FIELD_TYPES)
                    if field["type"] == "markdown":
                        continue
                    self.assertTrue(field["attributes"].get("label"))
                    if field["type"] == "dropdown":
                        self.assertTrue(field["attributes"].get("options"))
                    ids.append(field.get("id"))
            with self.subTest(form=name):
                self.assertTrue(all(ids), "every input needs an id")
                self.assertEqual(len(ids), len(set(ids)), "duplicate field id")

    def test_every_form_requires_at_least_one_field(self):
        for name, form in forms():
            with self.subTest(form=name):
                required = [f for f in form["body"] if f.get("validations", {}).get("required")]
                self.assertTrue(required, "an all-optional form accepts an empty report")

    def test_form_names_are_unique(self):
        names = [form["name"] for _, form in forms()]
        self.assertEqual(len(names), len(set(names)))

    def test_security_contact_points_at_an_existing_section(self):
        config = load("config.yml")
        self.assertIs(config.get("blank_issues_enabled"), False)
        urls = [link["url"] for link in config["contact_links"] if "SECURITY.md" in link["url"]]
        self.assertEqual(len(urls), 1, "exactly one security contact link")
        anchor = urls[0].split("#", 1)[1]
        with open(os.path.join(REPO_ROOT, "SECURITY.md"), encoding="utf-8") as handle:
            anchors = {heading_anchor(line.lstrip("#")) for line in handle if line.startswith("#")}
        self.assertIn(anchor, anchors, "security link anchor no longer matches a SECURITY.md heading")


if __name__ == "__main__":
    unittest.main()
