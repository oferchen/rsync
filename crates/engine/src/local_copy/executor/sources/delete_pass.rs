//! The directories upstream's delete pass visits, listed ahead of the walk.

use std::fs::{self, FileType, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::local_copy::overrides::device_identifier;
use crate::local_copy::{
    CopyContext, DeletePassDir, DeleteTiming, LocalCopyError, LocalCopyErrorKind, LocalCopyPlan,
    operand_change_dir_failure, operand_parent_change_dir_failure,
};

use super::super::{
    follow_symlink_metadata, name_is_convertible, symlink_target_is_safe,
    transcode_filename_component,
};
use super::file_total::{ListedOperand, walk_lists};
use super::metadata::{operand_link_stat, operand_stat_path, resolve_effective_metadata};

/// Tells `context` which directories the delete pass visits under `-x`, and
/// where a source read error ends it, as far as the walk cannot know in time.
/// Must be called before anything is transferred.
///
/// Only a command-line directory opens a filesystem to the pass, so nothing is
/// read unless one is on another filesystem than the destination root.
///
/// A merge file that cannot be parsed ends the run here, before the first
/// deletion: upstream's sender exits on it (exclude.c:136) while the receiver
/// still waits for the list.
pub(super) fn note_delete_pass_dirs(
    context: &mut CopyContext,
    plan: &LocalCopyPlan,
    operands: &[ListedOperand],
) -> Result<(), LocalCopyError> {
    if !context.one_file_system_enabled()
        || !matches!(
            context.options().delete_timing(),
            Some(DeleteTiming::Before | DeleteTiming::During | DeleteTiming::Delay)
        )
    {
        return Ok(());
    }
    let root = context.destination_root().to_path_buf();
    let root_device = context.delete_dir_device(&root);
    let expanded: Vec<_> = operands.iter().filter(|operand| operand.expands).collect();
    let mut dirs: Vec<_> = expanded
        .iter()
        .map(|operand| {
            let name: PathBuf = operand
                .listed
                .iter()
                .flat_map(|listed| listed.components())
                .filter(|part| matches!(part, Component::Normal(_)))
                .map(|part| {
                    transcode_filename_component(part.as_os_str(), context.options().iconv())
                        .into_owned()
                })
                .collect();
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
    let operand_error = operand_read_error(context, plan, operands);
    context.set_delete_pass_dirs(dirs, operand_error);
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
        if !context.sender_options().relative_paths_enabled()
            && (operand_change_dir_failure(source.path()).is_some()
                || operand_parent_change_dir_failure(source.path()).is_some())
        {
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
fn list_below(
    context: &CopyContext,
    source: &Path,
    relative: Option<&Path>,
    own: usize,
    source_device: Option<u64>,
    dirs: &mut Vec<DeletePassDir>,
) -> Result<(), LocalCopyError> {
    let _rules = match context.enter_directory(source, relative) {
        Ok(rules) => rules,
        Err(error) if matches!(error.kind(), LocalCopyErrorKind::FilterSyntax { .. }) => {
            return Err(error);
        }
        // Upstream passes over a merge file it cannot open. The walk reports it.
        Err(_) => return Ok(()),
    };
    let entries = match fs::read_dir(source) {
        Ok(entries) => entries,
        Err(error) => {
            dirs[own].read_error = error.kind() != io::ErrorKind::NotFound;
            return Ok(());
        }
    };
    for entry in entries {
        let Ok(entry) = entry else {
            dirs[own].read_error = true;
            return Ok(());
        };
        let path = entry.path();
        let file_name = entry.file_name();
        let relative = relative.map_or_else(
            || PathBuf::from(&file_name),
            |relative| relative.join(&file_name),
        );
        // upstream: flist.c:1656-1701 - a vanished entry is no general error,
        // and one the filters exclude as a file or a directory is none at all.
        let read = match fs::symlink_metadata(&path) {
            Ok(metadata) => listed_metadata(context, &path, &relative, &metadata).ok(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => None,
        };
        let Some((metadata, file_type)) = read else {
            dirs[own].read_error |=
                context.allows(&relative, false) && context.allows(&relative, true);
            continue;
        };
        let is_dir = file_type.is_dir();
        let convertible = name_is_convertible(&file_name, context.options().iconv());
        if !is_dir && convertible || !walk_lists(context, &relative, is_dir) {
            continue;
        }
        if !convertible {
            // upstream: flist.c:2000-2023.
            dirs[own].read_error = true;
            continue;
        }
        // upstream: flist.c:1719-1733 lists a mount point without contents.
        if !context.recursive_enabled() || device_identifier(&path, &metadata) != source_device {
            continue;
        }
        let name = dirs[own].name.join(&*transcode_filename_component(
            &file_name,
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
