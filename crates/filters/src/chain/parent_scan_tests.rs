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
