//! Literal Windows paths: the only place that builds a `\\?\` path.
//!
//! Win32 rewrites a path before the file system sees it. It cuts dots and
//! spaces off the end of a name, so `f.` opens `f`, and off a name of nothing
//! else, so `dest\...` opens `dest`. It reads `NUL` as a device and refuses
//! paths of more than 260 characters. NTFS has none of these limits, and a name
//! from a peer has to reach the file it names. `\\?\` turns the rewriting off.
//!
//! It also turns off what a caller may rely on: `.`, `..` and `/` are ordinary
//! characters in such a path. [`literal_path`] therefore resolves them itself.
//! A name joined to the result later must have been checked before.
//!
//! `std::path::absolute` cannot do the conversion. It calls
//! `GetFullPathNameW`, which cuts the end of the last name: `d.` becomes `d`.
//!
//! On other platforms a path is literal as it stands.
//!
//! upstream: none. rsync runs on Windows through Cygwin, whose
//! `get_nt_native_path()` (path.cc:467-501) hands NT the name unchanged.

use std::borrow::Cow;
use std::io;
use std::path::{Component, Path, PathBuf};

/// The form of `path` that opens exactly the file it names.
///
/// On Windows:
///
/// - `C:\a`, `C:/a`: `\\?\C:\a`.
/// - `\\server\share\a`: `\\?\UNC\server\share\a`.
/// - `a`, `\a`, `C:a`: joined to the current directory, to the root of its
///   drive, or to the current directory of drive `C:`.
/// - `//?/C:/a`, `\\.\C:\a`: `\\?\C:\a`, and the same for a share or a volume.
///   Win32 takes only `\\?\`, written with backslashes, as it stands.
/// - `\\?\...`, `\??\...` and a device such as `\\.\NUL`: unchanged.
///
/// `.`, `..`, doubled separators and a separator at the end are resolved in the
/// text, as Win32 does; `..` stops at the root.
///
/// # Errors
///
/// Returns the error of reading the current directory. Only a path that depends
/// on it can fail.
pub fn literal_path(path: &Path) -> io::Result<Cow<'_, Path>> {
    #[cfg(windows)]
    {
        use std::ffi::OsString;
        use std::os::windows::ffi::{OsStrExt, OsStringExt};

        let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        Ok(match wide::literal(&wide, current_dir)? {
            Some(literal) => Cow::Owned(PathBuf::from(OsString::from_wide(&literal))),
            None => Cow::Borrowed(path),
        })
    }
    #[cfg(not(windows))]
    {
        Ok(Cow::Borrowed(path))
    }
}

/// [`literal_path`] for a directory that is joined to the destination when it
/// is relative, and is unchanged then.
///
/// # Errors
///
/// Same as [`literal_path`].
pub fn literal_unless_relative(dir: &Path) -> io::Result<Cow<'_, Path>> {
    match dir.components().next() {
        Some(Component::Prefix(_) | Component::RootDir) => literal_path(dir),
        _ => Ok(Cow::Borrowed(dir)),
    }
}

/// `path` joined to the current directory when it is relative, as text to show.
///
/// On Windows this keeps the names `std::path::absolute` cuts.
///
/// # Errors
///
/// Returns the error of reading the current directory.
pub fn absolute_path(path: &Path) -> io::Result<PathBuf> {
    if cfg!(windows) {
        literal_path(path).map(|literal| plain_path(&literal).into_owned())
    } else {
        std::path::absolute(path)
    }
}

/// The inverse of [`literal_path`] for text: `\\?\C:\a` as `C:\a` and
/// `\\?\UNC\server\share\a` as `\\server\share\a`. Other paths are unchanged.
///
/// For messages only: opening the result can reach another file.
#[must_use]
pub fn plain_path(path: &Path) -> Cow<'_, Path> {
    #[cfg(windows)]
    {
        use std::ffi::OsString;
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use std::path::Prefix;

        if matches!(
            path.components().next(),
            Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::VerbatimDisk(_) | Prefix::VerbatimUNC(..))
        ) {
            let units: Vec<u16> = path.as_os_str().encode_wide().collect();
            if let Some(plain) = wide::plain(&units) {
                return Cow::Owned(PathBuf::from(OsString::from_wide(&plain)));
            }
        }
    }
    Cow::Borrowed(path)
}

