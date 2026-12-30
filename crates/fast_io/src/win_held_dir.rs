//! The directory of the current entry, held open together with the directories
//! above it up to the entered destination.
//!
//! Entries of one directory follow each other, so each directory is opened
//! once while the copy is inside it. A held directory that is moved keeps
//! receiving its entries, and one that is turned into a link refuses them; no
//! call can be led out of the destination after the directory was opened.
//!
//! Each directory is looked up by itself. A relative symlink is followed while
//! it stays below the destination. An absolute target, a target from the root
//! of the drive, a junction, a rise above the destination and too many links
//! are refused, so nothing behind such a link is read, written or deleted. A
//! mounted folder is a directory for Cygwin, so rsync enters it
//! (winsup/cygwin/path.cc:2638-2644).
//!
//! # Upstream Reference
//!
//! - `rsync-3.5.2/syscall.c:3771-3788` - the persistent ancestor stack.
//! - `rsync-3.5.2/syscall.c:3812-3884` `dpc_dir_fd()` - reuse of the common
//!   part of the path.
//! - `rsync-3.5.2/syscall.c:3103-3177` `ds_descend()` - the rule for one name.
//! - `rsync-3.5.2/syscall.c:3178-3189` `ds_walk_path()` - a link's target.

use std::borrow::Cow;
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use windows_sys::Win32::Foundation::{ERROR_INVALID_NAME, ERROR_PATH_NOT_FOUND};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
};

use crate::confinement::Placement;
use crate::reparse_point::{LinkTarget, target_of};
use crate::win_at::{self, Leaf};

/// upstream: `rsync-3.5.2/syscall.c:3004` `SECURE_OPEN_MAXSYMLINKS`.
const MAX_LINKS: usize = 40;

/// The refusal: `WSAELOOP`, which Cygwin reports as `ELOOP`.
pub(crate) const REFUSED: i32 = 10_062;

pub(crate) fn refused() -> io::Error {
    io::Error::from_raw_os_error(REFUSED)
}

/// What to do with a path that is not below the entered destination.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outside {
    /// The path may lie elsewhere, such as an alternate basis directory.
    Allowed,
    /// The path is an entry of the destination, so it must be below it.
    Refused,
}

/// upstream: `rsync-3.5.2/syscall.c:3790` `DPC_MAXDEPTH`.
const MAX_DEPTH: usize = 64;

static CHAIN: Mutex<Option<Chain>> = Mutex::new(None);

struct Chain {
    /// The destination that was entered.
    root: Arc<File>,
    /// The directories below it, from the top down.
    held: Vec<Held>,
}

struct Held {
    /// The name in the path that the directory was reached by.
    step: Step,
    directory: Arc<File>,
    /// That name is a link, or a link was followed on the way.
    linked: bool,
}

/// One name of a path.
#[derive(Clone, PartialEq, Eq)]
enum Step {
    Up,
    Into(Leaf),
}

/// The names of a relative path. A path with a root is refused.
fn steps(path: &Path) -> io::Result<Vec<Step>> {
    path.components()
        .filter(|component| *component != Component::CurDir)
        .map(|component| match component {
            Component::Normal(name) => Leaf::new(name).map(Step::Into),
            Component::ParentDir => Ok(Step::Up),
            _ => Err(refused()),
        })
        .collect()
}

fn chain() -> MutexGuard<'static, Option<Chain>> {
    CHAIN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Opens `path` for its place only. Sharing everything lets others rename and
/// remove the directory itself; Windows still refuses to rename one above it.
pub(crate) fn open_place(path: &Path) -> io::Result<File> {
    open_with(path, FILE_READ_ATTRIBUTES, FILE_FLAG_BACKUP_SEMANTICS)
}

fn open_with(path: &Path, access: u32, flags: u32) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(access)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(flags)
        .open(path)
}

/// Holds `root`, the destination that was entered. A link in `root` itself is
/// the operator's own and is followed.
///
/// # Errors
///
/// The error of opening `root`.
pub(crate) fn enter(root: &Path) -> io::Result<()> {
    let entered = Chain {
        root: Arc::new(open_place(root)?),
        held: Vec::new(),
    };
    *chain() = Some(entered);
    Ok(())
}

