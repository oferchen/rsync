//! What upstream's delete pass knows ahead of the walk: the directories it
//! visits and the source read errors that end it.

use std::fs::{self, FileType, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};

#[cfg(unix)]
use crate::local_copy::DeletePassDir;
#[cfg(unix)]
use crate::local_copy::overrides::device_identifier;
use crate::local_copy::{CopyContext, DeleteTiming, LocalCopyError, LocalCopyPlan};

use super::super::{
    follow_symlink_metadata, name_is_convertible, symlink_target_is_safe,
    transcode_filename_component,
};
use super::file_total::{ListedOperand, operand_dir_fails, walk_lists};
use super::metadata::{operand_link_stat, operand_stat_path, resolve_effective_metadata};

/// Whether the pass is decided before or during the walk. One after it knows
/// every error the walk met.
fn decides_before_walk_ends(context: &CopyContext) -> bool {
    matches!(
        context.options().delete_timing(),
        Some(DeleteTiming::Before | DeleteTiming::During | DeleteTiming::Delay)
    )
}

/// The name of `operand` below the destination root; empty for one that names
/// its contents.
fn pass_dir_name(context: &CopyContext, operand: &ListedOperand) -> PathBuf {
    operand
        .listed
        .iter()
        .flat_map(|listed| listed.components())
        .filter(|part| matches!(part, Component::Normal(_)))
        .map(|part| {
            transcode_filename_component(part.as_os_str(), context.options().iconv()).into_owned()
        })
        .collect()
}

/// Ends the delete pass where upstream does when one of several operands cannot
/// be read. The walk takes the operands one after the other and would delete in
/// the directories of the earlier ones first. Must be called before the first
/// deletion.
///
/// The contents of an operand like `src/` are part of the first file list, so
/// an error in them is known before any deletion. Those of an operand `src`
/// arrive just before the pass reaches it, together with those of every other
/// operand of that name.
///
/// upstream: flist.c:2682-2700 and flist.c:3010-3018.
pub(super) fn note_operand_read_errors(
    context: &mut CopyContext,
    plan: &LocalCopyPlan,
    operands: &[ListedOperand],
) {
    if plan.sources().len() < 2
        || !decides_before_walk_ends(context)
        || context.options().ignore_errors_enabled()
    {
        return;
    }
    if operand_read_error(context, plan, operands) {
        context.record_delete_listing_error();
        return;
    }
    for operand in operands.iter().filter(|operand| operand.expands) {
        if !operand_listing_fails(context, operand) {
            continue;
        }
        let name = pass_dir_name(context, operand);
        if name.as_os_str().is_empty() || context.delete_pass_knows_read_errors() {
            context.record_delete_listing_error();
            return;
        }
        context.stop_delete_pass_at(&name);
    }
}

/// Whether listing `operand`, without the directories below it, fails. The walk
/// reports the error.
fn operand_listing_fails(context: &CopyContext, operand: &ListedOperand) -> bool {
    let relative = operand.listed.as_deref();
    let Ok(_rules) = context.enter_directory_for_listing(&operand.path, relative) else {
        return true;
    };
    let entries = match fs::read_dir(&operand.path) {
        Ok(entries) => entries,
        Err(error) => return error.kind() != io::ErrorKind::NotFound,
    };
    let follows = context.copy_links_enabled() || context.copy_unsafe_links_enabled();
    // No entry of a directory that cannot be searched can be examined, so one
    // that can be stands for all but the symlinks to follow.
    let mut searchable = false;
    for entry in entries {
        let Ok(entry) = entry else {
            return true;
        };
        let path = entry.path();
        if !(follows && entry.file_type().is_ok_and(|kind| kind.is_symlink()))
            && name_is_convertible(&entry.file_name(), context.options().iconv())
        {
            searchable = searchable || fs::symlink_metadata(&path).is_ok();
            if searchable {
                continue;
            }
        }
        if listed_subdirectory(context, &path, &listed_child(relative, &entry)).is_err() {
            return true;
        }
    }
    false
}

/// The name of `entry` in the file list, below the directory `relative`.
fn listed_child(relative: Option<&Path>, entry: &fs::DirEntry) -> PathBuf {
    relative.map_or_else(
        || PathBuf::from(entry.file_name()),
        |relative| relative.join(entry.file_name()),
    )
}

/// A general I/O error while listing a source entry.
struct ListingError;