/// Whether `name`, joined to a directory, stays below it.
///
/// On Windows a drive, a share, a leading separator and a `..` between `\`
/// lead out of the directory, and so does a part such as `C:x` further on:
/// joined by itself it replaces everything before it.
#[must_use]
pub fn stays_below(name: &Path) -> bool {
    name.components().all(|part| match part {
        Component::CurDir => true,
        Component::Normal(text) => matches!(
            Path::new(text).components().next(),
            Some(Component::Normal(_))
        ),
        _ => false,
    })
}

/// The current directory, or that of `drive` when one is given.
///
/// Win32 has one current directory. The command processor keeps those of the
/// other drives in environment variables such as `=D:`, where
/// `GetFullPathNameW` looks for them too, but it cuts dots and spaces off the
/// end. The variable has the uncut text. Without one it is the drive's root.
///
/// See <https://devblogs.microsoft.com/oldnewthing/20100506-00/?p=14133>.
#[cfg(windows)]
fn current_dir(drive: Option<u16>) -> io::Result<Vec<u16>> {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    let current: Vec<u16> = std::env::current_dir()?.as_os_str().encode_wide().collect();
    match drive {
        Some(drive) if !wide::is_on_drive(&current, drive) => {
            let name = OsString::from_wide(&[u16::from(b'='), drive, u16::from(b':')]);
            let kept = std::env::var_os(name).map(|dir| dir.encode_wide().collect());
            wide::dir_of_drive(drive, kept).ok_or_else(|| {
                io::Error::from_raw_os_error(
                    windows_sys::Win32::Foundation::ERROR_PATH_NOT_FOUND.cast_signed(),
                )
            })
        }
        _ => Ok(current),
    }
}

/// A directory the user named, converted once, before any name is joined to it.
///
/// Names are joined to [`open`](Self::open). Messages, logs and everything a
/// peer sees use [`shown`](Self::shown), which gives the user's spelling back.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LiteralRoot {
    open: PathBuf,
    given: PathBuf,
}

impl LiteralRoot {
    /// Converts `given`.
    ///
    /// # Errors
    ///
    /// Same as [`literal_path`].
    pub fn new(given: PathBuf) -> io::Result<Self> {
        // A name joined to an empty path is relative, which Win32 rewrites.
        let named = if cfg!(windows) && given.as_os_str().is_empty() {
            Path::new(".")
        } else {
            &given
        };
        let open = literal_path(named)?.into_owned();
        Ok(Self { open, given })
    }

    /// The current directory, whose names are shown without a directory.
    ///
    /// # Errors
    ///
    /// Same as [`literal_path`].
    pub fn current_dir() -> io::Result<Self> {
        Ok(Self {
            open: literal_path(Path::new("."))?.into_owned(),
            given: PathBuf::new(),
        })
    }

    /// The path for the file system.
    #[must_use]
    pub fn open(&self) -> &Path {
        &self.open
    }

    /// The path as the user wrote it.
    #[must_use]
    pub fn given(&self) -> &Path {
        &self.given
    }

    /// The directory that holds this one. It is `.` when the user named no
    /// directory, and a root holds itself.
    #[must_use]
    pub fn parent(&self) -> Self {
        let of = |path: &Path| match path.parent() {
            Some(parent) if parent.as_os_str().is_empty() => PathBuf::from("."),
            Some(parent) => parent.to_path_buf(),
            None if path.as_os_str().is_empty() => PathBuf::from("."),
            None => path.to_path_buf(),
        };
        Self {
            open: of(&self.open),
            given: of(&self.given),
        }
    }

    /// `path` as the user would write it: a path below [`open`](Self::open)
    /// is shown below [`given`](Self::given), any other as [`plain_path`]
    /// gives it.
    #[must_use]
    pub fn shown<'a>(&self, path: &'a Path) -> Cow<'a, Path> {
        if self.open == self.given {
            return Cow::Borrowed(path);
        }
        match path.strip_prefix(&self.open) {
            Ok(rest) if rest.as_os_str().is_empty() => Cow::Owned(self.given.clone()),
            Ok(rest) => Cow::Owned(self.given.join(rest)),
            Err(_) => plain_path(path),
        }
    }
}

