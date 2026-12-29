//! Operand parsing utilities for local copy planning.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Component, Path, PathBuf};

use super::{LocalCopyArgumentError, LocalCopyError};
use crate::operand::{path_from_bytes, split_at_dot_dir};

/// Source operand within a [`LocalCopyPlan`](super::LocalCopyPlan).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SourceSpec {
    path: PathBuf,
    copy_contents: bool,
    relative_prefix_components: Option<usize>,
    has_dot_dir_marker: bool,
    implied_dot_dir: Option<PathBuf>,
    leaves_base: bool,
}

impl SourceSpec {
    /// Builds a source operand.
    ///
    /// `relative_paths` is `--relative`. It scopes the trailing-`..` DOTDIR
    /// rule, which upstream places in the arm `--relative` never reaches - see
    /// [`operand_ends_in_parent_dir`].
    pub(crate) fn from_operand(
        operand: &OsString,
        relative_paths: bool,
    ) -> Result<Self, LocalCopyError> {
        if operand.is_empty() {
            return Err(LocalCopyError::invalid_argument(
                LocalCopyArgumentError::EmptySourceOperand,
            ));
        }

        if operand_is_remote(operand.as_os_str()) {
            return Err(LocalCopyError::invalid_argument(
                LocalCopyArgumentError::RemoteOperandUnsupported,
            ));
        }

        let copy_contents = has_trailing_separator(operand.as_os_str())
            || operand_is_dot_dir(operand.as_os_str())
            || (!relative_paths && operand_ends_in_parent_dir(operand.as_os_str()));
        let has_dot_dir_marker = detect_dot_dir_marker(operand.as_os_str());
        Ok(Self {
            path: PathBuf::from(operand),
            copy_contents,
            relative_prefix_components: detect_relative_prefix_components(operand.as_os_str()),
            has_dot_dir_marker,
            implied_dot_dir: implied_dot_dir_anchor(operand.as_os_str()),
            leaves_base: relative_paths && name_leaves_base(operand.as_os_str()),
        })
    }

    /// Returns `true` when the operand contained an explicit `./` dot-dir
    /// marker used to anchor `--relative` paths. Mirrors upstream
    /// `flist.c:2968-2969` which flips `implied_dot_dir` for `./xxx`-style args.
    #[cfg(test)]
    pub(crate) const fn has_dot_dir_marker(&self) -> bool {
        self.has_dot_dir_marker
    }

    /// Returns the prefix of the source path that lies BEFORE the dot-dir
    /// marker. For `/src/./a/b/c` returns `/src`; for the bare leading-`./`
    /// form `./a/b/c` returns `.` (the receiver's current working directory).
    /// Returns `None` when the source has no dot-dir marker. Mirrors how
    /// upstream's `change_pathname()` anchors the implied `.` entry at the
    /// source's effective root.
    #[cfg(any(unix, test))]
    pub(crate) fn dot_dir_anchor(&self) -> Option<PathBuf> {
        if !self.has_dot_dir_marker {
            return None;
        }
        let skip = self.relative_prefix_components?;
        if skip == 0 {
            return Some(PathBuf::from("."));
        }
        let mut anchor = PathBuf::new();
        for component in self.path.components().take(skip) {
            match component {
                Component::Prefix(prefix) => anchor.push(Path::new(prefix.as_os_str())),
                Component::RootDir => anchor.push(Component::RootDir.as_os_str()),
                Component::CurDir => {}
                Component::ParentDir => anchor.push(".."),
                Component::Normal(part) => anchor.push(Path::new(part)),
            }
        }
        if anchor.as_os_str().is_empty() {
            None
        } else {
            Some(anchor)
        }
    }

    /// Returns the directory whose attributes upstream carries onto the
    /// destination transfer root through the synthetic `.` entry, or `None`
    /// when the operand adds no such entry.
    ///
    /// Only an operand whose remainder after its first `/./` begins with `./`
    /// injects the entry (`implied_dot_dir`); `src/./f` re-roots the relative
    /// path at `src` without touching the destination root.
    ///
    /// upstream: flist.c:2950-2969 and flist.c:3017-3020.
    pub(crate) fn implied_dot_dir(&self) -> Option<&Path> {
        self.implied_dot_dir.as_deref()
    }

    /// Whether the `--relative` name leads out of the directory it is joined to.
    ///
    /// Only Windows has such names; see [`fast_io::stays_below`]. The name is
    /// joined to the source and to the destination, so the operand counts as
    /// missing and nothing is opened, created or removed for it.
    pub(crate) const fn leaves_base(&self) -> bool {
        self.leaves_base
    }

    /// Whether the name rsync's sender keeps for this `--relative` operand
    /// begins with `/`.
    ///
    /// Without a `/./` pivot the whole cleaned operand is the name, so an
    /// absolute operand keeps its leading slash (upstream: flist.c:2964-2965
    /// `fn = fbuf`). A pivot moves the name past the marker and any slashes
    /// that follow it (flist.c:2951-2961), which leaves it unrooted. The
    /// sender never strips the slash (flist.c:3162
    /// `flist_sort_and_clean(flist, 0)`), so every name it prints carries it;
    /// only the receiver strips it (flist.c:3408-3411).
    /// [`Self::relative_root`] is that stripped form.
    pub(crate) fn relative_name_is_rooted(&self) -> bool {
        !self.has_dot_dir_marker
            && matches!(self.path.components().next(), Some(Component::RootDir))
    }

