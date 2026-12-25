//! Path resolution and validation for file list entries.
//!
//! Resolves file list entries against the source base directory, inserting
//! `.` markers for `--files-from` to preserve relative path structure.

use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};

use super::parser::operand_is_remote;

/// Returns `true` when the operand contains a `/./` or leading `./` marker
/// that upstream rsync uses to split the chdir prefix from the transferred
/// relative filename.
///
/// # Upstream Reference
///
/// - `flist.c:2863` - `strstr(fbuf, "/./")` detects embedded marker
fn entry_contains_dot_marker(operand: &OsStr) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = operand.as_bytes();
        // Check for "/./", or a leading "./" (equivalent to no prefix)
        if bytes.starts_with(b"./") {
            return true;
        }
        bytes.windows(3).any(|w| w == b"/./")
    }

    #[cfg(not(unix))]
    {
        let text = operand.to_string_lossy();
        text.starts_with("./") || text.contains("/./")
    }
}

/// Clamps one `--files-from` entry to the transfer root.
///
/// Delegates to the shared [`filters::sanitize_path`] rule rather than
/// re-deriving it: the daemon applies the same clamp to peer-requested module
/// paths and the transfer generator applies it to names arriving over the wire,
/// and a second implementation here would be free to drift from those.
///
/// Note this is the `sanitize_path` dialect, not the `clean_fname` one that
/// `filters::clean_fname::collapse_dot_dot_dirs` provides. They disagree on
/// exactly the input that matters here: `clean_fname` KEEPS a leading `..` it
/// cannot consume, `sanitize_path` DROPS it once the depth budget (0) is spent.
/// Using the collapse helper would leave the `..` in place and be inert.
///
/// # Upstream Reference
///
/// - `flist.c:2811` - `sanitize_path(fbuf, fbuf, "", 0, SP_KEEP_DOT_DIRS)` on
///   every line read from `filesfrom_fd`.
fn clamp_files_from_entry(entry: &OsStr) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        // The byte entry point keeps a non-UTF-8 filename intact; upstream
        // carries the name as a raw `char *` and never transcodes it here.
        OsString::from_vec(filters::sanitize_path::sanitize_path_keep_dot_dirs_bytes(
            entry.as_bytes(),
        ))
    }

    #[cfg(not(unix))]
    {
        // Windows paths are UTF-16 and have no byte-oriented `OsStr` view, so
        // this arm necessarily goes through `str`. That matches how the rest of
        // this module already handles non-Unix operands (see
        // `entry_contains_dot_marker`).
        OsString::from(filters::sanitize_path::sanitize_path_keep_dot_dirs(
            &entry.to_string_lossy(),
        ))
    }
}

/// The same source directory written without a `.` component, so that the first
/// marker of a joined operand is the one in front of the line. Otherwise the
/// name checked for leaving the source would start inside the directory, and
/// `s/./q/..` or `./../s` would make every line of the list count as missing.
///
/// A directory with a `:` in a name is returned as written. Without its `./`,
/// `./h:x` is a host, and `C:x` pushed onto a Windows path replaces it. No
/// Windows directory has such a name, so no listed file is lost. One without a
/// marker keeps its text too: put together again, `/src` would be `\src`.
///
/// upstream: flist.c:2799 enters `argv[0]` before the list is read, so a `/./`
/// in it takes no part in the split of a line.
pub(super) fn directory_without_markers(directory: &Path) -> PathBuf {
    let has_colon =
        |part| matches!(part, Component::Normal(name) if name.to_string_lossy().contains(':'));
    // `components()` leaves out an inner `.`, so look for it in the text.
    let has_marker = directory
        .to_string_lossy()
        .split(std::path::is_separator)
        .any(|part| part == ".");
    if !has_marker || directory.components().any(has_colon) {
        return directory.to_path_buf();
    }
    let whole: PathBuf = directory.components().collect();
    match whole.strip_prefix(".") {
        Ok(rest) if !rest.as_os_str().is_empty() => rest.to_path_buf(),
        _ => whole,
    }
}