/// The conversion on UTF-16 text, apart from the platform so that its rules are
/// tested everywhere.
#[cfg(any(windows, test))]
mod wide {
    use std::io;

    const SEP: u16 = b'\\' as u16;
    const SLASH: u16 = b'/' as u16;
    const COLON: u16 = b':' as u16;
    const DOT: u16 = b'.' as u16;
    const QUERY: u16 = b'?' as u16;

    /// `\\?\`
    const LITERAL: [u16; 4] = [SEP, SEP, QUERY, SEP];
    /// `\??\`, the same directory of the NT namespace
    const NT: [u16; 4] = [SEP, QUERY, QUERY, SEP];
    /// `UNC\`, which follows `\\?\`
    const UNC: [u16; 4] = [b'U' as u16, b'N' as u16, b'C' as u16, SEP];

    const fn is_sep(unit: u16) -> bool {
        unit == SEP || unit == SLASH
    }

    fn is_letter(unit: u16) -> bool {
        u8::try_from(unit).is_ok_and(|byte| byte.is_ascii_alphabetic())
    }

    /// The drive letter and what follows the colon.
    fn split_drive(path: &[u16]) -> Option<(u16, &[u16])> {
        match path {
            [letter, COLON, rest @ ..] if is_letter(*letter) => Some((*letter, rest)),
            _ => None,
        }
    }

    /// Whether the absolute `path` lies on `drive`.
    pub(super) fn is_on_drive(path: &[u16], drive: u16) -> bool {
        let path = path.strip_prefix(&LITERAL).unwrap_or(path);
        let lower = |unit: u16| if is_letter(unit) { unit | 0x20 } else { unit };
        split_drive(path).is_some_and(|(letter, _)| lower(letter) == lower(drive))
    }

    /// The current directory of `drive`, given the text that was `kept` for it.
    /// `None` when that text is no absolute path on this drive.
    pub(super) fn dir_of_drive(drive: u16, kept: Option<Vec<u16>>) -> Option<Vec<u16>> {
        let Some(dir) = kept else {
            return Some(vec![drive, COLON, SEP]);
        };
        let path = dir.strip_prefix(&LITERAL).unwrap_or(&dir);
        (is_on_drive(path, drive) && absolute(path).is_some()).then_some(dir)
    }

    /// The literal form of `path`, or `None` when it is to be used as it is.
    /// `current_dir` gives the current directory, of a drive if one is named.
    pub(super) fn literal(
        path: &[u16],
        current_dir: impl Fn(Option<u16>) -> io::Result<Vec<u16>>,
    ) -> io::Result<Option<Vec<u16>>> {
        if path.is_empty() || path.starts_with(&LITERAL) || path.starts_with(&NT) {
            return Ok(None);
        }
        let below_current = |drive| -> io::Result<Vec<u16>> {
            let dir = current_dir(drive)?;
            // A process can be started in a literal directory. Its prefix must
            // not be read as the start of a share.
            let found = match &dir[..] {
                literal if literal.starts_with(&LITERAL) => None,
                [a, b, DOT | QUERY, c, names @ ..] if is_sep(*a) && is_sep(*b) && is_sep(*c) => {
                    below_device(names)
                }
                other => absolute(other),
            };
            Ok(found.unwrap_or(dir))
        };
        let (mut out, rest) = match path {
            [a, b, DOT | QUERY, c, names @ ..] if is_sep(*a) && is_sep(*b) && is_sep(*c) => {
                return Ok(below_device(names));
            }
            [a, b, ..] if is_sep(*a) && is_sep(*b) => return Ok(absolute(path)),
            [a, rest @ ..] if is_sep(*a) => {
                let mut root = below_current(None)?;
                root.truncate(root_len(&root));
                (root, rest)
            }
            _ => match split_drive(path) {
                Some((_, [unit, ..])) if is_sep(*unit) => return Ok(absolute(path)),
                Some((drive, rest)) => (below_current(Some(drive))?, rest),
                None => (below_current(None)?, path),
            },
        };
        push(&mut out, rest);
        Ok(Some(out))
    }