    pub(crate) fn relative_root(&self) -> Option<PathBuf> {
        let skip = self.relative_prefix_components.unwrap_or(0);
        let mut index = 0;
        let mut relative = PathBuf::new();

        for component in self.path.components() {
            if index < skip {
                index += 1;
                continue;
            }

            index += 1;

            match component {
                Component::CurDir | Component::RootDir => {}
                Component::Prefix(prefix) => {
                    relative.push(Path::new(prefix.as_os_str()));
                }
                Component::ParentDir => relative.push(Path::new("..")),
                Component::Normal(part) => relative.push(Path::new(part)),
            }
        }

        if relative.as_os_str().is_empty() {
            None
        } else {
            Some(relative)
        }
    }

    /// Builds a synthetic NAMED operand from a copy-contents source's immediate
    /// child, used by the local-copy executor to reproduce upstream's global
    /// merge of multiple copy-contents sources' contents (flist.c:3162
    /// flist_sort_and_clean). The child maps to `dest/<basename>` exactly like a
    /// real named operand of the same basename, so it carries no copy-contents,
    /// relative-prefix, or dot-dir markers.
    pub(crate) const fn from_child_path(path: PathBuf) -> Self {
        Self {
            path,
            copy_contents: false,
            relative_prefix_components: None,
            has_dot_dir_marker: false,
            implied_dot_dir: None,
            leaves_base: false,
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) const fn copy_contents(&self) -> bool {
        self.copy_contents
    }

    /// What tells two operands apart: `a/` lists the contents of `a` and `a`
    /// lists the entry itself, so the same path can name both.
    ///
    /// upstream: flist.c:2914-2922 - the marker becomes the `name_type`, not
    /// part of the name.
    pub(crate) fn key(&self) -> (&Path, bool) {
        (&self.path, self.copy_contents)
    }
}

/// Destination operand capturing directory semantics requested by the caller.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DestinationSpec {
    path: PathBuf,
    force_directory: bool,
}

