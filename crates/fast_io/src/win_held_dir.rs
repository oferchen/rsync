//! The directory of the current entry, held open together with the directories
//! above it up to the entered destination.
//!
//! Entries of one directory follow each other, so each directory is opened
//! once while the copy is inside it. A held directory that is moved keeps
//! receiving its entries, and one that is turned into a link refuses them; no
//! call can be led out of the destination after the directory was opened.
//!
//! # Upstream Reference
//!
//! - `rsync-3.5.2/syscall.c:3771-3788` - the persistent ancestor stack.
//! - `rsync-3.5.2/syscall.c:3812-3884` `dpc_dir_fd()` - reuse of the common
//!   part of the path.
//! - `rsync-3.5.2/syscall.c:3103-3177` `ds_descend()` - the rule for one name.

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use windows_sys::Win32::Foundation::ERROR_PATH_NOT_FOUND;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE,
};

use crate::reparse_point::{LinkTarget, target_of};
use crate::win_at::{self, Leaf};
use crate::win_dest_walk::{MAX_LINKS, push_names, refused};

/// upstream: `rsync-3.5.2/syscall.c:3790` `DPC_MAXDEPTH`.
const MAX_DEPTH: usize = 64;

static CHAIN: Mutex<Option<Chain>> = Mutex::new(None);

struct Chain {
    /// The destination that was entered.
    root: Arc<File>,
    /// The destination was named with `\\?\`, so names are used as they are.
    exact: bool,
    /// The directories below it, each with the name it was reached by.
    held: Vec<(OsString, Arc<File>)>,
}

impl Chain {
    /// The directory `relative`, walked from the destination.
    fn walk(&self, relative: &Path) -> io::Result<Arc<File>> {
        descend(&self.root, relative, self.exact)?.ok_or_else(refused)
    }
}

fn chain() -> MutexGuard<'static, Option<Chain>> {
    CHAIN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Opens `path` for its place only. Sharing everything lets others rename and
