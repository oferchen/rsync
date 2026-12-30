//! Merge rules named with a path, read in the directories above the walk.

use std::fs;
use std::path::{Path, PathBuf};

use super::{DirMergeConfig, FilterChain};

/// `m` with `d/e` and `g`; the file at the root of `m` hides `secret`.
fn tree() -> (tempfile::TempDir, PathBuf) {
    let temp = test_support::create_tempdir();
    let module = temp.path().join("m");
    fs::create_dir_all(module.join("d/e")).expect("tree");
    fs::create_dir_all(module.join("g")).expect("tree");
    fs::write(module.join(".rules"), "- secret\n").expect("rules");
    (temp, module)
}

fn chain(module: &Path, every_source: bool) -> FilterChain {
    let mut chain = FilterChain::empty();
    chain.add_merge_config(
        DirMergeConfig::from_rule_name("/.rules").with_scan_for_every_source(every_source),
    );
    chain.set_module_root(module);
    chain.set_transfer_root(module);
    chain
}

fn hides(chain: &FilterChain, name: &str) -> bool {
    !chain.allows(Path::new(name), false)
}

/// The operator of a module decides what it hides, not the client that picks
/// the sources and their order. The rules must be gone between two sources, so
/// that the first one's do not judge the second.
#[test]
fn rules_of_a_module_are_read_for_every_source() {
    let (_temp, module) = tree();
    fs::write(module.join("d/.rules"), "- deep\n").expect("rules");
    let mut chain = chain(&module, true);
    for dir in ["d", "g", "d/e", "g"] {
        let guard = chain.enter_directory(&module.join(dir)).expect("enter");
        assert!(hides(&chain, &format!("{dir}/secret")), "{dir}");
        assert_eq!(hides(&chain, &format!("{dir}/deep")), dir != "g", "{dir}");
        chain.leave_directory(guard);
        assert_eq!(chain.scope_depth(), 0, "{dir}");
    }
}

/// Sources side by side share one reading, so a list of many sources costs no
/// open per source.
#[test]
fn sources_in_one_directory_are_read_once() {
    let (_temp, module) = tree();
    let mut chain = chain(&module, true);
    let guard = chain.enter_directory(&module.join("d")).expect("enter");
    chain.leave_directory(guard);
    fs::remove_file(module.join(".rules")).expect("remove");
    chain.enter_directory(&module.join("g")).expect("enter");
    assert!(hides(&chain, "g/secret"));
}

/// upstream: exclude.c:904-908 and :926-966 - read once per rule, and dropped
/// with the first directory.
#[test]
fn rules_of_the_user_are_read_for_the_first_source() {
    let (_temp, module) = tree();
    let mut chain = chain(&module, false);
    let guard = chain.enter_directory(&module.join("d")).expect("enter");
    assert!(hides(&chain, "d/secret"));
    chain.leave_directory(guard);
    chain.enter_directory(&module.join("g")).expect("enter");
    assert!(!hides(&chain, "g/secret"));
}

/// The delete pass judges each directory on a clone, which must neither lose
/// the rules nor read the files again.
#[test]
fn clones_of_a_finished_chain_share_its_rules() {
    let (_temp, module) = tree();
    let mut chain = chain(&module, true);
    assert!(chain.has_pending_parent_scan());
    chain
        .finish_merge_setup(&module.join("d"))
        .expect("read the rules");
    assert!(!chain.has_pending_parent_scan());
    fs::remove_file(module.join(".rules")).expect("remove");
    for relative in [".", "e"] {
        let mut clone = chain.clone();
        clone
            .reload_for_directory(&module.join("d"), Path::new(relative))
            .expect("reload");
        assert!(
            !clone.allows_deletion(Path::new("d/secret"), false),
            "{relative}"
        );
    }
}

/// A `!` in a lower file clears the inherited rules for its directory only.
#[test]
fn a_lower_file_clears_the_rules_for_its_directory() {
    let (_temp, module) = tree();
    fs::write(module.join("d/e/.rules"), "!\n").expect("rules");
    let mut chain = chain(&module, true);
    let outer = chain.enter_directory(&module.join("d")).expect("enter");
    let inner = chain.enter_directory(&module.join("d/e")).expect("enter");
    assert!(!hides(&chain, "d/e/secret"));
    chain.leave_directory(inner);
    assert!(hides(&chain, "d/secret"));
    chain.leave_directory(outer);
}