impl DestinationSpec {
    pub(crate) fn from_operand(operand: &OsString) -> Self {
        let force_directory = has_trailing_separator(operand.as_os_str());
        Self {
            path: PathBuf::from(operand),
            force_directory,
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) const fn force_directory(&self) -> bool {
        self.force_directory
    }
}

/// Returns `true` when `operand` contains an explicit `./` (or `\./`) dot-dir
/// component used to anchor the `--relative` source root. Upstream tracks the
/// same signal via the `implied_dot_dir` flag in `flist.c`.
fn detect_dot_dir_marker(operand: &OsStr) -> bool {
    #[cfg(unix)]
    {
        detect_marker_components_unix(operand).is_some()
    }

    #[cfg(windows)]
    {
        detect_marker_components_windows(operand).is_some()
    }

    #[cfg(not(any(unix, windows)))]
    {
        let text = operand.to_string_lossy();
        text.split(|c| c == '/' || c == '\\').any(|seg| seg == ".")
    }
}

/// Ports upstream's `implied_dot_dir` decision for a `--relative` operand.
///
/// The operand is split at its first `/./`: the part before is the anchor
/// directory (`/` when the split is at the start), the part after is the
/// remainder; without a `/./` the whole operand is the remainder and the
/// anchor is the current directory. The synthetic `.` entry is sent only when
/// the remainder, with the separators after the split skipped, begins with
/// `./` followed by more of the path. Off Unix an operand that is not valid
/// Unicode never injects the entry.
///
/// upstream: flist.c:2950-2969.
fn implied_dot_dir_anchor(operand: &OsStr) -> Option<PathBuf> {
    #[cfg(not(unix))]
    operand.to_str()?;
    let (start, remainder) = split_at_dot_dir(operand);
    let begins_with_dot_slash = remainder.len() > 2
        && remainder[0] == b'.'
        && std::path::is_separator(char::from(remainder[1]));
    begins_with_dot_slash.then(|| match start {
        Some([]) => PathBuf::from("/"),
        Some(start) => path_from_bytes(start),
        None => PathBuf::from("."),
    })
}

/// Whether the part of a `--relative` operand that is transferred, which is
/// what follows its first `/./`, leads out of the directory it is joined to.
///
/// upstream: flist.c:2899 - sanitize_path() keeps a `--files-from` line below
/// the source. It knows only `/`, and Cygwin resolves the rest.
#[cfg(windows)]
fn name_leaves_base(operand: &OsStr) -> bool {
    let is_separator = |byte: u8| matches!(byte, b'/' | b'\\');
    let text = operand.to_string_lossy();
    let bytes = text.as_bytes();
    let marker_end = if matches!(bytes, [b'.', next, ..] if is_separator(*next)) {
        Some(2)
    } else {
        bytes
            .windows(3)
            .position(|part| is_separator(part[0]) && part[1] == b'.' && is_separator(part[2]))
            .map(|start| start + 3)
    };
    if let Some(end) = marker_end {
        // upstream: flist.c:2951-2961 skips every `/` after the marker.
        let mut name = text[end..].trim_start_matches('/');
        // Below the source `.` a line `\x` arrives as `.\./\x`. Read together
        // with the second dot it would be the name `x`.
        while let Some(rest) = name.strip_prefix("./") {
            name = rest.trim_start_matches('/');
        }
        return !fast_io::stays_below(Path::new(name));
    }
    // Without a marker a drive or a root only says where the operand is.
    let path = Path::new(&*text);
    let mut name = path.components();
    while matches!(
        name.clone().next(),
        Some(Component::Prefix(_) | Component::RootDir)
    ) {
        name.next();
    }
    !fast_io::stays_below(name.as_path())
}

#[cfg(not(windows))]
const fn name_leaves_base(_operand: &OsStr) -> bool {
    false
}

fn detect_relative_prefix_components(operand: &OsStr) -> Option<usize> {
    let path = Path::new(operand);

    #[cfg(unix)]
    if let Some(count) = detect_marker_components_unix(operand) {
        return Some(count);
    }

    #[cfg(windows)]
    if let Some(count) = detect_marker_components_windows(operand) {
        return Some(count);
    }

    // Iterate without collecting - only need first 2 components
    let mut components = path.components();
    let mut skip = 0;

    let first = components.next()?;

    if matches!(first, Component::Prefix(_)) {
        if !path.has_root() {
            return None;
        }
        skip += 1;
        // Check second component for RootDir
        if matches!(components.next(), Some(Component::RootDir)) {
            skip += 1;
        }
    } else if matches!(first, Component::RootDir) {
        skip += 1;
    }

    if skip > 0 { Some(skip) } else { None }
}

#[cfg(unix)]
fn detect_marker_components_unix(operand: &OsStr) -> Option<usize> {
    use std::os::unix::ffi::OsStrExt;

    let bytes = operand.as_bytes();
    if bytes.is_empty() {
        return None;
    }

    let mut index = 0;
    let len = bytes.len();
    let mut component_count = 0;

    if bytes[0] == b'/' {
        component_count += 1;
        while index < len && bytes[index] == b'/' {
            index += 1;
        }
    }

    if index >= len {
        return None;
    }

    let mut start = index;
    let mut count = component_count;

    while index <= len {
        if index == len || bytes[index] == b'/' {
            if start != index {
                let component = &bytes[start..index];
                if component == b"." {
                    // upstream: `flist.c:2951` - the `--relative` root pivot
                    // keys on the literal `/./` sequence, so the dot only
                    // moves the root when a separator FOLLOWS it. A trailing
                    // `/.` is a different decision: `flist.c:2931-2932` sets
                    // `name_type = DOTDIR_NAME`, which feeds filtering, and
                    // leaves the relative path whole. Conflating the two sends
                    // `tree/.` to `dst/` instead of `dst/tree/`.
                    if index < len {
                        return Some(count);
                    }
                    // A trailing `.` names the same directory as its parent,
                    // so it adds no component to the preserved relative path.
                } else {
                    count += 1;
                }
            }

            while index < len && bytes[index] == b'/' {
                index += 1;
            }
            start = index;
            if index == len {
                break;
            }
        } else {
            index += 1;
        }
    }

    None
}

#[cfg(windows)]
fn detect_marker_components_windows(operand: &OsStr) -> Option<usize> {
    use std::os::windows::ffi::OsStrExt;

    fn is_separator(unit: u16) -> bool {
        unit == u16::from(b'/') || unit == u16::from(b'\\')
    }

    fn is_single_dot(units: &[u16]) -> bool {
        units.len() == 1 && units[0] == u16::from(b'.')
    }

    let units: Vec<u16> = operand.encode_wide().collect();
    if units.is_empty() {
        return None;
    }

    let len = units.len();
    let mut index = 0;
    let mut count = 0;

    if len >= 2 && units[1] == u16::from(b':') {
        count += 1;
        index = 2;
        if index < len && is_separator(units[index]) {
            count += 1;
            while index < len && is_separator(units[index]) {
                index += 1;
            }
        }
    } else if is_separator(units[0]) {
        count += 1;
        while index < len && is_separator(units[index]) {
            index += 1;
        }
    }

    if index >= len {
        return None;
    }

    let mut start = index;

    while index <= len {
        if index == len || is_separator(units[index]) {
            if start != index {
                let component = &units[start..index];
                if is_single_dot(component) {
                    // Same rule as the unix scan: upstream's `--relative` root
                    // pivot needs the dot to be FOLLOWED by a separator
                    // (`flist.c:2951`, the literal `/./`). A trailing `\.` or
                    // `/.` only sets `DOTDIR_NAME` (`flist.c:2931-2932`).
                    if index < len {
                        return Some(count);
                    }
                } else {
                    count += 1;
                }
            }

            while index < len && is_separator(units[index]) {
                index += 1;
            }
            start = index;
            if index == len {
                break;
            }
        } else {
            index += 1;
        }
    }

    None
}

pub(crate) fn has_trailing_separator(path: &OsStr) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;

        let bytes = path.as_bytes();
        !bytes.is_empty() && bytes.ends_with(b"/")
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        let mut last_nonzero = None;
        for ch in path.encode_wide() {
            if ch != 0 {
                last_nonzero = Some(ch);
            }
        }

        last_nonzero.is_some_and(|ch| ch == u16::from(b'/') || ch == u16::from(b'\\'))
    }

    #[cfg(not(any(unix, windows)))]
    {
        let text = path.to_string_lossy();
        text.ends_with('/') || text.ends_with('\\')
    }
}