/// Lets go of the destination and everything below it.
pub(crate) fn leave() {
    *chain() = None;
}

/// Lets go of the held directories when one of them was reached through a link.
///
/// Windows refuses to rename a directory while one below it is open, whoever
/// opened it, and on a share a removed directory keeps its name that long. The
/// lookup of an entry's parent leaves only the directories on the way to that
/// parent held, and they lie above the entry, unless a link led below it. So
/// this call goes between that lookup and the change of a directory.
pub(crate) fn release_linked() {
    if let Some(chain) = chain().as_mut()
        && chain.held.iter().any(|held| held.linked)
    {
        chain.held.clear();
    }
}

/// The open directory of `path`, an entry of the destination, and the name in
/// it; `None` when the call has to use the path itself: no destination was
/// entered or `path` is that destination.
///
/// With `--insecure-links` only the destination itself is held, as rsync stays
/// in the directory it entered. A path to anything deeper is used as it is, and
/// so is one elsewhere.
///
/// # Errors
///
/// The refusal of a link that leaves the destination or, as `outside` says, of
/// a path elsewhere; the error of an open; a name that cannot be used.
pub(crate) fn entry(path: &Path, outside: Outside) -> io::Result<Option<(Arc<File>, Leaf)>> {
    let Some(relative) = below_destination(path, outside)? else {
        return Ok(None);
    };
    if relative.file_name().is_none() {
        return Ok(None);
    }
    if crate::confinement::session_optout_allowed() {
        let mut names = steps(&relative)?;
        return Ok(match (names.pop(), names.is_empty()) {
            (Some(Step::Into(name)), true) => Some((directory(Path::new(""))?, name)),
            _ => None,
        });
    }
    parent(&relative).map(Some)
}

/// The part of `path` below the entered destination, empty or `.` for the
/// destination itself; `None` when `path` lies elsewhere or nothing was entered.
///
/// # Errors
///
/// The refusal of a path elsewhere, as `outside` says and unless
/// `--insecure-links` is given; a name that cannot be used.
fn below_destination(path: &Path, outside: Outside) -> io::Result<Option<PathBuf>> {
    match crate::confinement::place_in_destination(&as_windows_reads(path)?) {
        Placement::Below(relative) => Ok(Some(relative)),
        // upstream: syscall.c:126-127 secure_relpath_active()
        Placement::Outside
            if outside == Outside::Refused && !crate::confinement::session_optout_allowed() =>
        {
            Err(refused())
        }
        Placement::Outside | Placement::NotEntered => Ok(None),
    }
}

/// What [`open_entry`] opens when the last name of the path is a link.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LastName {
    /// The link.
    Itself,
    /// What it leads to; below the entered destination a link that leaves it is
    /// refused.
    Followed,
}

/// Opens the entry `path` for `access` and for reading its attributes. The
/// calls on the result reach that entry, whatever becomes of its name.
///
/// Below the entered destination it is opened in its open directory, and the
/// destination itself through the handle that is held. Elsewhere it is opened
/// by its path, with `--insecure-links` also below a directory of the
/// destination.
///
/// # Errors
///
/// As [`entry`], and the error of the open.
pub(crate) fn open_entry(
    path: &Path,
    access: u32,
    last: LastName,
    outside: Outside,
) -> io::Result<File> {
    let access = access | FILE_READ_ATTRIBUTES;
    let by_path = |path: &Path| {
        let link = match last {
            LastName::Itself => FILE_FLAG_OPEN_REPARSE_POINT,
            LastName::Followed => 0,
        };
        open_with(path, access, FILE_FLAG_BACKUP_SEMANTICS | link)
    };
    let Some(mut relative) = below_destination(path, outside)? else {
        return by_path(path);
    };
    if crate::confinement::session_optout_allowed() {
        let found = match entry(path, outside)? {
            Some((root, name)) => win_at::open(&root, &name, access)?,
            None if steps(&relative)?.is_empty() => {
                return win_at::open_again(&*directory(Path::new(""))?, access);
            }
            None => return by_path(path),
        };
        return if last == LastName::Followed && found.metadata()?.is_symlink() {
            by_path(path)
        } else {
            Ok(found)
        };
    }
    for _ in 0..=MAX_LINKS {
        if relative.file_name().is_none() {
            return win_at::open_again(&*directory(&relative)?, access);
        }
        let (above, name) = parent(&relative)?;
        let found = win_at::open(&above, &name, access)?;
        if last == LastName::Itself || !found.metadata()?.is_symlink() {
            return Ok(found);
        }
        match target_of(&found)? {
            LinkTarget::Volume(name) => return by_path(&volume_path(&name)),
            LinkTarget::Relative(target) => {
                relative.pop();
                relative.push(target);
            }
            LinkTarget::OnVolume | LinkTarget::Other => break,
        }
    }
    Err(refused())
}

