//! The `/` modifier on a `dir-merge` directive is a MATCHING flag, not a
//! pattern rewrite.
//!
//! Upstream sets `FILTRULE_ABS_PATH` on the dir-merge rule when the directive
//! carries the `/` modifier (`exclude.c:1392-1394`), and the flag is a member of
//! `FILTRULES_FROM_CONTAINER` (`exclude.c:1229-1231`), so `parse_rule_tok`
//! copies it onto every record the merge file yields
//! (`exclude.c:1261-1263`). Its ONLY effect on the stored rule is negative:
//! `add_rule` refuses to prepend the merge file's own directory when the flag is
//! already set (`exclude.c:297-305`), which is the re-anchoring that
//! `XFLG_ANCHORED2ABS` otherwise performs for every per-directory load
//! (`exclude.c:911-913`). The pattern TEXT is never touched, so an unanchored
//! pattern keeps its unanchored matching: `exclude.c:1016-1021` takes the
//! basename branch for a slash-free pattern regardless of `FILTRULE_ABS_PATH`.
//!
//! Why this matters: oc used to spell the modifier as "prepend `/` to the
//! pattern". That silently converts every slash-free rule in the merge file from
//! a match-at-any-depth rule into a match-at-the-transfer-root-only rule, so a
//! `:/ .filt` holding `- bar` stops excluding anything below the merge file's
//! own directory. The expectations below are the measured output of upstream
//! rsync 3.5.0 on the matching fixture, not a restatement of oc's code.

use filters::{DirMergeConfig, FilterChain, FilterSet};
use std::fs;
use std::path::Path;
use tempfile::TempDir;

/// Builds `root/{top,bar,sub/{bar,keep,deeper/bar}}` plus `sub/.filt` holding
/// `body`, and returns a chain rooted at `root` with one dir-merge config.
fn chain_for(body: &str, anchor_root: bool) -> (TempDir, FilterChain) {
    let root = test_support::create_tempdir();
    let sub = root.path().join("sub");
    fs::create_dir_all(sub.join("deeper")).expect("mkdir");
    for rel in ["top", "bar", "sub/bar", "sub/keep", "sub/deeper/bar"] {
        fs::write(root.path().join(rel), b"").expect("write fixture file");
    }
    fs::write(sub.join(".filt"), body).expect("write merge file");

    let mut chain = FilterChain::new(FilterSet::default());
    chain.set_transfer_root(root.path());
    chain.add_merge_config(DirMergeConfig::new(".filt").with_anchor_root(anchor_root));
    (root, chain)
}

/// Walks into `sub` (where the merge file lives) and reports, for each fixture
/// path below it, whether the chain still allows the transfer.
fn verdicts_under_sub(root: &Path, chain: &mut FilterChain) -> Vec<(&'static str, bool)> {
    let root_guard = chain.enter_directory(root).expect("enter root");
    let sub_guard = chain.enter_directory(&root.join("sub")).expect("enter sub");
    let verdicts = ["sub/bar", "sub/keep", "sub/deeper/bar"]
        .into_iter()
        .map(|rel| (rel, chain.allows(Path::new(rel), false)))
        .collect();
    chain.leave_directory(sub_guard);
    chain.leave_directory(root_guard);
    verdicts
}

/// Measured on rsync 3.5.0: `:/ .filt` with `- bar` in `sub/.filt` excludes both
/// `sub/bar` and `sub/deeper/bar`. `bar` has no slash, so `rule_matches` takes
/// the basename branch (`exclude.c:1017-1021`) and `FILTRULE_ABS_PATH` never
/// enters the decision. Rewriting the pattern to `/bar` breaks both cells.
#[test]
fn abs_path_modifier_leaves_a_slash_free_pattern_matching_at_every_depth() {
    let (root, mut chain) = chain_for("- bar\n", true);
    assert_eq!(
        verdicts_under_sub(root.path(), &mut chain),
        vec![
            ("sub/bar", false),
            ("sub/keep", true),
            ("sub/deeper/bar", false),
        ],
        "`:/` must not anchor a slash-free merge-file rule to the transfer root",
    );
}