/// A `!` above the source drops what the files above it hold, like one inside
/// the transfer.
///
/// upstream: exclude.c:1542-1551 - the files share one list.
#[test]
fn a_file_above_the_source_clears_the_rules_above_it() {
    let (_temp, module) = tree();
    fs::write(module.join("d/.rules"), "!\n- deep\n").expect("rules");
    let mut chain = chain(&module, true);
    chain.enter_directory(&module.join("d/e")).expect("enter");
    assert!(!hides(&chain, "d/e/secret"));
    assert!(hides(&chain, "d/e/deep"));
}

/// A merge file that a file above one source names must not be read below the
/// next one: `g/.more` would show the `secret` that the module hides there.
/// Sources that share the directory above them share the named file.
#[test]
fn a_file_named_above_one_source_is_not_read_for_the_next() {
    let (_temp, module) = tree();
    fs::create_dir(module.join("d/e2")).expect("tree");
    fs::write(module.join("d/.rules"), ": .more\n").expect("rules");
    for dir in ["d/e", "d/e2"] {
        fs::write(module.join(dir).join(".more"), "- deep\n").expect("rules");
    }
    fs::write(module.join("g/.more"), "+ secret\n").expect("rules");
    let mut chain = chain(&module, true);
    for dir in ["d/e", "d/e2", "g", "d/e"] {
        let guard = chain.enter_directory(&module.join(dir)).expect("enter");
        assert!(hides(&chain, &format!("{dir}/secret")), "{dir}");
        assert_eq!(hides(&chain, &format!("{dir}/deep")), dir != "g", "{dir}");
        chain.leave_directory(guard);
    }
}

/// The `/` of `:/ /.rules` says that every rule below it names a full path,
/// also in the files it names. Read as a path below its own directory, the rule
/// hides nothing.
///
/// upstream: exclude.c parse_rule_tok() - FILTRULES_FROM_CONTAINER
#[test]
fn a_file_named_above_keeps_the_modifiers_of_the_file_that_names_it() {
    let (_temp, module) = tree();
    fs::write(module.join(".rules"), ": .more\n").expect("rules");
    fs::write(module.join("d/.more"), "- /d/deep\n").expect("rules");
    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::from_rule_name("/.rules").with_anchor_root(true));
    chain.set_module_root(&module);
    chain.set_transfer_root(&module);
    chain.enter_directory(&module.join("d")).expect("enter");
    assert!(hides(&chain, "d/deep"));
}

/// The delete pass goes on after a bad file in a directory. What the files above
/// it protect must stay protected.
#[test]
fn a_bad_file_does_not_drop_the_rules_above_it() {
    let (_temp, module) = tree();
    fs::write(module.join("d/.rules"), "no rule\n").expect("rules");
    let mut chain = chain(&module, true);
    assert!(chain.enter_directory(&module.join("d")).is_err());
    assert!(hides(&chain, "d/secret"));
    assert_eq!(chain.current_depth(), 0);
}

/// A chain that reads `.f` in every directory of `module`.
fn chain_of_files_below(module: &Path, inherit: bool) -> FilterChain {
    let mut chain = FilterChain::empty();
    chain.add_merge_config(DirMergeConfig::new(".f").with_inherit(inherit));
    chain.set_module_root(module);
    chain.set_transfer_root(module);
    chain
}

/// Enters `module`, `d` and `d/e`, and says which of `names` are hidden there.
fn hidden_in_e(chain: &mut FilterChain, module: &Path, names: &[&str]) -> Vec<bool> {
    let dirs = [module.to_path_buf(), module.join("d"), module.join("d/e")];
    let guards = dirs.map(|dir| chain.enter_directory(&dir).expect("enter"));
    let hidden = names.iter().map(|name| hides(chain, name)).collect();
    for guard in guards.into_iter().rev() {
        chain.leave_directory(guard);
    }
    assert_eq!(chain.scope_depth(), 0, "a rule outlives its directory");
    hidden
}

