//! The receiving side's view of a daemon module's filter list.
//!
//! Upstream keeps exactly one `daemon_filter_list` and consults it, per
//! incoming name, at `generator.c:1662-1676`. Its `FILTRULE_PERDIR_MERGE`
//! entries are not flat rules: `check_filter` recurses into
//! `ent->u.mergelist` (`exclude.c:1195-1198`), and that mergelist holds
//! whatever `push_local_filters` last read out of the directory currently
//! being processed (`exclude.c:858-924`). So the same rule list answers
//! differently in each directory, and this module is where the receiver holds
//! that per-directory state.
//!
//! # When the merge files are read
//!
//! On the receiving side the only thing that ever calls
//! `change_local_filter_dir` is the delete pass: `delete_in_dir` calls it for
//! every content directory (`generator.c:314`), and the `delete_during` branch
//! calls it directly for the directories `delete_in_dir` skips
//! (`generator.c:1924-1929`, and `generator.c:2799-2801` under incremental
//! recursion). A transfer without `--delete` reaches none of them, so its
//! mergelist stays empty and a per-directory merge rule is inert - MEASURED
//! against a real rsync 3.5.0 daemon, a push into a module declaring
//! `filter = : .rsync-filter` writes the name `sub/.rsync-filter` excludes
//! unless `--delete` is also passed. [`DaemonFilterGate`] therefore takes the
//! merge configurations only when the delete pass is active; the module's
//! plain rules always apply.

use std::io;
use std::path::{Path, PathBuf};

use filters::{DirMergeConfig, FilterChain, FilterChainError, FilterSet, PerDirMergeStop};

/// A module's filter list, evaluated in the directory each name lives in.
///
/// Built per receive pass by
/// [`ReceiverContext::daemon_filter_gate`](crate::receiver::ReceiverContext::daemon_filter_gate)
/// and consulted through [`allows`](Self::allows) /
/// [`refuses_ancestor`](Self::refuses_ancestor). Probing takes `&mut self`
/// because a name in a new directory reloads that directory's merge files, the
/// way `change_local_filter_dir` reloads upstream's mergelists.
#[derive(Clone, Debug)]
pub(in crate::receiver) struct DaemonFilterGate {
    /// The module's rules with no directory loaded: the base every
    /// per-directory reload starts from.
    prototype: FilterChain,
    /// Destination root the merge file names are resolved against. This is the
    /// module root for a daemon receiver, matching upstream's post-`chdir`
    /// `curr_dir` in `set_filter_dir()` (`exclude.c:756-778`).
    dest_dir: PathBuf,
    /// Whether any per-directory merge directive is active. False collapses
    /// every probe onto `prototype`, so a module with only plain rules costs
    /// no reloads.
    per_dir: bool,
    /// The directory whose merge files `chain` currently holds, relative to
    /// [`Self::dest_dir`], plus that loaded chain.
    loaded: Option<(PathBuf, FilterChain)>,
}

impl DaemonFilterGate {
    /// Builds the gate for one receive pass, or `None` when the module
    /// contributes no rules at all.
    ///
    /// `merge_configs` is what the caller decided is live for this pass - empty
    /// when the delete pass is not running, per this module's header.
    ///
    /// `module_root` is the daemon module's directory. A rule written with a
    /// slash is an absolute-path rule (`XFLG_ABS_IF_SLASH`), and
    /// rule_matches() tests it against `curr_dir + module_dirlen + 1` joined
    /// to the name, so it is anchored at the module root, not at `/`
    /// (exclude.c:1022-1027).
    pub(in crate::receiver) fn new(
        globals: Option<&FilterSet>,
        merge_configs: &[DirMergeConfig],
        dest_dir: &Path,
        module_root: Option<&Path>,
    ) -> Option<Self> {
        if globals.is_none() && merge_configs.is_empty() {
            return None;
        }
        let mut prototype = FilterChain::new(globals.cloned().unwrap_or_default());
        for config in merge_configs {
            prototype.add_merge_config(config.clone());
        }
        // upstream: exclude.c:297-304 add_rule() - a leading-`/` rule read from a per-dir
        // merge file is re-anchored to that file's directory relative to the
        // module root, which is what the transfer root records here.
        prototype.set_transfer_root(dest_dir.to_path_buf());
        if let Some(root) = module_root {
            prototype.set_module_root(root);
            anchor_at_module_root(&mut prototype, dest_dir, root);
            // upstream: exclude.c:1639-1665 - the module's list gates every
            // merge file, its own ones too.
            if let Some(globals) = globals {
                prototype.set_daemon_filter_gate(globals.clone());
                prototype.set_daemon_gate_root(root);
            }
        }
        Some(Self {
            prototype,
            dest_dir: dest_dir.to_path_buf(),
            per_dir: !merge_configs.is_empty(),
            loaded: None,
        })
    }

