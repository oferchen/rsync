//! The form in which the sender opens its source operands on Windows.
//!
//! An operand is split into its walk base and its name as the user wrote it,
//! because the markers `/`, `/.` and `/./` are part of that spelling. The base
//! is then converted once with [`fast_io::literal_path`], and every name of the
//! walk is joined to it, so `f.` opens `f.` and not its neighbour `f`.
//!
//! On other systems nothing is converted.

use std::borrow::Cow;
#[cfg(windows)]
use std::ffi::OsString;
use std::io;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use fast_io::{LiteralRoot, stays_below};

use super::super::GeneratorContext;
use super::super::filters::FilesFromEntry;

/// The name `path` is transferred under: what follows `base`, or all of it when
/// it does not lie below `base`, as an operand with a drive under `--relative`.
///
/// A name has `/` between its parts on every platform, as on the wire and in
/// messages. The literal form of a Windows path has `\`.
pub(super) fn name_below<'a>(base: &Path, path: &'a Path) -> Cow<'a, Path> {
    path.strip_prefix(base).map_or_else(
        |_| slashed(fast_io::plain_path(path)),
        |name| slashed(name.into()),
    )
}

/// `name` with `/` between its parts, also after a drive or a share.
pub(super) fn slashed(name: Cow<'_, Path>) -> Cow<'_, Path> {
    #[cfg(windows)]
    if name.as_os_str().as_encoded_bytes().contains(&b'\\') {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};

        const BACKSLASH: u16 = b'\\' as u16;
        const SLASH: u16 = b'/' as u16;
        let units: Vec<u16> = name
            .as_os_str()
            .encode_wide()
            .map(|unit| if unit == BACKSLASH { SLASH } else { unit })
            .collect();
        return Cow::Owned(OsString::from_wide(&units).into());
    }
    name
}

/// The directory `path` is opened below, as the user wrote it, and the rest of
/// `path`. The directory is empty for a name in the current directory. `None`
/// when `path` is transferred under all of its text.
fn split_at_base<'a>(base: &'a Path, path: &'a Path) -> Option<(&'a Path, &'a Path)> {
    if let Ok(rest) = path.strip_prefix(base) {
        return Some((base, rest));
    }
    match path.components().next() {
        Some(Component::Prefix(_)) if path.has_root() => None,
        Some(Component::Prefix(drive)) => {
            let drive = Path::new(drive.as_os_str());
            Some((drive, path.strip_prefix(drive).ok()?))
        }
        _ => Some((Path::new(""), path)),
    }
}

impl GeneratorContext {
    /// Converts the walk base and the path of an operand.
    ///
    /// A name with `..` stays as it is: a literal path would resolve it, and
    /// the peer must see and refuse the name the user wrote. The run ends there
    /// (#9148), so nothing is read from the path. A `..` before a `/./` is in
    /// the base and is resolved.
    pub(in crate::generator) fn open_literally(
        &mut self,
        base: PathBuf,
        path: PathBuf,
    ) -> io::Result<(PathBuf, PathBuf)> {
        if !cfg!(windows) {
            return Ok((base, path));
        }
        let Some((given, rest)) = split_at_base(&base, &path) else {
            let path = fast_io::literal_path(&path)?.into_owned();
            return Ok((base, path));
        };
        if !stays_below(rest) {
            return Ok((base, path));
        }
        let root = if given.as_os_str().is_empty() {
            LiteralRoot::current_dir()?
        } else {
            LiteralRoot::new(given.to_path_buf())?
        };
        let open = root.open().to_path_buf();
        let path = if rest.as_os_str().is_empty() {
            open.clone()
        } else {
            open.join(rest)
        };
        self.remember_literal_source(root);
        Ok((open, path))
    }