/// A filter file may name another one with a path. The files of that name above
/// it count too: without them a file they exclude is copied, and a file they
/// protect is deleted.
///
/// upstream: exclude.c setup_merge_file(), which push_local_filters() calls for
/// the rules that a merge file added as well
#[test]
fn a_file_named_with_a_path_is_read_above_the_file_that_names_it() {
    let names = ["d/e/top", "d/e/anchored", "d/e/mid", "d/e/own"];
    for (name, expected) in [
        ("/.g", [true, true, true, true]),
        ("../../.g", [true, true, true, true]),
        ("../.g", [false, false, true, true]),
        ("x/.g", [false, false, false, true]),
        (".g", [false, false, false, true]),
    ] {
        let (_temp, module) = tree();
        fs::write(module.join(".g"), "- top\n- /d/e/anchored\n").expect("rules");
        fs::write(module.join("d/.g"), "- mid\n").expect("rules");
        fs::write(module.join("d/e/.g"), "- /own\n").expect("rules");
        fs::write(module.join("d/e/.f"), format!(": {name}\n")).expect("rules");
        let mut chain = chain_of_files_below(&module, true);
        assert_eq!(hidden_in_e(&mut chain, &module, &names), expected, "{name}");
    }
}

/// The rules read above such a file end where the rule that named it ends.
#[test]
fn rules_above_a_named_file_follow_its_modifiers() {
    for (inherit, rule, own, in_d, in_e) in [
        (true, ": /.g\n", "", true, true),
        // The naming file is not inherited, so neither is what it names.
        (false, ": /.g\n", "", true, false),
        // Without inheritance nothing comes down from above.
        (true, ":n /.g\n", "", false, false),
        // A `!` drops them.
        (true, ": /.g\n", "!\n", false, false),
    ] {
        let (_temp, module) = tree();
        fs::write(module.join(".g"), "- top\n").expect("rules");
        fs::write(module.join("d/.g"), own).expect("rules");
        fs::write(module.join("d/.f"), rule).expect("rules");
        let mut chain = chain_of_files_below(&module, inherit);
        let label = format!("{rule:?}, {own:?}, inherit {inherit}");
        let root = chain.enter_directory(&module).expect("enter");
        let outer = chain.enter_directory(&module.join("d")).expect("enter");
        assert_eq!(hides(&chain, "d/top"), in_d, "{label}");
        let inner = chain.enter_directory(&module.join("d/e")).expect("enter");
        assert_eq!(hides(&chain, "d/e/top"), in_e, "{label}");
        chain.leave_directory(inner);
        chain.leave_directory(outer);
        assert_eq!(chain.scope_depth(), 0, "{label}");
        let next = chain.enter_directory(&module.join("g")).expect("enter");
        assert!(!hides(&chain, "g/top"), "{label}");
        chain.leave_directory(next);
        chain.leave_directory(root);
    }
}

/// A file above the source that names another one stands for every file of that
/// name from its own directory down, for each source.
///
/// upstream: exclude.c parse_merge_name() makes the name absolute under
/// `parent_dirscan`, and setup_merge_file() starts there
#[test]
fn a_file_named_above_the_source_is_read_from_there_down() {
    let (_temp, module) = tree();
    fs::write(module.join(".rules"), ": .more\n").expect("rules");
    fs::write(module.join(".more"), "- top\n").expect("rules");
    fs::write(module.join("d/.more"), "- /mid\n- /e/anchored\n").expect("rules");
    let mut chain = chain(&module, true);
    for _ in 0..2 {
        let guard = chain.enter_directory(&module.join("d/e")).expect("enter");
        assert!(hides(&chain, "d/e/top"));
        assert!(hides(&chain, "d/e/anchored"));
        assert!(!hides(&chain, "d/e/mid"), "names `d/mid`");
        chain.leave_directory(guard);
        assert_eq!(chain.scope_depth(), 0);
    }
}

/// A file that opens and cannot be read ends the run wherever a rule finds it,
/// and one that the contents of a file named is not shown.
#[cfg(unix)]
#[test]
fn an_unread_file_above_the_one_that_names_it_stops_the_run() {
    let (_temp, module) = tree();
    fs::create_dir(module.join(".g")).expect("tree");
    fs::write(module.join("d/.f"), ": /.g\n").expect("rules");
    fs::write(module.join(".rules"), ": .g\n").expect("rules");
    for mut chain in [chain_of_files_below(&module, true), chain(&module, true)] {
        let error = chain
            .reload_for_directory(&module.join("d"), Path::new(""))
            .expect_err("a directory has no rules to read");
        let stop = crate::PerDirMergeStop::of(&error).expect("a stop");
        assert_eq!(
            stop.to_string(),
            "failed to read filter file <rule from a file read earlier>"
        );
    }
}