/// Measured on rsync 3.5.0: `:/ .filt` with `- deeper/bar` excludes
/// `sub/deeper/bar` and leaves `sub/bar`. An unanchored pattern with one infix
/// slash matches the last two path elements (`exclude.c:1046-1049`
/// `slash_handling = ex->u.slash_cnt + 1`). Prepending `/` turns it into a
/// transfer-root anchor that matches nothing under `sub/`.
#[test]
fn abs_path_modifier_keeps_an_infix_slash_pattern_tail_matching() {
    let (root, mut chain) = chain_for("- deeper/bar\n", true);
    assert_eq!(
        verdicts_under_sub(root.path(), &mut chain),
        vec![
            ("sub/bar", true),
            ("sub/keep", true),
            ("sub/deeper/bar", false),
        ],
        "`:/` must leave an unanchored infix-slash rule matching by path tail",
    );
}

/// Measured on rsync 3.5.1: with `+ /bar` ahead of `- bar` under `:/`, the
/// anchored include matches nothing below `sub/` and the unanchored exclude
/// still takes both `bar` files. Guards the include half of the same rewrite:
/// an anchored `+` must not be able to rescue what the rewrite would have
/// anchored alongside it.
#[test]
fn abs_path_modifier_include_stays_anchored_while_exclude_stays_free() {
    let (root, mut chain) = chain_for("+ /bar\n- bar\n", true);
    assert_eq!(
        verdicts_under_sub(root.path(), &mut chain),
        vec![
            ("sub/bar", false),
            ("sub/keep", true),
            ("sub/deeper/bar", false),
        ],
        "an anchored `+ /bar` under `:/` must not shadow the unanchored `- bar`",
    );
}

/// Negative control. Measured on rsync 3.5.1: `:/ .filt` with `- /bar` excludes
/// nothing under `sub/`, because skipping the merge-directory prefix leaves the
/// anchor bound above `sub/`. Already-anchored patterns were the one case the
/// old rewrite got right, so this cell must stay green across the fix.
#[test]
fn abs_path_modifier_skips_the_merge_directory_reanchor() {
    let (root, mut chain) = chain_for("- /bar\n", true);
    assert_eq!(
        verdicts_under_sub(root.path(), &mut chain),
        vec![
            ("sub/bar", true),
            ("sub/keep", true),
            ("sub/deeper/bar", true),
        ],
        "`:/` must suppress the merge-directory re-anchor of `- /bar`",
    );
}

/// Negative control. Without the `/` modifier, `- /bar` in `sub/.filt` IS
/// re-anchored to the merge file's directory (`exclude.c:297-305` computes
/// `pre_len` from `dirbuf`), so it excludes `sub/bar` and nothing deeper.
/// Measured on rsync 3.5.0.
#[test]
fn plain_dir_merge_reanchors_an_anchored_rule_to_the_merge_directory() {
    let (root, mut chain) = chain_for("- /bar\n", false);
    assert_eq!(
        verdicts_under_sub(root.path(), &mut chain),
        vec![
            ("sub/bar", false),
            ("sub/keep", true),
            ("sub/deeper/bar", true),
        ],
        "a plain `:` must re-anchor `- /bar` onto the merge file's directory",
    );
}

/// Negative control. Without the `/` modifier a slash-free rule already matched
/// at every depth; the fix must not change it. Measured on rsync 3.5.1.
#[test]
fn plain_dir_merge_leaves_a_slash_free_pattern_alone() {
    let (root, mut chain) = chain_for("- bar\n", false);
    assert_eq!(
        verdicts_under_sub(root.path(), &mut chain),
        vec![
            ("sub/bar", false),
            ("sub/keep", true),
            ("sub/deeper/bar", false),
        ],
        "a plain `:` must leave a slash-free merge-file rule unanchored",
    );
}