/// remove the directory itself; Windows still refuses to rename one above it.
pub(crate) fn open_place(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

/// Holds `root`, the destination that was entered. A link in `root` itself is
/// the operator's own and is followed. With `--insecure-links` nothing is held.
///
/// # Errors
///
/// The error of opening `root`.
pub(crate) fn enter(root: &Path) -> io::Result<()> {
    // upstream: syscall.c:126-127 secure_relpath_active()
    if crate::confinement::session_optout_allowed() {
        leave();
        return Ok(());
    }
    let exact = matches!(
        root.components().next(),
        Some(Component::Prefix(prefix)) if prefix.kind().is_verbatim()
    );
    let entered = Chain {
        root: Arc::new(open_place(root)?),
        exact,
        held: Vec::new(),
    };
    *chain() = Some(entered);
    Ok(())
}

/// Lets go of the destination and everything below it.
pub(crate) fn leave() {
    *chain() = None;
}

/// Lets go of the directories below the destination, so that others can
/// rename them.
pub(crate) fn release() {
    if let Some(chain) = chain().as_mut() {
        chain.held.clear();
    }
}

/// Lets go of the directory `relative` and those below it, before it is
/// renamed or removed: Windows refuses to rename a directory while one below
/// it is open, whoever opened it.
pub(crate) fn release_below(relative: &Path) {
    if let Some(chain) = chain().as_mut()
        && let Some(names) = plain_names(relative)
        && names.len() <= chain.held.len()
        && chain
            .held
            .iter()
            .zip(&names)
            .all(|(held, name)| held.0 == *name)
    {
        chain.held.truncate(names.len().saturating_sub(1));
    }
}

/// The names of `relative`, or `None` when it holds a `..`.
fn plain_names(relative: &Path) -> Option<Vec<&OsStr>> {
    relative
        .components()
        .filter(|component| *component != Component::CurDir)
        .map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect()
}

/// The directory `relative` below the destination, open.
///
/// # Errors
///
/// The refusal of a link that leaves the destination, or the error of an open.
pub(crate) fn directory(relative: &Path) -> io::Result<Arc<File>> {
    let mut guard = chain();
    let chain = guard.as_mut().ok_or_else(refused)?;
    let names = plain_names(relative).filter(|names| names.len() <= MAX_DEPTH);
    let Some(names) = names else {
        // upstream: syscall.c:3841-3850 - release first, so that the handles
        // of the walk do not come on top of the held ones.
        chain.held.clear();
        return chain.walk(relative);
    };
    let common = chain
        .held
        .iter()
        .zip(&names)
        .take_while(|(held, name)| held.0 == **name)
        .count();
    chain.held.truncate(common);
    for (at, name) in names.iter().enumerate().skip(common) {
        let above = chain.held.last().map_or(&chain.root, |(_, held)| held);
        // The held directory above may itself have been reached through a link,
        // so only the walk from the destination knows what is above it.
        // upstream: syscall.c:3862-3867 and :3074-3077 - `..` at the held
        // parent gives up, and the caller resolves the path from the start.
        let opened = match descend(above, Path::new(name), chain.exact)? {
            Some(opened) => opened,
            None => chain.walk(&names[..=at].iter().collect::<PathBuf>())?,
        };
        chain.held.push(((*name).to_os_string(), opened));
    }
    Ok(Arc::clone(
        chain.held.last().map_or(&chain.root, |(_, held)| held),
    ))
}

/// The open parent of the entry `relative` and the name in it.
///
/// # Errors
///
/// As [`directory`] and [`Leaf::new`]; the refusal for a path without a name.
pub(crate) fn parent(relative: &Path) -> io::Result<(Arc<File>, Leaf)> {
    let name = relative.file_name().ok_or_else(refused)?;
    let directory = directory(relative.parent().unwrap_or_else(|| Path::new("")))?;
    let exact = chain().as_ref().is_some_and(|chain| chain.exact);
    Ok((directory, Leaf::new(name, exact)?))
}

/// Opens the directory `relative` names below `anchor`, or returns `None` when
/// a `..` rises above `anchor`. A link is read from the handle that was opened
/// for its name, so what is judged is what is followed.
fn descend(anchor: &Arc<File>, relative: &Path, exact: bool) -> io::Result<Option<Arc<File>>> {
    let mut opened: Vec<Arc<File>> = Vec::new();
    let mut links = 0usize;
    let mut pending = Vec::new();
    push_names(&mut pending, relative)?;
    while let Some(name) = pending.pop() {
        if name == ".." {
            if opened.pop().is_none() {
                return Ok(None);
            }
            continue;
        }
        let current = opened.last().unwrap_or(anchor);
        let entry = win_at::open(current, &Leaf::new(&name, exact)?, FILE_READ_ATTRIBUTES)?;
        let found = entry.metadata()?;
        if found.is_symlink() {
            match target_of(&entry)? {
                // The volume is opened by its own name, so a folder that is
                // changed after its data was read cannot choose another place.
                LinkTarget::Volume(name) => opened.push(Arc::new(open_place(&volume_path(&name))?)),
                LinkTarget::Relative(target) if links < MAX_LINKS => {
                    links += 1;
                    push_names(&mut pending, &target)?;
                }
                LinkTarget::Relative(_) | LinkTarget::Other => return Err(refused()),
            }
        } else if found.is_dir() {
            opened.push(Arc::new(entry));
        } else {
            return Err(io::Error::from_raw_os_error(
                ERROR_PATH_NOT_FOUND.cast_signed(),
            ));
        }
    }
    Ok(Some(opened.pop().unwrap_or_else(|| Arc::clone(anchor))))
}

/// `\??\Volume{GUID}\` as a path that Win32 opens: `\\?\Volume{GUID}\`.
fn volume_path(stored: &OsStr) -> PathBuf {
    let text = stored.to_string_lossy();
    PathBuf::from(format!(r"\\?\{}", text.trim_start_matches(r"\??\")))
}

#[cfg(test)]
mod tests;