    /// `path` without its literal prefix, or `None` when it has none that
    /// names a drive or a share.
    pub(super) fn plain(path: &[u16]) -> Option<Vec<u16>> {
        let names = path.strip_prefix(&LITERAL)?;
        if let Some(share) = names.strip_prefix(&UNC) {
            return Some([&[SEP, SEP], share].concat());
        }
        split_drive(names).map(|_| names.to_vec())
    }

    /// The literal form of `\\.\` or `//?/` followed by `names`, or `None` for a
    /// device, which Win32 has to read.
    fn below_device(names: &[u16]) -> Option<Vec<u16>> {
        let mut parts = names.splitn(2, |unit| is_sep(*unit));
        let device = parts.next()?;
        let rest = parts.next()?;
        let is = |name: &str| {
            let start = device.get(..name.len()).unwrap_or_default();
            String::from_utf16_lossy(start).eq_ignore_ascii_case(name)
        };
        if device.len() == UNC.len() - 1 && is("UNC") {
            return absolute(&[&[SEP, SEP], rest].concat());
        }
        if matches!(split_drive(device), Some((_, []))) {
            return absolute(names);
        }
        if !is("Volume{") {
            return None;
        }
        let mut out = [&LITERAL, device, &[SEP]].concat();
        push(&mut out, rest);
        Some(out)
    }

    /// The literal form of a path that starts at a drive root or a share.
    fn absolute(path: &[u16]) -> Option<Vec<u16>> {
        let mut out = LITERAL.to_vec();
        let rest = match path {
            [a, b, rest @ ..] if is_sep(*a) && is_sep(*b) => {
                let mut parts = rest.splitn(3, |unit| is_sep(*unit));
                let server = parts.next().filter(|part| !part.is_empty())?;
                let share = parts.next().filter(|part| !part.is_empty())?;
                out.extend(UNC);
                out.extend(server);
                out.push(SEP);
                out.extend(share);
                parts.next().unwrap_or_default()
            }
            _ => {
                let (letter, rest) = split_drive(path)?;
                if !rest.first().is_some_and(|unit| is_sep(*unit)) {
                    return None;
                }
                out.extend([letter, COLON]);
                rest
            }
        };
        out.push(SEP);
        push(&mut out, rest);
        Some(out)
    }

    /// Appends the names of `rest` to the literal path `out`.
    fn push(out: &mut Vec<u16>, rest: &[u16]) {
        let root = root_len(out);
        for name in rest.split(|unit| is_sep(*unit)) {
            match name {
                [] | [DOT] => {}
                [DOT, DOT] => {
                    let parent = out.iter().rposition(|unit| *unit == SEP).unwrap_or(0);
                    out.truncate(parent.max(root));
                }
                _ => {
                    if out.last() != Some(&SEP) {
                        out.push(SEP);
                    }
                    out.extend(name);
                }
            }
        }
    }

