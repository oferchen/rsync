//! Which directories of a name the daemon module's rules hide.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};

use crate::FilterSet;

/// The name of `path` in the module at `root`, or `None` outside it.
///
/// A relative `path` that does not start with `root` is module-relative
/// already: the session may serve the module from its working directory. On
/// Windows either of the two may be in the literal form (`\\?\`).
pub(super) fn module_name<'a>(root: &Path, path: &'a Path) -> Option<Cow<'a, Path>> {
    fn below<'p>(root: &Path, path: &'p Path) -> Option<&'p Path> {
        match path.strip_prefix(root) {
            Ok(name) => Some(name),
            Err(_) if path.has_root() => None,
            Err(_) => Some(path),
        }
    }
    let root = fast_io::plain_path(root);
    match fast_io::plain_path(path) {
        Cow::Borrowed(path) => below(&root, path).map(Cow::Borrowed),
        Cow::Owned(path) => below(&root, &path).map(|name| Cow::Owned(name.to_path_buf())),
    }
}

/// The parts of a module-relative name. A doubled `/` or a `.` is no part of
/// it; left in, it would carry the name past an anchored rule.
pub(super) fn name_parts(name: &Path) -> impl Iterator<Item = &OsStr> {
    name.components()
        .filter(|part| *part != Component::CurDir)
        .map(Component::as_os_str)
}

/// The rules' answers for the directory chain that was asked about last.
///
/// Consecutive names mostly share their directories, so a chain is judged only
/// from the first directory that differs from the previous one. The memory is
/// bounded by the depth of one path.
///
/// Every answer follows from the name and the rules alone. Nothing read from
/// the file system is kept here: a symlink or a filter file may change between
/// two names.
#[derive(Clone, Debug, Default)]
pub(super) struct HiddenDirs {
    /// The directory asked about last, as it was spelled.
    asked: PathBuf,
    hidden: bool,
    /// Each directory name of the last judged chain, from the module root down,
    /// and whether the rules hide it or a directory above it.
    levels: Vec<(OsString, bool)>,
}

impl HiddenDirs {
    /// Whether `gate` hides `dir` or a directory above it, up to `root`.
    pub(super) fn hides(&mut self, gate: &FilterSet, root: &Path, dir: &Path) -> bool {
        if self.asked.as_os_str() != dir.as_os_str() {
            self.hidden = module_name(root, dir).is_some_and(|name| self.judge(gate, &name));
            let asked = self.asked.as_mut_os_string();
            asked.clear();
            asked.push(dir);
        }
        self.hidden
    }

    fn judge(&mut self, gate: &FilterSet, name: &Path) -> bool {
        let mut hidden = false;
        for (depth, part) in name_parts(name).enumerate() {
            if self
                .levels
                .get(depth)
                .is_none_or(|(known, _)| known != part)
            {
                self.levels.truncate(depth);
                self.levels.push((part.to_owned(), hidden));
                if !hidden {
                    let dir: PathBuf = self.levels.iter().map(|(part, _)| part).collect();
                    self.levels[depth].1 = !gate.allows_name(&dir, true);
                }
            }
            hidden = self.levels[depth].1;
        }
        hidden
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// A name that cannot be opened literally keeps its plain form. Taken for a
    /// name outside the module, it would be past every rule.
    #[test]
    fn the_literal_form_of_a_path_names_the_same_entry() {
        for root in [r"C:\mod", r"\\?\C:\mod"] {
            for path in [r"C:\mod\hid\s:x", r"\\?\C:\mod\hid\s:x"] {
                let name = module_name(Path::new(root), Path::new(path));
                assert_eq!(
                    name.as_deref(),
                    Some(Path::new(r"hid\s:x")),
                    "{root} {path}"
                );
            }
            assert!(module_name(Path::new(root), Path::new(r"C:\other")).is_none());
        }
    }
}