/// The `/` modifier must not disturb the other modifiers `apply_modifiers`
/// owns. `:/sr`-style combinations still have to reach the parsed rule, so a
/// fix that removes the anchor rewrite must remove ONLY that.
#[test]
fn abs_path_modifier_composes_with_the_side_and_perishable_modifiers() {
    let (root, mut chain) = Some(test_support::create_tempdir())
        .map(|root| {
            let sub = root.path().join("sub");
            fs::create_dir_all(&sub).expect("mkdir");
            fs::write(sub.join("bar"), b"").expect("write");
            fs::write(sub.join(".filt"), "- bar\n").expect("write merge file");
            let mut chain = FilterChain::new(FilterSet::default());
            chain.set_transfer_root(root.path());
            chain.add_merge_config(
                DirMergeConfig::new(".filt")
                    .with_anchor_root(true)
                    .with_receiver_only(true),
            );
            (root, chain)
        })
        .expect("tempdir");

    let root_guard = chain.enter_directory(root.path()).expect("enter root");
    let sub_guard = chain
        .enter_directory(&root.path().join("sub"))
        .expect("enter sub");
    // A receiver-only rule is inert on the sender's transfer decision but still
    // governs the receiver's delete pass.
    assert!(
        chain.allows(Path::new("sub/bar"), false),
        "a receiver-only `- bar` must not exclude on the sender side",
    );
    assert!(
        !chain.allows_deletion(Path::new("sub/bar"), false),
        "a receiver-only `- bar` must still protect sub/bar from deletion",
    );
    chain.leave_directory(sub_guard);
    chain.leave_directory(root_guard);
}

/// Runs `body`, with `{root}` replaced by the transfer root, as `sub/.filt`
/// under a plain `:` and reports (transferred, deletable) for each path.
#[cfg(unix)]
fn plain_verdicts(body: &str) -> Vec<(&'static str, bool, bool)> {
    let (root, mut chain) = chain_for("", false);
    let body = body.replace("{root}", &root.path().display().to_string());
    fs::write(root.path().join("sub/.filt"), body).expect("write merge file");
    let root_guard = chain.enter_directory(root.path()).expect("enter root");
    let sub_guard = chain
        .enter_directory(&root.path().join("sub"))
        .expect("enter sub");
    let verdicts = ["sub/bar", "sub/keep", "sub/deeper/bar"]
        .into_iter()
        .map(|rel| {
            let path = Path::new(rel);
            (
                rel,
                chain.allows(path, false),
                chain.allows_deletion(path, false),
            )
        })
        .collect();
    chain.leave_directory(sub_guard);
    chain.leave_directory(root_guard);
    verdicts
}

/// A rule that carries the `/` modifier itself already names an absolute path,
/// so `add_rule` puts no directory in front of it (`exclude.c:297`). With the
/// prefix it named `sub/<root>/sub/bar`: the file was copied, and `--delete`
/// removed it.
#[cfg(unix)]
#[test]
fn a_rule_with_the_abs_path_modifier_is_not_reanchored() {
    for (body, bar, keep, deeper) in [
        (
            "-/ {root}/sub/bar\n",
            (false, false),
            (true, true),
            (true, true),
        ),
        (
            "+/ {root}/sub/bar\n- bar\n",
            (true, true),
            (true, true),
            (false, false),
        ),
        (
            "P/ {root}/sub/bar\n",
            (true, false),
            (true, true),
            (true, true),
        ),
        (
            "-/! {root}/sub/bar\n",
            (true, true),
            (false, false),
            (false, false),
        ),
    ] {
        assert_eq!(
            plain_verdicts(body),
            vec![
                ("sub/bar", bar.0, bar.1),
                ("sub/keep", keep.0, keep.1),
                ("sub/deeper/bar", deeper.0, deeper.1),
            ],
            "{body}"
        );
    }
}

/// The names below `sub/` that a chain with a plain `:` for `.filt` leaves out
/// when `files`, with `{root}` replaced by the transfer root, are its filter
/// files.
#[cfg(unix)]
fn left_out(files: &[(&str, &str)]) -> Vec<&'static str> {
    let (root, mut chain) = chain_for("", false);
    for (name, text) in files {
        let text = text.replace("{root}", &root.path().display().to_string());
        fs::write(root.path().join(name), text).expect("write filter file");
    }
    let mut guards = Vec::new();
    let mut left_out = Vec::new();
    for (dir, name) in [
        ("", "sub"),
        ("sub", "sub/bar"),
        ("sub/deeper", "sub/deeper/bar"),
    ] {
        guards.push(
            chain
                .enter_directory(&root.path().join(dir))
                .expect("enter directory"),
        );
        if !chain.allows(Path::new(name), name == "sub") {
            left_out.push(name);
        }
    }
    while let Some(guard) = guards.pop() {
        chain.leave_directory(guard);
    }
    left_out
}