/// The metadata of `path` when the walk lists it as a directory, `None` for an
/// entry that is another file, excluded or gone.
fn listed_subdirectory(
    context: &CopyContext,
    path: &Path,
    relative: &Path,
) -> Result<Option<Metadata>, ListingError> {
    // upstream: flist.c:1656-1701 - a vanished entry is no general error, and
    // one the filters exclude as a file or a directory is none at all.
    let read = match fs::symlink_metadata(path) {
        Ok(metadata) => listed_metadata(context, path, relative, &metadata).ok(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => None,
    };
    let Some((metadata, file_type)) = read else {
        return if context.allows(relative, false) && context.allows(relative, true) {
            Err(ListingError)
        } else {
            Ok(None)
        };
    };
    let is_dir = file_type.is_dir();
    let convertible = path
        .file_name()
        .is_none_or(|name| name_is_convertible(name, context.options().iconv()));
    if !is_dir && convertible || !walk_lists(context, relative, is_dir) {
        return Ok(None);
    }
    // upstream: flist.c:2000-2023.
    if convertible {
        Ok(Some(metadata))
    } else {
        Err(ListingError)
    }
}

/// Tells `context` which directories the delete pass visits under `-x`, and
/// where a source read error ends it, as far as the walk cannot know in time.
/// Must be called before anything is transferred.
///
/// Only a command-line directory opens a filesystem to the pass, so nothing is
/// read unless one is on another filesystem than the destination root.
///
/// A merge file that cannot be parsed, or that names one that cannot be opened,
/// ends the run here, before the first deletion: upstream's sender exits on it
/// (exclude.c:136 and :1719) while the receiver still waits for the list.
#[cfg(unix)]
pub(super) fn note_delete_pass_dirs(
    context: &mut CopyContext,
    operands: &[ListedOperand],
) -> Result<(), LocalCopyError> {
    if !context.one_file_system_enabled() || !decides_before_walk_ends(context) {
        return Ok(());
    }
    let root = context.destination_root().to_path_buf();
    let root_device = context.delete_dir_device(&root);
    let expanded: Vec<_> = operands.iter().filter(|operand| operand.expands).collect();
    let mut dirs: Vec<_> = expanded
        .iter()
        .map(|operand| {
            let name = pass_dir_name(context, operand);
            DeletePassDir {
                device: context.pass_dir_device(&root.join(&name)),
                name,
                top_dir: true,
                read_error: false,
            }
        })
        .collect();
    if dirs
        .iter()
        .all(|dir| dir.device.is_none() || dir.device == root_device)
    {
        return Ok(());
    }
    if context.replays_delete_pass()
        || context.delete_pass_knows_read_errors()
        || context.reads_dir_merge_files()
    {
        for (own, operand) in expanded.iter().enumerate() {
            let source_device = fs::metadata(&operand.path)
                .ok()
                .and_then(|metadata| device_identifier(&operand.path, &metadata));
            list_below(
                context,
                &operand.path,
                operand.listed.as_deref(),
                own,
                source_device,
                &mut dirs,
            )?;
        }
    }
    context.set_delete_pass_dirs(dirs);
    Ok(())
}

/// Whether an operand that lists nothing failed for another reason than being
/// absent.
///
/// upstream: flist.c:686-694 and flist.c:2948-2956 set IOERR_GENERAL.
fn operand_read_error(
    context: &CopyContext,
    plan: &LocalCopyPlan,
    operands: &[ListedOperand],
) -> bool {
    plan.sources().iter().enumerate().any(|(index, source)| {
        if operands.iter().any(|operand| operand.index == index) {
            return false;
        }
        if operand_dir_fails(context, source) {
            return true;
        }
        let path = operand_stat_path(context, source);
        operand_link_stat(context, source, &path)
            .and_then(|metadata| {
                if context.copy_links_enabled() {
                    fs::metadata(&path)
                } else {
                    Ok(metadata)
                }
            })
            .is_err_and(|error| error.kind() != io::ErrorKind::NotFound)
    })
}

/// Adds the directories below `source` that the walk lists with contents, and
/// marks `dirs[own]`, the entry of `source` itself, when it cannot be read in
/// full. The walk reports the error.
#[cfg(unix)]
fn list_below(
    context: &CopyContext,
    source: &Path,
    relative: Option<&Path>,
    own: usize,
    source_device: Option<u64>,
    dirs: &mut Vec<DeletePassDir>,
) -> Result<(), LocalCopyError> {
    let _rules = context.enter_directory_for_listing(source, relative)?;
    let entries = match fs::read_dir(source) {
        Ok(entries) => entries,
        Err(error) => {
            dirs[own].read_error = error.kind() != io::ErrorKind::NotFound;
            return Ok(());
        }
    };
    for entry in entries {
        context.check_shutdown()?;
        let Ok(entry) = entry else {
            dirs[own].read_error = true;
            return Ok(());
        };
        let path = entry.path();
        let relative = listed_child(relative, &entry);
        let metadata = match listed_subdirectory(context, &path, &relative) {
            Ok(Some(metadata)) => metadata,
            Ok(None) => continue,
            Err(ListingError) => {
                dirs[own].read_error = true;
                continue;
            }
        };
        // upstream: flist.c:1719-1733 lists a mount point without contents.
        if !context.recursive_enabled() || device_identifier(&path, &metadata) != source_device {
            continue;
        }
        let name = dirs[own].name.join(&*transcode_filename_component(
            &entry.file_name(),
            context.options().iconv(),
        ));
        let device = context.pass_dir_device(&context.destination_root().join(&name));
        dirs.push(DeletePassDir {
            name,
            top_dir: false,
            device,
            read_error: false,
        });
        let child = dirs.len() - 1;
        list_below(context, &path, Some(&relative), child, source_device, dirs)?;
    }
    Ok(())
}

/// What the walk lists `path` as, following a symlink where the options do.
///
/// upstream: flist.c:480-507 `readlink_stat()`.
fn listed_metadata(
    context: &CopyContext,
    path: &Path,
    relative: &Path,
    metadata: &Metadata,
) -> Result<(Metadata, FileType), LocalCopyError> {
    if metadata.file_type().is_symlink()
        && context.copy_unsafe_links_enabled()
        && !fs::read_link(path).is_ok_and(|target| {
            symlink_target_is_safe(&target, context.strip_safety_prefix(relative))
        })
    {
        let metadata = follow_symlink_metadata(path)?;
        let file_type = metadata.file_type();
        return Ok((metadata, file_type));
    }
    resolve_effective_metadata(context, path, metadata, metadata.file_type())
}
