//! The directories upstream's delete pass visits, listed ahead of the walk.

use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::local_copy::overrides::device_identifier;
use crate::local_copy::{CopyContext, DeletePassDir};

use super::super::transcode_filename_component;
use super::file_total::{ListedOperand, walk_lists};
use super::metadata::resolve_effective_metadata;

/// Tells `context` which directories the delete pass visits, where the walk
/// cannot know the filesystem that pass is on. Must be called before anything
/// is transferred.
///
/// Only a command-line directory opens a filesystem to the pass, so the
/// directories below the operands are read only when the operands are not all
/// on the same one.
pub(super) fn note_delete_pass_dirs(context: &mut CopyContext, operands: &[ListedOperand]) {
    if !context.replays_delete_pass() {
        return;
    }
    let root = context.destination_root().to_path_buf();
    let root_device = context.delete_dir_device(&root);
    let mut dirs = Vec::new();
    for operand in operands.iter().filter(|operand| operand.expands) {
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
        dirs.push(DeletePassDir {
            device: context.delete_dir_device(&root.join(&name)),
            name,
            top_dir: true,
        });
    }
    let mut devices = dirs.iter().map(|dir| dir.device.or(root_device));
    let first = devices.next();
    if context.recursive_enabled() && devices.any(|device| Some(device) != first) {
        let operands = operands.iter().filter(|operand| operand.expands);
        for (index, operand) in operands.enumerate() {
            if dirs[index].device.is_none() {
                continue;
            }
            let source_device = fs::metadata(&operand.path)
                .ok()
                .and_then(|metadata| device_identifier(&operand.path, &metadata));
            let name = dirs[index].name.clone();
            list_below(
                context,
                &operand.path,
                operand.listed.as_deref(),
                &name,
                source_device,
                &mut dirs,
            );
        }
    }
    context.set_delete_pass_dirs(dirs);
}

/// Adds the directories below `source` that the walk lists and the destination
/// holds. Below a missing one there is nothing the pass could visit.
fn list_below(
    context: &CopyContext,
    source: &Path,
    relative: Option<&Path>,
    name: &Path,
    source_device: Option<u64>,
    dirs: &mut Vec<DeletePassDir>,
) {
    // The walk reports a merge file or a directory it cannot read.
    let Ok(_rules) = context.enter_directory(source, relative) else {
        return;
    };
    let Ok(entries) = fs::read_dir(source) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() && !file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        let Ok((metadata, file_type)) =
            resolve_effective_metadata(context, &path, &metadata, metadata.file_type())
        else {
            continue;
        };
        // upstream: flist.c:1719-1733 lists a mount point without contents.
        if !file_type.is_dir() || device_identifier(&path, &metadata) != source_device {
            continue;
        }
        let file_name = entry.file_name();
        let relative = relative.map_or_else(
            || PathBuf::from(&file_name),
            |relative| relative.join(&file_name),
        );
        if !walk_lists(context, &relative, true) {
            continue;
        }
        let name = name.join(&*transcode_filename_component(
            &file_name,
            context.options().iconv(),
        ));
        let device = context.delete_dir_device(&context.destination_root().join(&name));
        if device.is_none() {
            continue;
        }
        dirs.push(DeletePassDir {
            name: name.clone(),
            top_dir: false,
            device,
        });
        list_below(context, &path, Some(&relative), &name, source_device, dirs);
    }
}
