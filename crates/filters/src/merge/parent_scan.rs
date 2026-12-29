//! The directories above the transfer in which a per-directory merge rule
//! named with a path is read once, before the transfer's first directory.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use crate::FilterRule;
use crate::clean_fname::collapse_dot_dot_dirs;

/// A directory above the transfer that holds a merge file to be read.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ParentDir {
    /// The directory, spelled as the walk spells the transfer's first one.
    pub(crate) path: PathBuf,
    /// The directory below the module root (or `/`): `/a/b`, empty at the root.
    pub(crate) prefix: Vec<u8>,
    /// How many levels it lies above `first_dir`.
    pub(crate) levels: usize,
}

/// The directories, outermost first, whose merge file the rule `name` reads
/// ahead of `first_dir`.
///
/// They run from the directory `name` names down to the parent of `first_dir`;
/// `first_dir` itself is read by the ordinary per-directory load. A name
/// without a `/`, or one that leads neither to `first_dir` nor above it, names
/// none.
///
/// `module_root` is a daemon module's directory as the transfer spells it. A
/// leading `/` names it and `..` climbs no higher, so nothing above it is read.
/// The result keeps that spelling: a daemon that has given up its privileges
/// may be unable to search the directories above the module.
///
/// # Upstream Reference
///
/// - `exclude.c:696-750` parse_merge_name() - the name made absolute;
///   `sanitize_path()` for a daemon module.
/// - `exclude.c:785-847` setup_merge_file() - the scan, which runs only when
///   the named directory is a prefix of the first directory.
pub(crate) fn parent_scan_dirs(
    name: &str,
    first_dir: &Path,
    module_root: Option<&Path>,
) -> Vec<ParentDir> {
    let Some((named_dir, _)) = name.rsplit_once('/') else {
        return Vec::new();
    };
    let absolute;
    let (root, below) = if let Some(root) = module_root {
        let first = names(first_dir);
        let Some(below) = first.strip_prefix(names(root).as_slice()) else {
            return Vec::new();
        };
        (root.to_path_buf(), below.to_vec())
    } else {
        let Ok(path) = std::path::absolute(first_dir) else {
            return Vec::new();
        };
        absolute = collapse_dot_dot_dirs(&path);
        let root = absolute
            .components()
            .take_while(|component| !matches!(component, Component::Normal(_)))
            .collect();
        (root, names(&absolute))
    };

    let mut named = if name.starts_with('/') {
        Vec::new()
    } else {
        below.clone()
    };
    for part in named_dir.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                named.pop();
            }
            part => named.push(OsStr::new(part)),
        }
    }
    if !below.starts_with(&named) {
        return Vec::new();
    }
    (named.len()..below.len())
        .map(|depth| {
            let mut dir = ParentDir {
                path: root.clone(),
                prefix: Vec::new(),
                levels: below.len() - depth,
            };
            for part in &below[..depth] {
                dir.path.push(part);
                dir.prefix.push(b'/');
                dir.prefix
                    .extend_from_slice(&crate::path_pattern_bytes(Path::new(part)));
            }
            dir
        })
        .collect()
}

/// The named components of `path`, without its root and any `.`.
fn names(path: &Path) -> Vec<&OsStr> {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect()
}

/// Turns an anchored rule read in a directory above the transfer into an
/// absolute-path rule below that directory: `/x` read in `/a/b` is `/a/b/x`.
/// A rule that is an absolute-path rule already stays as it is.
///
/// upstream: exclude.c:297-306 add_rule() under `XFLG_ANCHORED2ABS`.
pub(crate) fn anchor_at_parent(mut rule: FilterRule, prefix: &[u8]) -> FilterRule {
    if rule.is_abs_path() || rule.pattern.first() != Some(&b'/') {
        return rule;
    }
    let mut pattern = prefix.to_vec();
    pattern.append(&mut rule.pattern);
    rule.pattern = pattern;
    rule.with_abs_path(true)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const FIRST: &str = "/tmp/opd/top/mid/src";

    fn scan(name: &str, first_dir: &str, module: Option<&str>) -> Vec<String> {
        parent_scan_dirs(name, Path::new(first_dir), module.map(Path::new))
            .into_iter()
            .map(|dir| dir.path.display().to_string())
            .collect()
    }

    /// `-F` is `: /.rsync-filter`. rsync 3.5.2 (FILTER4 trace) reads the file
    /// in `/` and in every directory down to the parent of the transfer.
    #[test]
    fn a_name_at_the_root_names_every_directory_above() {
        assert_eq!(
            scan("/.f", FIRST, None),
            ["/", "/tmp", "/tmp/opd", "/tmp/opd/top", "/tmp/opd/top/mid"]
        );
    }

    #[test]
    fn a_named_directory_above_starts_there() {
        let both = ["/tmp/opd/top", "/tmp/opd/top/mid"];
        assert_eq!(scan("/tmp/opd/top/.f", FIRST, None), both);
        assert_eq!(scan("../../.f", FIRST, None), both);
        assert_eq!(scan("./../x/../.f", FIRST, None), ["/tmp/opd/top/mid"]);
    }

    #[test]
    fn a_name_that_leads_elsewhere_names_nothing() {
        for name in [
            ".f",
            "sub/.f",
            "/tmp/opd/other/.f",
            "/tmp/opd/to/.f",
            "/tmp/opd/top/mid/src/.f",
        ] {
            assert!(scan(name, FIRST, None).is_empty(), "{name}");
        }
    }

    /// The owner of a file above the module must not decide what the module
    /// serves, and its content must not reach a client.
    #[test]
    fn nothing_above_a_module_is_named() {
        let mid = Some("/tmp/opd/top/mid");
        for name in ["/.f", "../../../../.f", "/../../.f"] {
            assert_eq!(scan(name, FIRST, mid), ["/tmp/opd/top/mid"], "{name}");
        }
        assert_eq!(
            scan("/top/.f", FIRST, Some("/tmp/opd")),
            ["/tmp/opd/top", "/tmp/opd/top/mid"]
        );
        // The full path of a module is no name inside it.
        assert!(scan("/tmp/opd/top/mid/.f", FIRST, mid).is_empty());
        // The module itself has nothing above it.
        assert!(scan("/.f", "/tmp/opd", Some("/tmp/opd")).is_empty());
    }

    /// A module entered before the privilege drop is served as `.`, and the
    /// directories above it may be closed to the process.
    #[test]
    fn a_module_served_as_the_working_directory_keeps_that_spelling() {
        let dirs = parent_scan_dirs("/.f", Path::new("./d/e"), Some(Path::new(".")));
        let spelled: Vec<_> = dirs
            .iter()
            .map(|dir| (dir.path.to_str().unwrap(), dir.prefix.as_slice()))
            .collect();
        assert_eq!(spelled, [(".", &b""[..]), ("./d", &b"/d"[..])]);
    }

    #[test]
    fn an_anchored_rule_is_bound_to_the_directory_of_its_file() {
        let anchored = anchor_at_parent(FilterRule::exclude("/x"), b"/a/b");
        assert_eq!(anchored.pattern(), b"/a/b/x");
        assert!(anchored.is_abs_path());
        let plain = anchor_at_parent(FilterRule::exclude("x"), b"/a/b");
        assert_eq!(plain.pattern(), b"x");
        assert!(!plain.is_abs_path());
        let absolute = FilterRule::exclude("/x").with_abs_path(true);
        assert_eq!(anchor_at_parent(absolute, b"/a/b").pattern(), b"/x");
    }
}