    /// Reads the module's merge files in the directories above the
    /// destination, for the rules that name one with a `/`.
    ///
    /// # Errors
    ///
    /// As [`parent_rules_error`].
    pub(in crate::receiver) fn read_parent_rules(&mut self) -> io::Result<()> {
        self.prototype
            .finish_merge_setup(&self.dest_dir)
            .map_err(parent_rules_error)
    }

    /// Whether this gate was built for `dest_dir`.
    pub(in crate::receiver) fn is_for(&self, dest_dir: &Path) -> bool {
        self.dest_dir == dest_dir
    }

    /// Reports whether the module's filter list admits `name`.
    ///
    /// `name` is a wire-format path relative to the destination root, always
    /// `/`-separated, and is matched on its exact bytes as upstream's
    /// `check_filter()` does - a name that is not valid UTF-8 is judged like
    /// any other. The rules consulted are the module's own plus the merge
    /// files of the directory holding `name` and its ancestors - never
    /// `name`'s own merge file when it is itself a directory, matching
    /// upstream, where `recv_generator` refuses a directory before the
    /// `delete_during` branch below it pushes that directory's filters
    /// (`generator.c:1662` precedes `generator.c:1924-1929`).
    ///
    /// # Errors
    ///
    /// An error carrying a [`filters::PerDirMergeStop`], which ends the run.
    pub(in crate::receiver) fn allows(
        &mut self,
        name: impl AsRef<Path>,
        is_dir: bool,
    ) -> io::Result<bool> {
        let name = name.as_ref();
        let directory = name.parent().unwrap_or(Path::new(""));
        Ok(self.chain_for(directory)?.allows(name, is_dir))
    }