/// A filter file that another filter file names is read like any other: its
/// anchored rules start at its own directory, and the `/` modifier of the rule
/// that names it applies to its rules (`exclude.c:297-306`, `:1229-1231`).
/// The files are named from the same directory, from a nested file, from the
/// transfer root and for a directory below (`exclude.c:886-888`).
#[cfg(unix)]
#[test]
fn a_nested_filter_file_is_anchored_at_its_own_directory() {
    type Files = &'static [(&'static str, &'static str)];
    type LeftOut = &'static [&'static str];
    let cases: [(Files, LeftOut); 8] = [
        (
            &[("sub/.filt", ": .g\n"), ("sub/.g", "- /bar\n")],
            &["sub/bar"],
        ),
        (&[(".filt", ": .g\n"), (".g", "- /sub/bar\n")], &["sub/bar"]),
        (
            &[
                ("sub/.filt", ": .g\n"),
                ("sub/.g", ": .h\n"),
                ("sub/.h", "- /bar\n"),
            ],
            &["sub/bar"],
        ),
        (
            &[("sub/.filt", ":/ .g\n"), ("sub/.g", "- {root}/sub/bar\n")],
            &["sub/bar"],
        ),
        (
            &[("sub/.filt", ":C\n"), ("sub/deeper/.cvsignore", "bar\n")],
            &["sub/deeper/bar"],
        ),
        (
            &[("sub/.filt", ":n .g\n"), ("sub/deeper/.g", "- /bar\n")],
            &["sub/deeper/bar"],
        ),
        // The rule leads nowhere: it names the file that holds it.
        (&[("sub/.filt", ": .filt\n- /bar\n")], &["sub/bar"]),
        // Without the anchor the name matches at every depth.
        (
            &[("sub/.filt", ": .g\n"), ("sub/.g", "- bar\n")],
            &["sub/bar", "sub/deeper/bar"],
        ),
    ];
    for (files, expected) in cases {
        assert_eq!(left_out(files), expected, "{files:?}");
    }
}

/// A filter file that names another one does so for its own directory and the
/// directories below. A neighbour's file of that name is not read, because
/// freeing the rule unregisters it (`exclude.c:213-237` `teardown_mergelist`).
#[test]
fn a_nested_filter_file_does_not_reach_a_neighbouring_directory() {
    let (root, mut chain) = chain_for(": .g\n", false);
    fs::create_dir(root.path().join("next")).expect("mkdir");
    fs::write(root.path().join("next/.g"), "- bar\n").expect("write filter file");

    let root_guard = chain.enter_directory(root.path()).expect("enter root");
    let sub_guard = chain
        .enter_directory(&root.path().join("sub"))
        .expect("enter sub");
    chain.leave_directory(sub_guard);
    let next_guard = chain
        .enter_directory(&root.path().join("next"))
        .expect("enter next");
    assert!(chain.allows(Path::new("next/bar"), false));
    chain.leave_directory(next_guard);
    chain.leave_directory(root_guard);
}

/// `:n .filt` ends with its directory, and so does every filter file that it
/// names (`exclude.c:901-902`).
#[test]
fn a_file_named_by_a_non_inheriting_one_ends_with_its_directory() {
    let (root, _) = chain_for(": .g\n", false);
    for dir in ["sub", "sub/deeper"] {
        fs::write(root.path().join(dir).join(".g"), "- bar\n").expect("write filter file");
    }
    let mut chain = FilterChain::new(FilterSet::default());
    chain.set_transfer_root(root.path());
    chain.add_merge_config(DirMergeConfig::new(".filt").with_inherit(false));

    let sub_guard = chain
        .enter_directory(&root.path().join("sub"))
        .expect("enter sub");
    assert!(!chain.allows(Path::new("sub/bar"), false));
    let deeper_guard = chain
        .enter_directory(&root.path().join("sub/deeper"))
        .expect("enter deeper");
    assert!(chain.allows(Path::new("sub/deeper/bar"), false));
    chain.leave_directory(deeper_guard);
    chain.leave_directory(sub_guard);
}