/// Opens the file `path` for `access` to its content. A link at the last name is
/// refused.
///
/// # Errors
///
/// As [`entry`] and [`win_at::content`], and the error of the open.
pub(crate) fn open_content(path: &Path, access: u32) -> io::Result<File> {
    let access = access | FILE_READ_ATTRIBUTES;
    match entry(path, Outside::Allowed)? {
        Some((above, name)) => win_at::content(win_at::open(&above, &name, access)?, || {
            win_at::open_through(&above, &name, access)
        }),
        None => {
            let flags = FILE_FLAG_BACKUP_SEMANTICS;
            let opened = open_with(path, access, flags | FILE_FLAG_OPEN_REPARSE_POINT)?;
            win_at::content(opened, || open_with(path, access, flags))
        }
    }
}

/// What [`place`] does when the directory of a path elsewhere is a link.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParentLink {
    /// The directory is one the user named, so its link is followed.
    Followed,
    /// The link is refused, unless `--insecure-links` is given.
    Refused,
}

/// The open directory of `path` and the name in it, wherever `path` lies. Below
/// the entered destination this is [`entry`], elsewhere the directory is opened
/// by its path for this call only.
///
/// # Errors
///
/// As [`entry`]; the refusal of a linked directory as `link` says.
pub(crate) fn place(path: &Path, link: ParentLink) -> io::Result<(Arc<File>, Leaf)> {
    if let Some(found) = entry(path, Outside::Allowed)? {
        return Ok(found);
    }
    let path = as_windows_reads(path)?;
    let name = Leaf::new(path.file_name().ok_or_else(refused)?)?;
    let above = match path.parent() {
        Some(above) if !above.as_os_str().is_empty() => above,
        _ => Path::new("."),
    };
    let follow = link == ParentLink::Followed || crate::confinement::session_optout_allowed();
    let directory = if follow {
        open_place(above)?
    } else {
        let itself = open_with(
            above,
            FILE_READ_ATTRIBUTES,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        )?;
        if itself.metadata()?.is_symlink() {
            return Err(refused());
        }
        itself
    };
    Ok((Arc::new(directory), name))
}

/// `path` with each name as Windows reads it in a path. It drops more at the
/// end of the last name than of one inside, and reads some names as devices;
/// after `\\?\` it takes each name as it is.
///
/// # Errors
///
/// `ERROR_INVALID_NAME` for a device, or the error of finding the full path.
fn as_windows_reads(path: &Path) -> io::Result<Cow<'_, Path>> {
    if !has_changing_name(path) {
        return Ok(Cow::Borrowed(path));
    }
    let full = std::path::absolute(path)?;
    let device = matches!(
        full.components().next(),
        Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::DeviceNS(_))
    );
    // A destination given as `\\.\C:\d` keeps that form; `NUL` gets it here.
    if device && !path.as_os_str().as_encoded_bytes().starts_with(br"\\.\") {
        return Err(io::Error::from_raw_os_error(
            ERROR_INVALID_NAME.cast_signed(),
        ));
    }
    Ok(Cow::Owned(full))
}

/// Whether Windows may read a name of `path` in another way than it is written.
pub(crate) fn has_changing_name(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, Component::Normal(name) if win_at::path_changes(name)))
}