    /// Reports whether any ancestor directory of `name` is refused, in which
    /// case the entry must be dropped without a diagnostic.
    ///
    /// Upstream refuses the *directory* once, sets `skip_dir` to it, and every
    /// later entry below that directory returns from `recv_generator()` before
    /// the `daemon_filter_list` check is reached - so the contents are dropped
    /// in silence, with no second "daemon refused" line. Recomputing the
    /// ancestor verdict here reproduces that outcome without threading
    /// generator state across oc's separate directory and candidate passes.
    ///
    /// # Upstream Reference
    ///
    /// - `generator.c:1648-1659` - `if (skip_dir) { if (is_below(file, skip_dir)) ... return; }`
    /// - `generator.c:1673-1674` / `generator.c:1883-1885` - a refused directory
    ///   jumps to `skipping_dir_contents`, which assigns `skip_dir = file`
    ///
    /// # Errors
    ///
    /// As [`allows`](Self::allows).
    pub(in crate::receiver) fn refuses_ancestor(
        &mut self,
        name: impl AsRef<Path>,
    ) -> io::Result<bool> {
        for ancestor in name
            .as_ref()
            .ancestors()
            .skip(1)
            .take_while(|ancestor| !ancestor.as_os_str().is_empty())
        {
            if !self.allows(ancestor, true)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Returns the rule chain as it stands inside `directory`, reloading that
    /// directory's merge files when the previous probe was in another one.
    ///
    /// upstream: `exclude.c:974-1000 change_local_filter_dir()` pops the merge
    /// state above the new depth and pushes the new directory's. oc's candidate
    /// and directory passes do not descend in a single ordered walk, so the
    /// state is rebuilt from the destination root instead of popped down to a
    /// depth; the loaded rules are the same either way.
    fn chain_for(&mut self, directory: &Path) -> io::Result<&FilterChain> {
        if !self.per_dir {
            return Ok(&self.prototype);
        }
        if self
            .loaded
            .as_ref()
            .is_none_or(|(loaded, _)| loaded != directory)
        {
            let mut chain = self.prototype.clone();
            chain.reload_for_directory(&self.dest_dir, directory)?;
            self.loaded = Some((directory.to_path_buf(), chain));
        }
        Ok(&self
            .loaded
            .as_ref()
            .expect("the directory was just loaded")
            .1)
    }
}

/// The error that ends a run whose rules above the destination are not known.
///
/// A bad rule ends it as on the sending side (exclude.c:1518-1526,
/// `RERR_SYNTAX`): going on would delete what the file protects.
pub(in crate::receiver) fn parent_rules_error(error: FilterChainError) -> io::Error {
    match error {
        FilterChainError::Parse { message, .. } => protocol::syntax_violation(message),
        FilterChainError::Io { source, .. } if PerDirMergeStop::of(&source).is_some() => source,
        other => io::Error::other(other.to_string()),
    }
}

/// Anchors the chain's absolute-path rules at the module root, judging the
/// destination by the path as spelled.
///
/// upstream: util1.c change_dir() builds `curr_dir` by appending the
/// destination string to the module directory, which is itself only cleaned
/// (clientserver.c:920-922); no symlink is resolved. rule_matches() then skips
/// `module_dirlen + 1` bytes of that string (exclude.c:1022-1027). So a push
/// into an in-module symlink is judged by the alias name, not its target. The
/// receiver's destination is the module `path` joined with the client's
/// path, so the spelled destination is always below the spelled root.
fn anchor_at_module_root(chain: &mut FilterChain, dest_dir: &Path, module_root: &Path) {
    let spelled = |path: &Path| {
        filters::collapse_dot_dot_dirs(
            &std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()),
        )
    };
    chain.set_abs_root(filters::abs_rule_root(
        &spelled(dest_dir),
        Some(&spelled(module_root)),
    ));
}

#[cfg(test)]
mod tests {
    use std::fs;

    use filters::{DirMergeConfig, FilterRule, FilterSet};
    use tempfile::TempDir;

    use super::DaemonFilterGate;

    /// A destination whose ONLY mention of `bait.txt` is inside
    /// `sub/.rsync-filter`, so nothing but a real read of that file can refuse
    /// the name.
    fn dest_with_merge_file() -> TempDir {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sub = tmp.path().join("sub");
        fs::create_dir_all(&sub).expect("create sub");
        fs::write(sub.join(".rsync-filter"), b"- bait.txt\n").expect("write merge file");
        tmp
    }

    fn merge_configs() -> Vec<DirMergeConfig> {
        vec![DirMergeConfig::new(".rsync-filter")]
    }

    /// The discriminating cell.
    ///
    /// Ground truth, MEASURED against a real rsync 3.5.1 daemon on loopback TCP
    /// with `read only = no` and a module declaring `filter = : .rsync-filter`,
    /// pushing `sub/bait.txt` and `sub/keep.txt` with `--delete`: the daemon
    /// answers `ERROR: daemon refused to receive file "sub/bait.txt"` and exits
    /// 23, while `sub/keep.txt` lands.
    ///
    /// ⚠ The load-bearing half is the pair. A gate that refused everything
    /// under `sub/` would satisfy the bait assertion on its own, so the sibling
    /// control is asserted with it.
    #[test]
    fn a_dir_merge_refuses_the_name_only_the_merge_file_names() {
        let dest = dest_with_merge_file();
        let mut gate = DaemonFilterGate::new(None, &merge_configs(), dest.path(), None)
            .expect("a merge directive alone builds a gate");

        assert!(
            !gate.allows("sub/bait.txt", false).unwrap(),
            "sub/.rsync-filter excludes bait.txt, so the receiver must refuse it"
        );
        assert!(
            gate.allows("sub/keep.txt", false).unwrap(),
            "the sibling control must not be swept up"
        );
    }