/// Resolves file list entries against the source base directory.
///
/// When `files_from_active` is true, entries are joined with a `./` marker
/// between the base directory and the relative entry path. This enables
/// the `--relative` flag (implied by `--files-from`) to preserve only the
/// listed path structure at the destination, not the full base directory
/// hierarchy.
///
/// For example, with base `/src` and entry `file.txt`, the result is
/// `/src/./file.txt`. The engine's `relative_root()` strips everything
/// up to and including the `.` marker, yielding `file.txt` at the
/// destination.
///
/// When `files_from_active` is false, the legacy behaviour applies: entries
/// are simply joined to the base path without a marker (only when
/// `--relative` is not explicitly enabled).
///
/// # Upstream Reference
///
/// - `options.c:2331-2332` - `--files-from` implies `--relative`
/// - `flist.c:2788` - source dir (`argv[0]`) used as chdir base for file list entries
pub(crate) fn resolve_file_list_entries(
    entries: &mut [OsString],
    explicit_operands: &[OsString],
    relative_enabled: bool,
    files_from_active: bool,
) {
    if entries.is_empty() || explicit_operands.len() <= 1 {
        return;
    }

    let base_sources = &explicit_operands[..explicit_operands.len() - 1];
    if base_sources.len() != 1 {
        return;
    }

    let base = &base_sources[0];
    if operand_is_remote(base.as_os_str()) {
        return;
    }

    // When --files-from is active, always resolve entries with a ./
    // marker so --relative preserves only the listed structure.
    // Without --files-from, skip resolution when --relative is on
    // (legacy behaviour).
    if !files_from_active && relative_enabled {
        return;
    }

    // Only Windows checks the name after the marker. Elsewhere the marker of the
    // directory still decides where a listed file lands (#9488).
    let without_markers;
    let base_path = if files_from_active && cfg!(windows) {
        without_markers = directory_without_markers(Path::new(base));
        without_markers.as_path()
    } else {
        Path::new(base)
    };
    for entry in entries.iter_mut() {
        if entry.is_empty() {
            continue;
        }

        // A remote or absolute entry is only left alone on the legacy
        // (non-files-from) path. A files-from line is always a name below the
        // source directory: `h:x` is the file `h:x`, and no host is looked for
        // in it, or the author of the list would choose where to connect
        // (upstream: flist.c:2820-2822 reads the line and only sanitizes it).
        // `sanitize_path` strips a leading `/` itself, so bailing out
        // here would make the clamp unreachable for exactly the entries that
        // most need it - upstream takes `/file` as relative to the transfer
        // root, not as a filesystem-absolute path (flist.c:2811 via
        // `util1.c`, which skips one leading slash before walking components).
        if !files_from_active
            && (operand_is_remote(entry.as_os_str()) || Path::new(entry).is_absolute())
        {
            continue;
        }

        if files_from_active {
            // upstream: flist.c:2822 - `sanitize_path(fbuf, fbuf, "", 0,
            // SP_KEEP_DOT_DIRS)` is applied UNCONDITIONALLY to every line read
            // from the files-from fd, before the name is joined onto argv[0].
            // The neighbouring argv arm at :2816-2817 makes the same call but gates
            // it on `sanitize_paths`, and that asymmetry is the point: a line
            // out of a files-from file is supplied by the file, an argv operand
            // is supplied by the operator. Every entry reaching here came from
            // `load_file_list_operands`, i.e. upstream's `use_ff_fd` arm, so it
            // takes the unconditional clamp.
            //
            // Without it a `../x` entry survives into the join and the
            // resulting `base/./../x` addresses a file outside the transfer
            // root: the confinement layer then refuses the write, but only
            // after upstream would already have retargeted the name, so a
            // legitimate clamped entry fails to transfer and the refusal
            // reports ELOOP instead of naming the real cause.
            //
            // `SP_KEEP_DOT_DIRS` preserves an entry's own `./` marker so the
            // split below still sees it (see `entry_contains_dot_marker`).
            let clamped = clamp_files_from_entry(entry);
            let entry_path = Path::new(&clamped);

            // On Windows `C:\x`, `\x` and `..\x` still lead out of the source.
            // Pushed, they would replace `base`. The text after a marker keeps
            // the line as written, and the engine reports it as missing.
            if !fast_io::stays_below(entry_path) {
                let mut combined = base_path.join(".").into_os_string();
                combined.push("/");
                combined.push(&clamped);
                *entry = combined;
                continue;
            }

            // upstream: flist.c:2874-2881 - when relative_paths is set and a
            // file list entry contains "/./", upstream splits the entry at that
            // marker: the portion before becomes a chdir prefix (relative to
            // argv[0]), and the portion after becomes the transferred filename.
            //
            // If the entry already carries its own "./" marker (e.g.
            // "from/./dir/file"), join base + entry directly so the engine's
            // detect_marker_components finds the entry's own marker. Adding a
            // second "./" would create base/./from/./dir/file which makes the
            // engine split at the first marker, incorrectly keeping "from/" in
            // the destination path.
            let mut combined = base_path.to_path_buf();
            if !entry_contains_dot_marker(clamped.as_os_str()) {
                combined.push(".");
            }
            combined.push(entry_path);
            *entry = combined.into_os_string();
        } else {
            let mut combined = base_path.to_path_buf();
            combined.push(Path::new(entry));
            *entry = combined.into_os_string();
        }
    }
}
