<!--
GitHub has no milestone template, so create milestones from this file:

  gh api repos/oferchen/rsync/milestones -f title=X.Y.Z \
    -f description="$(sed -n '/^Everything/,$p' .github/MILESTONE_TEMPLATE.md | sed 's/X.Y.Z/<version>/g')"

Title: the bare version, `X.Y.Z` (no `v`), so `gh --milestone X.Y.Z` finds it.
Due date: set only once the release has an agreed date.
Membership: every issue and PR that must land before the tag. Work that can
ship later belongs to the next milestone, not to this one with a label.
Close the milestone when the release is published; move any open item to the
next milestone first.
-->
Everything that must land before oc-rsync X.Y.Z is tagged.

Release gates (one tracking issue each): scope freeze, performance against rsync 3.5.2, release candidate validation, documentation and CHANGELOG.