    /// Converts the source directory of a `--files-from` list once and joins
    /// its entries to it.
    ///
    /// The entries at the returned indices do not lie below it. The indices are
    /// in ascending order. Only Windows has such lines: `C:/x`, `\x` and `..\x`
    /// replace or leave the directory they are joined to, where 3.5.2 sees a
    /// plain name. They are not opened.
    pub(super) fn open_list_literally<'a>(
        &mut self,
        base_dir: &'a Path,
        entries: &'a [FilesFromEntry],
    ) -> io::Result<OpenedList<'a>> {
        if !cfg!(windows) {
            return Ok((Cow::Borrowed(base_dir), Cow::Borrowed(entries), Vec::new()));
        }
        let root = LiteralRoot::new(base_dir.to_path_buf())?;
        let mut outside = Vec::new();
        let mut opened = entries.to_vec();
        for (index, entry) in opened.iter_mut().enumerate() {
            match (
                literal_below(&root, &entry.base),
                literal_below(&root, &entry.path),
            ) {
                (Some(base), Some(path)) => {
                    entry.base = base;
                    entry.path = path;
                }
                _ => outside.push(index),
            }
        }
        let open = root.open().to_path_buf();
        self.remember_literal_source(root);
        Ok((Cow::Owned(open), Cow::Owned(opened), outside))
    }

    /// Makes `root` the source directory of the entries that follow.
    fn remember_literal_source(&mut self, root: LiteralRoot) {
        let known = self
            .literal_sources
            .iter()
            .find(|(_, known)| {
                known.open() == root.open() && known.given().as_os_str() == root.given().as_os_str()
            })
            .map(|(base, _)| Arc::clone(base));
        let base = known.unwrap_or_else(|| {
            let base: Arc<Path> = Arc::from(root.open());
            self.literal_sources.push((Arc::clone(&base), root));
            base
        });
        self.last_source_base = Some(base);
    }

    /// `path` of the walk as the user would write it: below the source
    /// directory being walked, else below the longest one that holds it.
    pub(in crate::generator) fn shown<'a>(&self, path: &'a Path) -> Cow<'a, Path> {
        let walked = self.last_source_base.as_ref();
        self.literal_sources
            .iter()
            .filter(|(_, root)| path.starts_with(root.open()))
            .max_by_key(|(base, root)| {
                (
                    walked.is_some_and(|walked| Arc::ptr_eq(walked, base)),
                    root.open().as_os_str().len(),
                )
            })
            .map_or_else(|| fast_io::plain_path(path), |(_, root)| root.shown(path))
    }

    /// A base from `source_bases` as the user wrote it for its own entries.
    pub(in crate::generator) fn shown_base<'a>(&self, base: &'a Arc<Path>) -> Cow<'a, Path> {
        self.literal_sources
            .iter()
            .find(|(known, _)| Arc::ptr_eq(known, base))
            .map_or_else(|| self.shown(base), |(_, root)| root.shown(base))
    }

    /// The source `path` of entry `ndx` as the user wrote it for that entry.
    pub(in crate::generator) fn shown_source<'a>(
        &self,
        ndx: usize,
        path: &'a Path,
    ) -> Cow<'a, Path> {
        self.literal_sources
            .iter()
            .find(|(known, _)| Arc::ptr_eq(known, &self.source_bases[ndx]))
            .map_or_else(|| self.shown(path), |(_, root)| root.shown(path))
    }

    /// [`Self::shown_source`] as text, built only when a message names it.
    pub(in crate::generator) fn source_display(&self, ndx: usize, path: &Path) -> String {
        self.shown_source(ndx, path).display().to_string()
    }

    /// The source bases of `range` for the file-list trace.
    pub(in crate::generator) fn shown_source_bases(
        &self,
        range: Range<usize>,
    ) -> Cow<'_, [Arc<Path>]> {
        let bases = self.source_bases.get(range).unwrap_or(&[]);
        if self.literal_sources.is_empty() || !logging::debug_gte(logging::DebugFlag::Flist, 3) {
            return Cow::Borrowed(bases);
        }
        bases
            .iter()
            .map(|base| Arc::from(self.shown_base(base).as_ref()))
            .collect::<Vec<_>>()
            .into()
    }
}

/// The source directory of a list, its entries, and the indices of those that
/// do not lie below it.
type OpenedList<'a> = (Cow<'a, Path>, Cow<'a, [FilesFromEntry]>, Vec<usize>);

/// `path`, which is spelled below the given form of `root`, below its open
/// form.
fn literal_below(root: &LiteralRoot, path: &Path) -> Option<PathBuf> {
    let rest = path.strip_prefix(root.given()).ok()?;
    if !stays_below(rest) {
        return None;
    }
    Some(if rest.as_os_str().is_empty() {
        root.open().to_path_buf()
    } else {
        root.open().join(rest)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_operand_is_split_as_the_user_wrote_it() {
        let split = |base, path| split_at_base(Path::new(base), Path::new(path));
        let pair = |given, rest| Some((Path::new(given), Path::new(rest)));
        assert_eq!(split("src", "src/f."), pair("src", "f."));
        assert_eq!(split("src/", "src/"), pair("src/", ""));
        assert_eq!(split(".", "f."), pair("", "f."));
        assert_eq!(split(".", "./f."), pair(".", "f."));
        assert_eq!(split("/", "/srv/f."), pair("/", "srv/f."));
    }

    #[test]
    fn a_name_that_leaves_its_directory_is_noticed() {
        for name in ["f.", "d. /f ", "./f", "..."] {
            assert!(stays_below(Path::new(name)), "{name}");
        }
        for name in ["..", "a/../b", "/f"] {
            assert!(!stays_below(Path::new(name)), "{name}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_drive_or_a_backslash_leaves_the_source_directory() {
        for name in [r"C:\f", "C:/f", "C:f", r"\f", r"..\f", r"a\..\..\f"] {
            assert!(!stays_below(Path::new(name)), "{name}");
        }
        // Joined part by part, `C:x` would replace `a`.
        assert!(!stays_below(Path::new("a/C:x")));
        let root = LiteralRoot::new(PathBuf::from(r"C:\src")).expect("root");
        let below = |name: &str| literal_below(&root, &Path::new(r"C:\src").join(name));
        assert_eq!(below("d./f "), Some(PathBuf::from(r"\\?\C:\src\d.\f ")));
        for name in ["D:/f", "C:f", r"\f", r"..\f"] {
            assert_eq!(below(name), None, "{name}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn an_operand_with_a_drive_keeps_its_name_under_relative() {
        assert_eq!(split_at_base(Path::new("/"), Path::new("C:/src/f.")), None);
        assert_eq!(
            split_at_base(Path::new("."), Path::new("C:f.")),
            Some((Path::new("C:"), Path::new("f.")))
        );
        // Compared as text: `Path` takes both separators for equal.
        for (path, name) in [
            (r"\\?\C:\src\f.", "C:/src/f."),
            (r"\\?\UNC\server\share\d\f.", "//server/share/d/f."),
        ] {
            let below = name_below(Path::new("/"), Path::new(path));
            assert_eq!(below.as_os_str(), name);
        }
    }
}