/// Returns `true` when the operand's final path component is `..` (the operand
/// is exactly `..` or ends with `/..`).
///
/// Upstream does not stat such an operand as typed. It APPENDS `/.` to it and
/// records `DOTDIR_NAME`:
///
/// ```text
/// } else if (len > 1 && fbuf[len-1] == '.' && fbuf[len-2] == '.'
///     && (len == 2 || fbuf[len-3] == '/')) {
///         fbuf[len++] = '/';
///         fbuf[len++] = '.';
///         fbuf[len] = '\0';
///         name_type = DOTDIR_NAME;
/// ```
///
/// The append is what makes the non-relative split at `flist.c:2938-2949` cut
/// `src/../.` at its LAST `/`, yielding `dir = "src/.."` and `fn = "."`: the
/// parent directory is chdir()ed into and its CONTENTS are transferred, exactly
/// as a trailing `/` does. oc reaches the same place by flagging the operand
/// `copy_contents` and leaving the path as typed, since it resolves operands
/// instead of chdir()ing.
///
/// # Scope: NOT under `--relative`
///
/// The rule sits in the arm `--relative` never reaches. `flist.c:2909-2911`
/// short-circuits the whole marker chain to `NORMAL_NAME` when
/// `relative_paths` is set, and a `..` in the ACTIVE part of a `--relative`
/// operand is instead refused, see [`crate::operand::refused_relative_name`].
/// Callers must gate on `!--relative`.
///
/// # Upstream Reference
///
/// - `flist.c:2923-2930` - the append and the `DOTDIR_NAME` assignment.
/// - `flist.c:2909-2911` - the `--relative` short-circuit above it.
/// - `flist.c:2986-2995` - the `--relative` `..` refusal.
pub(crate) fn operand_ends_in_parent_dir(path: &OsStr) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;

        let bytes = path.as_bytes();
        let len = bytes.len();
        len > 1
            && bytes[len - 1] == b'.'
            && bytes[len - 2] == b'.'
            && (len == 2 || bytes[len - 3] == b'/')
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        const DOT: u16 = b'.' as u16;
        const SLASH: u16 = b'/' as u16;
        const BACKSLASH: u16 = b'\\' as u16;

        let units: Vec<u16> = path.encode_wide().filter(|ch| *ch != 0).collect();
        let len = units.len();
        len > 1
            && units[len - 1] == DOT
            && units[len - 2] == DOT
            && (len == 2 || units[len - 3] == SLASH || units[len - 3] == BACKSLASH)
    }

    #[cfg(not(any(unix, windows)))]
    {
        let text = path.to_string_lossy();
        text == ".." || text.ends_with("/..") || text.ends_with("\\..")
    }
}

/// Returns `true` when the operand's final path component is a bare `.`
/// (the operand is exactly `.` or ends with `/.`). Upstream treats such a
/// source as contents-only, identical to a trailing slash. See upstream
/// flist.c:2931-2932 where a `DOTDIR_NAME` last component sets the
/// "copy directory contents" semantics.
pub(crate) fn operand_is_dot_dir(path: &OsStr) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;

        let bytes = path.as_bytes();
        match bytes.last() {
            Some(b'.') => bytes.len() == 1 || bytes[bytes.len() - 2] == b'/',
            _ => false,
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        const DOT: u16 = b'.' as u16;
        const SLASH: u16 = b'/' as u16;
        const BACKSLASH: u16 = b'\\' as u16;

        let mut prev = None;
        let mut last = None;
        for ch in path.encode_wide() {
            if ch != 0 {
                prev = last;
                last = Some(ch);
            }
        }

        match last {
            Some(DOT) => prev.is_none_or(|ch| ch == SLASH || ch == BACKSLASH),
            _ => false,
        }
    }

    #[cfg(not(any(unix, windows)))]
    {
        let text = path.to_string_lossy();
        text == "." || text.ends_with("/.") || text.ends_with("\\.")
    }
}

/// Whether a source operand is dropped before anything is sent for it: not its
/// implied parent directories, not the operand itself.
///
/// An operand that exists and that the filters exclude contributes nothing to
/// the file list. A dot-dir operand (`dir/`, `dir/.`, `.`) is never excluded,
/// and a missing operand is not filtered at all. Every sender asks this one
/// question, so the network sender and the local copy cannot disagree about
/// which parents a `--relative` or `--files-from` name implies.
///
/// upstream: flist.c:3051-3054 - `if (name_type != DOTDIR_NAME && st.st_mode
/// != 0 && is_excluded(fbuf, S_ISDIR(st.st_mode) != 0, ALL_FILTERS))
/// continue;`, ahead of `send_implied_dirs()` at flist.c:3069-3084.
#[must_use]
pub const fn excluded_operand_is_skipped(is_dotdir: bool, exists: bool, excluded: bool) -> bool {
    !is_dotdir && exists && excluded
}

/// Reports the directory upstream's sender cannot `chdir` into for a
/// non-`--relative` DOTDIR operand (`dir/`, `dir/.`, `dir/..`), with the error.
///
/// Without `--relative`, `send_file_list()` makes each of those spellings end
/// in `/.`, splits the operand at its last `/`, and `change_pathname()`s into
/// the `dir` half before it stats the `.` half. A `dir` it cannot enter is
/// reported as `change_dir "<dir>" failed`, sets `IOERR_GENERAL`, and skips
/// the operand - before, and regardless of, the `--missing-args` handling that
/// only a later `link_stat` failure reaches. The returned `dir` is spelled as
/// upstream prints it: uncleaned, with only the marker removed.
///
/// Callers gate on `!--relative`, which takes the `link_stat` route instead.
///
/// # Upstream Reference
///
/// - `flist.c:2907-2934` - a trailing `/` gains `.`, a trailing `..` gains `/.`
/// - `flist.c:2935-2946` - the split at the last `/`
/// - `flist.c:3004-3013` - a failed `change_pathname()` skips the operand
/// - `flist.c:707-715` - `change_pathname()` sets `IOERR_GENERAL` and reports
///   `change_dir %s failed`
pub fn operand_change_dir_failure(operand: &Path) -> Option<(PathBuf, io::Error)> {
    let (dir, probe) = split_dot_dir_operand(operand)?;
    chdir_error(&probe).map(|error| (dir, error))
}