    /// The merge file governs its own directory, not the whole tree.
    ///
    /// Upstream reads `sub/.rsync-filter` while processing `sub`, so a
    /// same-named file at the destination root is judged by the root's rules -
    /// of which there are none here. Without this the first test would also
    /// pass on a gate that simply applied every merge file everywhere.
    #[test]
    fn a_merge_file_does_not_reach_outside_its_directory() {
        let dest = dest_with_merge_file();
        let mut gate = DaemonFilterGate::new(None, &merge_configs(), dest.path(), None)
            .expect("a merge directive alone builds a gate");

        assert!(
            gate.allows("bait.txt", false).unwrap(),
            "a root-level name is not governed by sub/.rsync-filter"
        );
        assert!(
            !gate.allows("sub/bait.txt", false).unwrap(),
            "the same name inside sub/ still is"
        );
    }

    /// Directory changes both ways, so the loaded-directory cache cannot pass
    /// by loading once and never reloading, nor by never caching a miss.
    #[test]
    fn the_verdict_follows_the_directory_back_and_forth() {
        let dest = dest_with_merge_file();
        let mut gate = DaemonFilterGate::new(None, &merge_configs(), dest.path(), None)
            .expect("a merge directive alone builds a gate");

        assert!(!gate.allows("sub/bait.txt", false).unwrap());
        assert!(gate.allows("bait.txt", false).unwrap());
        assert!(!gate.allows("sub/bait.txt", false).unwrap());
        assert!(gate.allows("bait.txt", false).unwrap());
    }

    /// With no merge directive live - which is what the gate is handed when
    /// `--delete` is absent - the module's plain rules still apply and the
    /// merge file on disk is not consulted.
    ///
    /// MEASURED: pushing into the same module WITHOUT `--delete`, real rsync
    /// 3.5.0 writes `sub/bait.txt` and exits 0, because nothing on the
    /// receiving side calls `change_local_filter_dir` outside the delete pass.
    #[test]
    fn without_merge_configs_the_merge_file_is_not_read() {
        let dest = dest_with_merge_file();
        let globals =
            FilterSet::from_rules(vec![FilterRule::exclude("plain.txt")]).expect("compiles");
        let mut gate = DaemonFilterGate::new(Some(&globals), &[], dest.path(), None)
            .expect("plain rules alone build a gate");

        assert!(
            gate.allows("sub/bait.txt", false).unwrap(),
            "the merge file must stay unread when no merge directive is live"
        );
        assert!(
            !gate.allows("plain.txt", false).unwrap(),
            "the module's plain rules apply with or without the delete pass"
        );
    }