    /// The length of `\\?\C:\`, `\\?\UNC\server\share\` or, for another literal
    /// path such as a volume, of `\\?\NAME\`.
    fn root_len(path: &[u16]) -> usize {
        let names = path.strip_prefix(&LITERAL).unwrap_or(path);
        let start = path.len() - names.len();
        let (start, depth) = if names.starts_with(&UNC) {
            (start + UNC.len(), 2)
        } else {
            (start, 1)
        };
        path[start..]
            .iter()
            .enumerate()
            .filter(|(_, unit)| **unit == SEP)
            .nth(depth - 1)
            .map_or(path.len(), |(at, _)| start + at + 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convert(path: &str, current: &str) -> String {
        let units = |text: &str| text.encode_utf16().collect::<Vec<u16>>();
        let found = wide::literal(&units(path), |drive| {
            Ok(match drive.and_then(|drive| char::from_u32(drive.into())) {
                Some('D') => units(r"D:\other."),
                _ => units(current),
            })
        })
        .expect("current directory");
        found.map_or_else(
            || path.to_owned(),
            |found| String::from_utf16(&found).expect("UTF-16"),
        )
    }

    fn check(rows: &[(&str, &str)]) {
        for (path, expected) in rows {
            assert_eq!(&convert(path, r"C:\cur."), expected, "{path}");
        }
    }

    /// `C:\cur.` stands for every directory whose own name Win32 would change.
    #[test]
    fn a_name_stays_below_the_directory_it_is_joined_to() {
        for name in ["", "f.", "d. /f ", "./f", "..."] {
            assert!(stays_below(Path::new(name)), "{name}");
        }
        for name in ["..", "a/../b", "/f"] {
            assert!(!stays_below(Path::new(name)), "{name}");
        }
        // Names on other systems, ways out on Windows.
        for name in [
            "C:/f",
            "C:f",
            "a/C:f",
            r"\f",
            r"..\f",
            r"a\..\..\f",
            r"\\s\t\f",
        ] {
            assert_eq!(stays_below(Path::new(name)), !cfg!(windows), "{name}");
        }
    }

    #[test]
    fn every_form_of_a_path_becomes_literal() {
        check(&[
            (r"C:\d\f", r"\\?\C:\d\f"),
            ("C:/d/f", r"\\?\C:\d\f"),
            ("d", r"\\?\C:\cur.\d"),
            (r"\d", r"\\?\C:\d"),
            ("C:d", r"\\?\C:\cur.\d"),
            ("C:", r"\\?\C:\cur."),
            ("D:d", r"\\?\D:\other.\d"),
            (r"C:\", r"\\?\C:\"),
            (r"\", r"\\?\C:\"),
            (".", r"\\?\C:\cur."),
            (r"\\server\share\d", r"\\?\UNC\server\share\d"),
            ("//server/share/d", r"\\?\UNC\server\share\d"),
            (r"\\server\share", r"\\?\UNC\server\share\"),
        ]);
    }

    /// The end of a name is what Win32 would cut, in the last name and before.
    #[test]
    fn dots_and_spaces_at_the_end_of_a_name_stay() {
        check(&[
            ("d.", r"\\?\C:\cur.\d."),
            ("d ", r"\\?\C:\cur.\d "),
            ("d./", r"\\?\C:\cur.\d."),
            (r"C:\d.\f ", r"\\?\C:\d.\f "),
            ("...", r"\\?\C:\cur.\..."),
            (".. ", r"\\?\C:\cur.\.. "),
            ("D:d.", r"\\?\D:\other.\d."),
        ]);
    }

    /// `\\?\` turns off the resolution of these, so none may be left.
    #[test]
    fn dot_names_and_separators_are_resolved_first() {
        check(&[
            (r"C:\a\.\b\..\c", r"\\?\C:\a\c"),
            ("a//b/", r"\\?\C:\cur.\a\b"),
            ("..", r"\\?\C:\"),
            ("../../../x", r"\\?\C:\x"),
            (r"C:\..\x", r"\\?\C:\x"),
            (r"\..\x", r"\\?\C:\x"),
            (r"\\server\share\..\..\x", r"\\?\UNC\server\share\x"),
        ]);
    }

    /// Win32 rewrites the names in these as it does in `C:\d.`.
    #[test]
    fn a_drive_share_or_volume_behind_a_device_prefix_becomes_literal() {
        check(&[
            ("//?/C:/d./f ", r"\\?\C:\d.\f "),
            (r"\\.\C:\d.", r"\\?\C:\d."),
            (r"\\.\c:\a\..\..\d.", r"\\?\c:\d."),
            (r"\\.\C:\", r"\\?\C:\"),
            ("//?/UNC/server/share/d.", r"\\?\UNC\server\share\d."),
            (r"\\.\unc\server\share\d.", r"\\?\UNC\server\share\d."),
            ("//?/Volume{1}/a/../d.", r"\\?\Volume{1}\d."),
        ]);
    }

    #[test]
    fn literal_and_device_paths_are_unchanged() {
        for path in [
            r"\\?\C:\d.",
            r"\\?\UNC\server\share\d",
            r"\??\C:\d",
            r"\\.\PhysicalDrive0",
            r"\\.\C:",
            r"\\.\pipe\p.",
            r"//./NUL",
            "",
        ] {
            assert_eq!(convert(path, r"C:\cur"), path);
        }
    }

    /// A process can be started in a directory given as a literal path.
    #[test]
    fn a_literal_current_directory_is_kept() {
        for (path, current, expected) in [
            ("d", r"\\?\C:\cur", r"\\?\C:\cur\d"),
            (r"\d", r"\\?\C:\cur", r"\\?\C:\d"),
            ("..", r"\\?\C:\cur", r"\\?\C:\"),
            ("d", r"\\?\C:\", r"\\?\C:\d"),
            ("C:d", r"\\?\C:\cur.", r"\\?\C:\cur.\d"),
            (
                "d",
                r"\\?\UNC\server\share\cur",
                r"\\?\UNC\server\share\cur\d",
            ),
            (
                r"\d",
                r"\\?\UNC\server\share\cur",
                r"\\?\UNC\server\share\d",
            ),
            (
                "../../d",
                r"\\?\UNC\server\share\cur",
                r"\\?\UNC\server\share\d",
            ),
            ("d", r"\\?\UNC\server\share", r"\\?\UNC\server\share\d"),
            ("d", r"\\?\Volume{1}\cur", r"\\?\Volume{1}\cur\d"),
            ("d", r"\\.\C:\cur", r"\\?\C:\cur\d"),
            ("..", r"\\server\share\cur", r"\\?\UNC\server\share\"),
            (r"\d", r"\\server\share\cur", r"\\?\UNC\server\share\d"),
        ] {
            assert_eq!(convert(path, current), expected, "{path} in {current}");
        }
    }

    /// The directory kept for another drive can be a literal path as well.
    #[test]
    fn a_literal_directory_of_another_drive_is_kept() {
        let units = |text: &str| text.encode_utf16().collect::<Vec<u16>>();
        for (path, kept, expected) in [
            ("D:d", r"\\?\D:\cur", r"\\?\D:\cur\d"),
            ("D:d.", r"\\?\d:\cur.", r"\\?\d:\cur.\d."),
            ("D:..", r"\\?\D:\cur", r"\\?\D:\"),
            ("D:d", r"D:\cur", r"\\?\D:\cur\d"),
        ] {
            let found = wide::literal(&units(path), |drive| {
                let drive = drive.expect("the path names a drive");
                Ok(wide::dir_of_drive(drive, Some(units(kept))).expect("on this drive"))
            })
            .expect("current directory");
            assert_eq!(found, Some(units(expected)), "{path} in {kept}");
        }
    }

    /// Only a literal path needs its prefix taken off to find the drive.
    #[test]
    fn the_drive_of_a_directory_is_found_in_every_form() {
        let on_c = |path: &str| {
            let units: Vec<u16> = path.encode_utf16().collect();
            wide::is_on_drive(&units, u16::from(b'C'))
        };
        assert!(on_c(r"C:\d") && on_c(r"c:\d") && on_c(r"\\?\C:\d"));
        assert!(!on_c(r"D:\d") && !on_c(r"\\server\share"));
    }

    #[test]
    fn the_plain_form_gives_the_text_back() {
        for (literal, plain) in [
            (r"\\?\C:\d.\f ", Some(r"C:\d.\f ")),
            (r"\\?\UNC\server\share\d", Some(r"\\server\share\d")),
            (r"\\?\Volume{1}\d", None),
            (r"C:\d", None),
        ] {
            let units: Vec<u16> = literal.encode_utf16().collect();
            let found = wide::plain(&units).map(|units| String::from_utf16(&units).unwrap());
            assert_eq!(found.as_deref(), plain, "{literal}");
        }
    }

    #[test]
    fn the_parent_keeps_both_forms() {
        let root = LiteralRoot {
            open: PathBuf::from("/cur/f"),
            given: PathBuf::from("f"),
        };
        let parent = root.parent();
        assert_eq!(parent.open(), Path::new("/cur"));
        assert_eq!(parent.given(), Path::new("."));
    }

    /// `.` in place of a root would be the current directory.
    #[test]
    fn a_root_is_its_own_parent() {
        let same = |path: &str| LiteralRoot {
            open: PathBuf::from(path),
            given: PathBuf::from(path),
        };
        let root = if cfg!(windows) { r"\\?\C:\" } else { "/" };
        let parent = same(root).parent();
        assert_eq!(parent.open(), Path::new(root));
        assert_eq!(parent.given(), Path::new(root));
        let nameless = same("").parent();
        assert_eq!(nameless.open(), Path::new("."));
    }

    /// `D:x` must not open the neighbour of the directory it names.
    #[test]
    fn the_directory_of_another_drive_keeps_its_last_dot() {
        let units = |text: &str| text.encode_utf16().collect::<Vec<u16>>();
        for (kept, dir) in [
            (Some(r"D:\other."), Some(r"D:\other.")),
            (Some(r"\\?\d:\other "), Some(r"\\?\d:\other ")),
            (None, Some(r"D:\")),
            (Some(r"E:\other"), None),
            (Some("D:other"), None),
            (Some(""), None),
        ] {
            assert_eq!(
                wide::dir_of_drive(u16::from(b'D'), kept.map(units)),
                dir.map(units),
                "{kept:?}"
            );
        }
    }

    /// A root is converted once. A path below it must not read the current
    /// directory again, or a transfer would pay for it with every file.
    #[test]
    fn a_path_below_a_converted_root_reads_no_current_directory() {
        let units = |text: &str| text.encode_utf16().collect::<Vec<u16>>();
        let reads = |path: &str| {
            let count = std::cell::Cell::new(0);
            wide::literal(&units(path), |_| {
                count.set(count.get() + 1);
                Ok(units(r"C:\cur"))
            })
            .expect("current directory");
            count.get()
        };
        assert_eq!(reads(r"\\?\C:\cur\dest\f."), 0);
        assert_eq!(reads(r"C:\dest\f."), 0);
        assert_eq!(reads(r"\\server\share\f."), 0);
        assert_eq!(reads(r"dest\f."), 1);
    }

    #[test]
    fn a_failed_read_of_the_current_directory_is_an_error() {
        let units: Vec<u16> = "d".encode_utf16().collect();
        assert!(wide::literal(&units, |_| Err(io::Error::other("gone"))).is_err());
    }

    /// Messages and the wire must not show the converted form.
    #[test]
    fn a_path_below_the_root_is_shown_as_the_user_wrote_it() {
        let root = LiteralRoot {
            open: PathBuf::from("/cur/dest"),
            given: PathBuf::from("dest"),
        };
        for (path, shown) in [
            ("/cur/dest/a/f", "dest/a/f"),
            ("/cur/dest", "dest"),
            ("/cur/other", "/cur/other"),
        ] {
            assert_eq!(root.shown(Path::new(path)), Path::new(shown));
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn a_path_is_literal_as_it_stands_elsewhere() {
        for path in ["C:/d", r"\\server\share\d", "d./..", "/d"] {
            assert!(matches!(
                literal_path(Path::new(path)),
                Ok(Cow::Borrowed(same)) if same == Path::new(path)
            ));
        }
    }

    /// `\d` and `C:d` name no directory below the destination either.
    #[cfg(windows)]
    #[test]
    fn only_a_relative_option_directory_is_left_to_be_joined() {
        for relative in ["bk.", r"..\bk.", "./bk "] {
            let found = literal_unless_relative(Path::new(relative)).expect("path");
            assert_eq!(found, Path::new(relative));
        }
        for rooted in [r"C:\bk.", "C:/bk.", r"\bk.", "C:bk.", r"\\server\share\bk."] {
            let found = literal_unless_relative(Path::new(rooted)).expect("path");
            let text = found.to_string_lossy();
            assert!(
                text.starts_with(r"\\?\") && text.ends_with(r"\bk."),
                "{text}"
            );
        }
    }

    /// An empty destination is the current directory, as without conversion.
    #[cfg(windows)]
    #[test]
    fn an_empty_root_is_the_current_directory() {
        let root = LiteralRoot::new(PathBuf::new()).expect("root");
        assert_eq!(root, LiteralRoot::current_dir().expect("current directory"));
        assert_eq!(root.shown(&root.open().join("f.")), Path::new("f."));
    }

    /// The pair that Win32 paths cannot tell apart.
    #[cfg(windows)]
    #[test]
    fn a_literal_path_opens_the_file_it_names() {
        let dir = test_support::create_tempdir();
        let root = LiteralRoot::new(dir.path().to_path_buf()).expect("literal root");
        for name in ["f", "f.", "f ", "..."] {
            std::fs::write(root.open().join(name), name).expect("write");
        }
        for name in ["f", "f.", "f ", "..."] {
            let path = root.open().join(name);
            assert_eq!(std::fs::read_to_string(&path).expect("read"), name);
            assert_eq!(root.shown(&path), dir.path().join(name));
        }
    }
}