/// The directory upstream enters for a non-`--relative` DOTDIR operand, spelled
/// as `change_dir "<dir>" failed` prints it, or `None` for any other operand.
///
/// Exactly one `/` goes with the marker: `dir//` is entered as `dir/`.
#[must_use]
pub fn dot_dir_operand_dir(operand: &Path) -> Option<PathBuf> {
    split_dot_dir_operand(operand).map(|(dir, _)| dir)
}

/// Splits a DOTDIR operand into the `dir` half upstream names and the path
/// that probes it.
fn split_dot_dir_operand(operand: &Path) -> Option<(PathBuf, PathBuf)> {
    let os = operand.as_os_str();
    let (dir, probe) = if operand_ends_in_parent_dir(os) {
        (operand.to_path_buf(), operand.join("."))
    } else if operand_is_dot_dir(os) && os.len() > 1 {
        (trim_operand_suffix(os, 2), operand.to_path_buf())
    } else if has_trailing_separator(os) {
        (trim_operand_suffix(os, 1), operand.join("."))
    } else {
        return None;
    };
    // upstream: flist.c:2940-2943 - a split at the leading `/` names `/`.
    if dir.as_os_str().is_empty() {
        return Some((PathBuf::from("/"), probe));
    }
    Some((dir, probe))
}

/// Reports the directory upstream's sender cannot `chdir` into for a
/// non-`--relative` operand that names an entry below it (`dir/name`), with
/// the error.
///
/// `send_file_list()` splits every such operand at its last `/` and
/// `change_pathname()`s into the `dir` half before it stats `name`, so a `dir`
/// that is missing, not a directory or not searchable is reported as
/// `change_dir "<dir>" failed` and never reaches `link_stat` or the
/// `--missing-args` handling.
///
/// Call this only after the operand's own stat failed. A stat that succeeds
/// walked `dir` with the checks `chdir` makes, so the common path pays no
/// extra syscall. `None` means `dir` can be entered and the stat error stands.
/// The DOTDIR spellings belong to [`operand_change_dir_failure`].
///
/// # Upstream Reference
///
/// - `flist.c:2937-2948` - the split at the last `/`
/// - `flist.c:3003-3013` - a failed `change_pathname()` skips the operand
/// - `flist.c:706-714` - `change_pathname()` sets `IOERR_GENERAL` and reports
///   `change_dir %s failed`
pub fn operand_parent_change_dir_failure(operand: &Path) -> Option<(PathBuf, io::Error)> {
    let dir = operand.parent().filter(|dir| !dir.as_os_str().is_empty())?;
    chdir_error(&dir.join(".")).map(|error| (dir.to_path_buf(), error))
}

/// Reports the directory upstream's sender cannot `chdir` into for a
/// `--relative` operand with a `/./` in it, with the error.
///
/// Everything before the first `/./` is entered before the rest is stat'd, so
/// a failure there never reaches the `--missing-args` handling. `None` for an
/// operand without a `/./`, which is stat'd by its whole name. The directory is
/// spelled as upstream prints it, cleaned but for `..`.
///
/// Call this only after the operand's own stat failed, like
/// [`operand_parent_change_dir_failure`].
///
/// # Upstream Reference
///
/// - `flist.c:2951-2958` - the split at the first `/./`, and `clean_fname()`
/// - `flist.c:3004-3015` - a failed `change_pathname()` skips the operand
pub(crate) fn relative_operand_change_dir_failure(operand: &Path) -> Option<(PathBuf, io::Error)> {
    let start = split_at_dot_dir(operand.as_os_str()).0?;
    let mut dir: PathBuf = if start.is_empty() {
        PathBuf::from("/")
    } else {
        path_from_bytes(start)
            .components()
            .filter(|part| !matches!(part, Component::CurDir))
            .collect()
    };
    if dir.as_os_str().is_empty() {
        dir.push(".");
    }
    chdir_error(&dir.join(".")).map(|error| (dir, error))
}

/// Reports why the sender cannot enter `base`, the source argument of a
/// `--files-from` transfer, or `None` when it can.
///
/// The entries of the list are resolved from this directory, so it is entered
/// before the list is read and even when the list names nothing.
///
/// # Upstream Reference
///
/// - `flist.c:2876-2880` `send_file_list()` - `change_dir(argv[0], CD_NORMAL)`
pub fn files_from_base_failure(base: &Path) -> Option<io::Error> {
    chdir_error(&base.join("."))
}