/// The open directory of the entry `relative` and the name in it.
fn parent(relative: &Path) -> io::Result<(Arc<File>, Leaf)> {
    let name = Leaf::new(relative.file_name().ok_or_else(refused)?)?;
    let above = relative.parent().unwrap_or_else(|| Path::new(""));
    Ok((directory(above)?, name))
}

/// The directory `relative` below the destination, open.
fn directory(relative: &Path) -> io::Result<Arc<File>> {
    let wanted = steps(relative)?;
    let mut guard = chain();
    let chain = guard.as_mut().ok_or_else(refused)?;
    if wanted.len() > MAX_DEPTH || wanted.contains(&Step::Up) {
        // upstream: syscall.c:3841-3850 - release first, so that the handles
        // of the walk do not come on top of the held ones.
        chain.held.clear();
        return walk(&chain.root, wanted).map(|(found, _)| found);
    }
    let common = chain
        .held
        .iter()
        .zip(&wanted)
        .take_while(|(held, step)| held.step == **step)
        .count();
    chain.held.truncate(common);
    for (at, step) in wanted.iter().enumerate().skip(common) {
        let above = chain
            .held
            .last()
            .map_or(&chain.root, |held| &held.directory);
        // The held directory above may itself have been reached through a link,
        // so only the walk from the destination knows what is above it.
        // upstream: syscall.c:3862-3867 and :3074-3077 - `..` at the held
        // parent gives up, and the caller resolves the path from the start.
        let (directory, linked) = match descend(above, vec![step.clone()])? {
            Some(found) => found,
            None => walk(&chain.root, wanted[..=at].to_vec())?,
        };
        chain.held.push(Held {
            step: step.clone(),
            directory,
            linked,
        });
    }
    Ok(Arc::clone(
        chain
            .held
            .last()
            .map_or(&chain.root, |held| &held.directory),
    ))
}

/// [`descend`] from the destination `root`, above which nothing may rise.
fn walk(root: &Arc<File>, wanted: Vec<Step>) -> io::Result<(Arc<File>, bool)> {
    descend(root, wanted)?.ok_or_else(refused)
}

/// Opens the directory that `wanted` names below `anchor` and tells whether a
/// link was followed. `None` when a `..` rises above `anchor`. A link is read
/// from the handle that was opened for its name, so what is judged is what is
/// followed.
fn descend(anchor: &Arc<File>, wanted: Vec<Step>) -> io::Result<Option<(Arc<File>, bool)>> {
    let mut opened: Vec<Arc<File>> = Vec::new();
    let mut links = 0usize;
    let mut linked = false;
    let mut pending = wanted;
    pending.reverse();
    while let Some(step) = pending.pop() {
        let Step::Into(name) = step else {
            if opened.pop().is_none() {
                return Ok(None);
            }
            continue;
        };
        let current = opened.last().unwrap_or(anchor);
        let entry = win_at::open(current, &name, FILE_READ_ATTRIBUTES)?;
        let found = entry.metadata()?;
        if found.is_symlink() {
            linked = true;
            match target_of(&entry)? {
                // The volume is opened by its own name, so a folder that is
                // changed after its data was read cannot choose another place.
                LinkTarget::Volume(name) => opened.push(Arc::new(open_place(&volume_path(&name))?)),
                LinkTarget::Relative(target) if links < MAX_LINKS => {
                    links += 1;
                    pending.extend(steps(&target)?.into_iter().rev());
                }
                LinkTarget::Relative(_) | LinkTarget::OnVolume | LinkTarget::Other => {
                    return Err(refused());
                }
            }
        } else if found.is_dir() {
            opened.push(Arc::new(entry));
        } else {
            return Err(io::Error::from_raw_os_error(
                ERROR_PATH_NOT_FOUND.cast_signed(),
            ));
        }
    }
    let found = opened.pop().unwrap_or_else(|| Arc::clone(anchor));
    Ok(Some((found, linked)))
}

/// `\??\Volume{GUID}\` as a path that Win32 opens: `\\?\Volume{GUID}\`.
fn volume_path(stored: &OsStr) -> PathBuf {
    let text = stored.to_string_lossy();
    PathBuf::from(format!(r"\\?\{}", text.trim_start_matches(r"\??\")))
}

#[cfg(test)]
mod tests;