    /// An anchored module rule is matched against the module-relative path,
    /// whichever module directory the push lands in.
    ///
    /// MEASURED against a rsync 3.5.2 daemon with `exclude = /a1` and
    /// `exclude = /d/a1`: a push of `a1` and `d/a1` into the module root, and
    /// of `a1` into `mod/d/`, ends `ERROR: daemon refused to receive file`
    /// for each excluded name, exit 23. upstream: clientserver.c:937-956
    /// parses the rules with `XFLG_ABS_IF_SLASH`, and rule_matches() prefixes
    /// an absolute rule's name with `curr_dir + module_dirlen + 1`
    /// (exclude.c:1022-1027).
    #[test]
    fn an_anchored_rule_matches_relative_to_the_module_root() {
        let module = tempfile::tempdir().expect("tempdir");
        let sub = module.path().join("d");
        fs::create_dir_all(&sub).expect("create d");
        let globals = FilterSet::from_rules(vec![
            FilterRule::exclude("/a1").with_abs_path(true),
            FilterRule::exclude("/d/a1").with_abs_path(true),
        ])
        .expect("compiles");

        let mut root =
            DaemonFilterGate::new(Some(&globals), &[], module.path(), Some(module.path()))
                .expect("plain rules build a gate");
        assert!(
            !root.allows("a1", false).unwrap(),
            "/a1 names the module's a1"
        );
        assert!(
            !root.allows("d/a1", false).unwrap(),
            "/d/a1 names the module's d/a1"
        );
        assert!(
            root.allows("keep", false).unwrap(),
            "an unnamed sibling is kept"
        );
        assert!(
            root.allows("d/keep", false).unwrap(),
            "an unnamed nested sibling is kept"
        );

        let mut nested = DaemonFilterGate::new(Some(&globals), &[], &sub, Some(module.path()))
            .expect("plain rules build a gate");
        assert!(
            !nested.allows("a1", false).unwrap(),
            "a1 under mod/d/ is the module's d/a1"
        );
        assert!(
            nested.allows("d/a1", false).unwrap(),
            "mod/d/d/a1 is not named by either rule"
        );
    }

    /// A push into an in-module symlink is judged by the alias path, as
    /// upstream's spelled `curr_dir` is (util1.c change_dir).
    ///
    /// MEASURED against rsync 3.5.2 with `exclude = /secret/` and
    /// `blink -> secret/`: pushing `f0` to `mod/blink/` writes `secret/f0`
    /// and exits 0. A gate anchored at the resolved destination would see
    /// `secret/f0` and refuse it.
    #[cfg(unix)]
    #[test]
    fn a_push_through_an_in_module_symlink_is_judged_by_the_alias_name() {
        let module = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(module.path().join("secret")).expect("create secret");
        std::os::unix::fs::symlink("secret/", module.path().join("blink")).expect("symlink");
        let globals =
            FilterSet::from_rules(vec![FilterRule::exclude("/secret/***").with_abs_path(true)])
                .expect("compiles");

        let alias = module.path().join("blink");
        let mut through_alias =
            DaemonFilterGate::new(Some(&globals), &[], &alias, Some(module.path()))
                .expect("plain rules build a gate");
        assert!(
            through_alias.allows("f0", false).unwrap(),
            "blink/f0 is not named by /secret/"
        );

        let direct = module.path().join("secret");
        let mut into_secret =
            DaemonFilterGate::new(Some(&globals), &[], &direct, Some(module.path()))
                .expect("plain rules build a gate");
        assert!(
            !into_secret.allows("f0", false).unwrap(),
            "secret/f0 is named by /secret/ when the destination is spelled secret"
        );
    }

    /// A module that declares nothing has no gate, so the passes skip the probe
    /// entirely.
    #[test]
    fn an_empty_module_builds_no_gate() {
        let dest = dest_with_merge_file();
        assert!(DaemonFilterGate::new(None, &[], dest.path(), None).is_none());
    }

    /// A name must not be judged without the rules of a FIFO: the module may
    /// hide it.
    #[cfg(unix)]
    #[test]
    fn a_fifo_under_the_merge_files_name_stops_the_run() {
        let dest = tempfile::tempdir().expect("tempdir");
        fs::create_dir(dest.path().join("sub")).expect("create sub");
        fast_io::mkfifo(&dest.path().join("sub/.rsync-filter"), 0o600_u32).expect("mkfifo");
        let mut gate = DaemonFilterGate::new(None, &merge_configs(), dest.path(), None)
            .expect("a live merge rule needs a gate");
        assert!(gate.allows("sub", true).unwrap());
        for error in [
            gate.allows("sub/bait.txt", false).unwrap_err(),
            gate.refuses_ancestor("sub/d/bait.txt").unwrap_err(),
        ] {
            assert!(filters::PerDirMergeStop::of(&error).is_some(), "{error}");
        }
    }
}