/// The error `chdir` reports for the directory `probe` (`<dir>/.`) names.
///
/// Stat'ing `<dir>/.` makes `chdir(dir)`'s checks with its errno: the path
/// must resolve, be a directory, and grant search permission.
fn chdir_error(probe: &Path) -> Option<io::Error> {
    match fast_io::literal_path(probe).and_then(std::fs::metadata) {
        Ok(metadata) if metadata.is_dir() => None,
        Ok(_) => Some(io::Error::from(io::ErrorKind::NotADirectory)),
        Err(error) => Some(error),
    }
}
/// `operand` without its last `len` bytes, which the caller has checked are
/// ASCII marker bytes.
fn trim_operand_suffix(operand: &OsStr, len: usize) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = operand.as_bytes();
        PathBuf::from(OsStr::from_bytes(&bytes[..bytes.len() - len]))
    }
    #[cfg(not(unix))]
    {
        let text = operand.to_string_lossy();
        PathBuf::from(&text[..text.len() - len])
    }
}
// Operand remote/local classification is unified in `crate::operand`, the
// single source of truth mirroring upstream `check_for_hostspec()`. Re-exported
// here so local-copy planning keeps its `operands::operand_is_remote` path.
pub(crate) use crate::operand::operand_is_remote;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operand_is_remote_rsync_url() {
        assert!(operand_is_remote(OsStr::new("rsync://example.com/module")));
        assert!(operand_is_remote(OsStr::new("rsync://user@host/path")));
    }

    #[test]
    fn operand_is_remote_ssh_url() {
        assert!(operand_is_remote(OsStr::new("ssh://host/path")));
        assert!(operand_is_remote(OsStr::new("ssh://user@host/path")));
        assert!(operand_is_remote(OsStr::new(
            "ssh://user@host:2222/path/to/file"
        )));
        assert!(operand_is_remote(OsStr::new("ssh://host/~/data")));
    }

    #[test]
    fn operand_is_remote_double_colon() {
        assert!(operand_is_remote(OsStr::new("host::module")));
        assert!(operand_is_remote(OsStr::new("user@host::module/path")));
    }

    #[test]
    fn operand_is_remote_ssh_style() {
        assert!(operand_is_remote(OsStr::new("host:/path")));
        assert!(operand_is_remote(OsStr::new("user@host:/path")));
    }

    #[test]
    fn operand_is_local_plain_path() {
        assert!(!operand_is_remote(OsStr::new("/tmp/file.txt")));
        assert!(!operand_is_remote(OsStr::new("relative/path")));
        assert!(!operand_is_remote(OsStr::new("./file.txt")));
    }

    #[test]
    fn operand_is_local_path_with_slash_before_colon() {
        assert!(!operand_is_remote(OsStr::new("/path/to:file")));
        assert!(!operand_is_remote(OsStr::new("./dir:name/file")));
    }

    #[test]
    fn has_trailing_separator_true() {
        assert!(has_trailing_separator(OsStr::new("/tmp/dir/")));
        assert!(has_trailing_separator(OsStr::new("path/")));
    }

    #[test]
    fn has_trailing_separator_false() {
        assert!(!has_trailing_separator(OsStr::new("/tmp/file")));
        assert!(!has_trailing_separator(OsStr::new("path")));
    }

    #[test]
    fn has_trailing_separator_empty() {
        assert!(!has_trailing_separator(OsStr::new("")));
    }

    #[test]
    fn source_spec_from_operand_valid() {
        let spec = SourceSpec::from_operand(&OsString::from("/tmp/file.txt"), false).unwrap();
        assert_eq!(spec.path(), Path::new("/tmp/file.txt"));
        assert!(!spec.copy_contents());
    }

    #[test]
    fn source_spec_from_operand_with_trailing_slash() {
        let spec = SourceSpec::from_operand(&OsString::from("/tmp/dir/"), false).unwrap();
        assert!(spec.copy_contents());
    }

    #[test]
    fn source_spec_from_operand_dot_dir_copies_contents() {
        // upstream flist.c:2931-2932 treats a `.` last component as contents-only,
        // identical to a trailing slash; a bare `.` must not error out trying
        // to derive a directory name from `file_name()`.
        for operand in [".", "foo/.", "/tmp/dir/."] {
            let spec = SourceSpec::from_operand(&OsString::from(operand), false).unwrap();
            assert!(spec.copy_contents(), "{operand:?} should copy contents");
        }
    }

    /// upstream flist.c:2923-2930 - a trailing `..` component is a DOTDIR
    /// operand: upstream appends `/.` and sets `DOTDIR_NAME`, so the parent's
    /// contents are what gets transferred.
    #[test]
    fn source_spec_from_operand_parent_dir_copies_contents() {
        for operand in ["..", "foo/..", "/tmp/dir/..", "foo/./.."] {
            let spec = SourceSpec::from_operand(&OsString::from(operand), false).unwrap();
            assert!(spec.copy_contents(), "{operand:?} should copy contents");
        }
    }

    /// upstream flist.c:2909-2911 forces `NORMAL_NAME` before the `..` arm is
    /// reached, and flist.c:2986-2995 rejects the operand instead. `--relative`
    /// therefore never acquires the contents semantics.
    #[test]
    fn source_spec_from_operand_parent_dir_is_scoped_to_non_relative() {
        for operand in ["..", "foo/..", "/tmp/dir/.."] {
            let spec = SourceSpec::from_operand(&OsString::from(operand), true).unwrap();
            assert!(
                !spec.copy_contents(),
                "{operand:?} must not copy contents under --relative"
            );
        }
    }

    /// The guard is `fbuf[len-1] == '.' && fbuf[len-2] == '.' &&
    /// (len == 2 || fbuf[len-3] == '/')` (flist.c:2923-2924): a whole trailing
    /// COMPONENT, not the two bytes.
    #[test]
    fn operand_ends_in_parent_dir_classification() {
        assert!(operand_ends_in_parent_dir(OsStr::new("..")));
        assert!(operand_ends_in_parent_dir(OsStr::new("foo/..")));
        assert!(operand_ends_in_parent_dir(OsStr::new("/tmp/dir/..")));
        assert!(operand_ends_in_parent_dir(OsStr::new("/..")));

        assert!(!operand_ends_in_parent_dir(OsStr::new(".")));
        assert!(!operand_ends_in_parent_dir(OsStr::new("...")));
        assert!(!operand_ends_in_parent_dir(OsStr::new("weird..")));
        assert!(!operand_ends_in_parent_dir(OsStr::new("foo/../bar")));
        assert!(!operand_ends_in_parent_dir(OsStr::new("foo/../")));
        assert!(!operand_ends_in_parent_dir(OsStr::new("foo/../.")));
        assert!(!operand_ends_in_parent_dir(OsStr::new("")));
    }

    #[test]
    fn operand_is_dot_dir_classification() {
        assert!(operand_is_dot_dir(OsStr::new(".")));
        assert!(operand_is_dot_dir(OsStr::new("foo/.")));
        assert!(operand_is_dot_dir(OsStr::new("/tmp/dir/.")));
        assert!(!operand_is_dot_dir(OsStr::new("..")));
        assert!(!operand_is_dot_dir(OsStr::new("foo.")));
        assert!(!operand_is_dot_dir(OsStr::new("foo/bar")));
        assert!(!operand_is_dot_dir(OsStr::new("")));
    }

    #[test]
    fn source_spec_from_operand_empty_fails() {
        let result = SourceSpec::from_operand(&OsString::from(""), false);
        assert!(result.is_err());
    }

    #[test]
    fn source_spec_from_operand_remote_fails() {
        let result = SourceSpec::from_operand(&OsString::from("host:/path"), false);
        assert!(result.is_err());
    }

    #[cfg(windows)]
    #[test]
    fn a_relative_name_that_leaves_its_base_is_noticed() {
        let leaves = |operand: &str| {
            SourceSpec::from_operand(&OsString::from(operand), true)
                .expect("operand")
                .leaves_base()
        };
        for operand in [
            r"C:\src/./..\x",
            r"C:\src/./a\..\..\x",
            r"C:\src/./C:\abs\x",
            "C:/src/./C:/abs/x",
            r"C:\src/./\abs\x",
            r"C:\src/./\\server\share\x",
            r"C:\src/./\\?\C:\abs\x",
            "C:/src/./C:x",
            "C:/src/./a/C:x",
            r"a\..\..\x",
            r"..\x",
            r".\./\x",
            r".\./..\x",
            r".\./C:\x",
        ] {
            assert!(leaves(operand), "{operand}");
        }
        for operand in [
            "C:/src/./a/x",
            "C:/src/.//a/x",
            r"C:\src\.\a.\x ",
            r"C:\abs\x",
            r"\\?\C:\abs\x",
            r"\\server\share\x",
            r".\x",
            r".\.\b",
            r".\./b",
        ] {
            assert!(!leaves(operand), "{operand}");
        }
        // Without `--relative` only the last part becomes a name.
        let plain = SourceSpec::from_operand(&OsString::from(r"..\x"), false).expect("operand");
        assert!(!plain.leaves_base());
    }

    #[test]
    fn source_spec_relative_root_simple() {
        let spec = SourceSpec::from_operand(&OsString::from("file.txt"), false).unwrap();
        let root = spec.relative_root();
        assert_eq!(root, Some(PathBuf::from("file.txt")));
    }

    #[test]
    fn source_spec_relative_root_absolute() {
        let spec = SourceSpec::from_operand(&OsString::from("/tmp/file.txt"), false).unwrap();
        let root = spec.relative_root();
        assert_eq!(root, Some(PathBuf::from("tmp/file.txt")));
    }

    /// The sender's name for a `--relative` operand keeps a leading slash
    /// only when the operand is absolute and has no `/./` pivot
    /// (flist.c:2951-2965).
    #[cfg(unix)]
    #[test]
    fn relative_name_is_rooted_only_for_an_unpivoted_absolute_operand() {
        for (operand, rooted) in [
            ("/tmp/file.txt", true),
            ("/tmp/dir/", true),
            ("/tmp/./file.txt", false),
            ("/./tmp/file.txt", false),
            ("tmp/file.txt", false),
            ("./tmp/file.txt", false),
        ] {
            let spec = SourceSpec::from_operand(&OsString::from(operand), true).unwrap();
            assert_eq!(spec.relative_name_is_rooted(), rooted, "{operand}");
        }
    }

    #[test]
    fn destination_spec_from_operand_basic() {
        let spec = DestinationSpec::from_operand(&OsString::from("/dest"));
        assert_eq!(spec.path(), Path::new("/dest"));
        assert!(!spec.force_directory());
    }

    #[test]
    fn destination_spec_from_operand_trailing_slash() {
        let spec = DestinationSpec::from_operand(&OsString::from("/dest/"));
        assert!(spec.force_directory());
    }

    #[test]
    fn destination_spec_eq() {
        let a = DestinationSpec::from_operand(&OsString::from("/dest"));
        let b = DestinationSpec::from_operand(&OsString::from("/dest"));
        assert_eq!(a, b);
    }

    #[test]
    fn source_spec_eq() {
        let a = SourceSpec::from_operand(&OsString::from("/src"), false).unwrap();
        let b = SourceSpec::from_operand(&OsString::from("/src"), false).unwrap();
        assert_eq!(a, b);
    }

    /// Every row is an upstream 3.5.1 measurement: `rsync -aR <operand> dest/`
    /// stamps the destination root exactly for the rows with an anchor.
    #[test]
    fn implied_dot_dir_mirrors_upstream_flist_split() {
        let cases: [(&str, Option<&str>); 9] = [
            ("src/./f", None),
            ("src/./sub", None),
            ("./f", Some(".")),
            ("././f", None),
            ("src/././f", Some("src")),
            ("src/.//./f", Some("src")),
            ("/./tmp/f", None),
            ("/././tmp/f", Some("/")),
            ("src/./", None),
        ];
        for (operand, expected) in cases {
            let spec = SourceSpec::from_operand(&OsString::from(operand), true).unwrap();
            assert_eq!(
                spec.implied_dot_dir(),
                expected.map(Path::new),
                "operand {operand}"
            );
        }
    }

    #[test]
    fn implied_dot_dir_needs_a_name_after_the_leading_dot_slash() {
        for operand in ["./", ".", "src/././"] {
            let spec = SourceSpec::from_operand(&OsString::from(operand), true).unwrap();
            assert_eq!(spec.implied_dot_dir(), None, "operand {operand}");
        }
    }

    #[test]
    fn source_spec_has_dot_dir_marker_leading() {
        let spec = SourceSpec::from_operand(&OsString::from("./a/b"), false).unwrap();
        assert!(spec.has_dot_dir_marker());
    }

    #[test]
    fn source_spec_has_dot_dir_marker_mid_path() {
        let spec = SourceSpec::from_operand(&OsString::from("/src/./a/b"), false).unwrap();
        assert!(spec.has_dot_dir_marker());
    }

    #[test]
    fn source_spec_has_dot_dir_marker_absent() {
        let spec = SourceSpec::from_operand(&OsString::from("/src/a/b"), false).unwrap();
        assert!(!spec.has_dot_dir_marker());
        let spec = SourceSpec::from_operand(&OsString::from("a/b/c"), false).unwrap();
        assert!(!spec.has_dot_dir_marker());
    }

    /// A TRAILING `/.` is not a `--relative` root pivot.
    ///
    /// Upstream makes two separate decisions about a `.` component, and only
    /// one of them moves the relative root:
    ///
    /// - `flist.c:2931-2932` sets `name_type = DOTDIR_NAME` for a trailing `/.`.
    ///   That feeds filtering, not the root.
    /// - `flist.c:2951` performs the root pivot, and it keys on
    ///   `strstr(fbuf, "/./")` - the literal three-character sequence, which
    ///   requires a separator AFTER the dot.
    ///
    /// `tree/.` satisfies the first and not the second, so upstream preserves
    /// the whole relative path. Measured against rsync 3.5.1: `-aR tree/.`
    /// lands at `dst/tree/sub/f`, and `-aR tree/sub/.` at `dst/tree/sub/f`.
    /// Treating the trailing dot as a pivot dropped the leading components and
    /// wrote to `dst/sub/f` and `dst/f` respectively - a placement defect, not
    /// a cosmetic one.
    #[test]
    fn a_trailing_dot_is_not_a_relative_root_pivot() {
        for operand in ["tree/.", "tree/sub/.", "/src/a/."] {
            let spec = SourceSpec::from_operand(&OsString::from(operand), false).unwrap();
            assert!(
                !spec.has_dot_dir_marker(),
                "trailing `/.` must not pivot the --relative root: {operand}"
            );
        }
    }

    /// The companion to [`a_trailing_dot_is_not_a_relative_root_pivot`]: a dot
    /// FOLLOWED by a separator is upstream's real `/./` marker and must keep
    /// pivoting. Without this the fix above would silently disable the pivot
    /// altogether, including the empty-remainder `tree/./` shape.
    #[test]
    fn a_dot_followed_by_a_separator_still_pivots() {
        for operand in ["tree/./", "tree/./sub", "./a/b", "/src/./a"] {
            let spec = SourceSpec::from_operand(&OsString::from(operand), false).unwrap();
            assert!(
                spec.has_dot_dir_marker(),
                "`/./` must pivot the --relative root: {operand}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn source_spec_dot_dir_anchor_with_prefix() {
        let spec = SourceSpec::from_operand(&OsString::from("/src/./a/b"), false).unwrap();
        assert_eq!(spec.dot_dir_anchor(), Some(PathBuf::from("/src")));
    }

    #[test]
    fn source_spec_dot_dir_anchor_leading_returns_cwd_dot() {
        let spec = SourceSpec::from_operand(&OsString::from("./a/b/c"), false).unwrap();
        assert_eq!(spec.dot_dir_anchor(), Some(PathBuf::from(".")));
    }

    #[test]
    fn source_spec_dot_dir_anchor_none_when_no_marker() {
        let spec = SourceSpec::from_operand(&OsString::from("/src/a/b"), false).unwrap();
        assert_eq!(spec.dot_dir_anchor(), None);
    }
}

#[cfg(test)]
mod excluded_operand_tests {
    use super::excluded_operand_is_skipped;

    /// upstream: flist.c:3051-3054 - only an existing, non-dot-dir operand that
    /// the filters exclude is skipped.
    #[test]
    fn only_an_existing_excluded_plain_operand_is_skipped() {
        assert!(excluded_operand_is_skipped(false, true, true));
        assert!(!excluded_operand_is_skipped(false, true, false));
        assert!(!excluded_operand_is_skipped(true, true, true));
        assert!(!excluded_operand_is_skipped(false, false, true));
    }
}
