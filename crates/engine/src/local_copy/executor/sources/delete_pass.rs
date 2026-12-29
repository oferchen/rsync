//! What upstream's delete pass knows ahead of the walk: the directories it
//! visits and the source read errors that end it.

#[cfg(unix)]
use std::collections::HashSet;
use std::fs::{self, FileType, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};

#[cfg(unix)]
use crate::local_copy::DeletePassDir;
use crate::local_copy::overrides::device_identifier;
use crate::local_copy::{CopyContext, DeleteTiming, LocalCopyError, LocalCopyPlan};

use super::super::{
    follow_symlink_metadata, name_is_convertible, symlink_target_is_safe,
    transcode_filename_component,
};
use super::file_total::ListedOperand;
use super::metadata::{
    operand_dir_failure, operand_link_stat, operand_stat_path, resolve_effective_metadata,
};

/// Whether the pass is decided before or during the walk.
#[cfg(unix)]
fn decides_before_walk_ends(context: &CopyContext) -> bool {
    matches!(
        context.options().delete_timing(),
        Some(DeleteTiming::Before | DeleteTiming::During | DeleteTiming::Delay)
    )
}

/// The name of `operand` below the destination root; empty for one that names
/// its contents.
fn pass_dir_name(context: &CopyContext, operand: &ListedOperand) -> PathBuf {
    listed_name(context, operand.listed.as_deref())
}

/// The name below the destination root of the operand listed as `listed`.
pub(super) fn listed_name(context: &CopyContext, listed: Option<&Path>) -> PathBuf {
    listed
        .iter()
        .flat_map(|listed| listed.components())
        .filter(|part| matches!(part, Component::Normal(_)))
        .map(|part| {
            transcode_filename_component(part.as_os_str(), context.options().iconv()).into_owned()
        })
        .collect()
}

/// Tells `context` the names `--delete-missing-args` deletes. Must be called
/// before the first deletion.
pub(super) fn note_missing_operands(context: &mut CopyContext, operands: &[ListedOperand]) {
    let names = operands
        .iter()
        .filter(|operand| operand.missing)
        .map(|operand| pass_dir_name(context, operand))
        .collect();
    context.set_missing_operands(names);
}

/// Tells `context` which command-line directories lie inside an earlier
/// `--relative` one. They are not walked again (`source_root_already_covered`),
/// but they open their filesystem to the delete pass of `-x` like any other.
///
/// upstream: flist.c:3092-3094 marks each operand FLAG_TOP_DIR.
#[cfg(unix)]
pub(super) fn note_covered_operands(context: &mut CopyContext, operands: &[ListedOperand]) {
    if !context.sender_options().relative_paths_enabled()
        || !context.one_file_system_enabled()
        || context.options().delete_timing().is_none()
    {
        return;
    }
    let root = context.destination_root().to_path_buf();
    let mut earlier = HashSet::new();
    for operand in operands.iter().filter(|operand| operand.expands) {
        if operand.path.ancestors().any(|dir| earlier.contains(dir)) {
            let name = pass_dir_name(context, operand);
            context.note_covered_delete_top_dir(&root.join(name));
        }
        earlier.insert(operand.path.as_path());
    }
}

/// Ends the delete pass where upstream does when one of several operands cannot
/// be read in full. The walk takes the operands one after the other and would
/// delete in the directories of the earlier ones first. Must be called before
/// the first deletion.
///
/// The contents of an operand like `src/` are part of the first file list, so
/// an error in them is known before any deletion. Those of a directory below,
/// or of an operand `src`, arrive just before the pass reaches it, together
/// with those of every other directory of that name.
///
/// An operand that is not listed, such as a missing one, does not end the pass
/// by itself. Where upstream has the whole list before the first deletion, the
/// directories below the others are then read first, and an error in any of them
/// ends the pass. The same goes for runs in which read errors arrive early
/// (`read_errors_arrive_early`). `--delete-after` needs no such reading: the
/// walk has met every error before the first deletion.
///
/// With `--hard-links` under incremental recursion the directories are always
/// read first, because upstream waits for 500 entries before its first deletion.
/// In a larger tree upstream deletes until the error arrives, this copy nothing.
///
/// The tests for an operand that is not listed and for hard links are temporary:
/// one rule for when a read error is known, with one source or several, replaces
/// them and counts the entries (#9301).
///
/// upstream: flist.c:2759-2777, flist.c:3033-3037, flist.c:3097-3105 and
/// generator.c:3309-3315.
pub(super) fn note_operand_read_errors(
    context: &mut CopyContext,
    plan: &LocalCopyPlan,
    operands: &[ListedOperand],
) -> Result<(), LocalCopyError> {
    if plan.sources().len() < 2
        || context.options().delete_timing().is_none()
        || context.options().ignore_errors_enabled()
    {
        return Ok(());
    }
    if operand_read_error(context, plan, operands) {
        context.record_delete_listing_error();
        return Ok(());
    }
    let knows_errors = context.delete_pass_knows_read_errors();
    let unlisted = operands.len() < plan.sources().len();
    let waits_for_links = !knows_errors && context.options().hard_links_enabled();
    let reads_ahead = context.options().delete_timing() != Some(DeleteTiming::After)
        && (waits_for_links || unlisted && (knows_errors || context.read_errors_arrive_early()));
    let reads_all = reads_ahead || !walks_in_list_order(context, plan);
    let mut failed = Vec::new();
    for operand in operands.iter().filter(|operand| operand.expands) {
        let name = pass_dir_name(context, operand);
        let descend = reads_all || !name.as_os_str().is_empty() && context.is_shared(&name);
        find_read_errors(
            context,
            &operand.path,
            operand.listed.as_deref(),
            name,
            descend,
            &mut failed,
        )?;
    }
    let known_first =
        knows_errors || reads_ahead || failed.iter().any(|name| name.as_os_str().is_empty());
    if known_first && !failed.is_empty() {
        context.record_delete_listing_error();
        return Ok(());
    }
    for name in failed {
        context.stop_delete_pass_at(&name);
    }
    Ok(())
}

/// Whether the walk visits the top-level names in the order of upstream's one
/// sorted list. Below a name that several operands share it still takes one
/// operand after the other.
fn walks_in_list_order(context: &CopyContext, plan: &LocalCopyPlan) -> bool {
    let contents = plan
        .sources()
        .iter()
        .filter(|source| source.copy_contents())
        .count();
    !context.sender_options().relative_paths_enabled()
        && (contents == 0
            || contents == plan.sources().len()
                && !context.sender_options().one_file_system_enabled()
                && context.options().get_batch_writer().is_none())
}

/// Adds to `failed` the names, below the destination root, of the directories
/// that cannot be listed in full: `source` itself and, with `descend`, those
/// below it. Without `descend` only those that several operands share are
/// entered. The walk reports the errors.
///
/// A merge file that cannot be parsed, or that names one that cannot be opened,
/// is no read error but ends the run: upstream's sender exits on it
/// (exclude.c:136 and :1737) and never sets `io_error`.
fn find_read_errors(
    context: &CopyContext,
    source: &Path,
    relative: Option<&Path>,
    name: PathBuf,
    descend: bool,
    failed: &mut Vec<PathBuf>,
) -> Result<(), LocalCopyError> {
    let _rules = context.enter_directory_for_listing(source, relative)?;
    let entries = match fs::read_dir(source) {
        Ok(entries) => entries,
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                failed.push(name);
            }
            return Ok(());
        }
    };
    let follows = context.copy_links_enabled()
        || context.copy_unsafe_links_enabled()
        || context.copy_dirlinks_enabled();
    let device = sender_boundary(context, source);
    // No entry of a directory that cannot be searched can be examined, so one
    // that can be stands for the others that need no look at their target.
    let mut searchable = false;
    let mut complete = true;
    for entry in entries {
        context.check_shutdown()?;
        let Ok(entry) = entry else {
            complete = false;
            break;
        };
        let path = entry.path();
        let file_name = entry.file_name();
        let plain = entry
            .file_type()
            .is_ok_and(|kind| !(kind.is_dir() || follows && kind.is_symlink()));
        if plain && name_is_convertible(&file_name, context.options().iconv()) {
            searchable = searchable || fs::symlink_metadata(&path).is_ok();
            if searchable {
                continue;
            }
        }
        let child = listed_child(relative, &entry);
        match listed_subdirectory(context, &path, &child) {
            Ok(Some(metadata)) if context.recursive_enabled() => {
                // upstream: flist.c:1778-1792 lists a mount point without
                // contents.
                if device.is_some() && device_identifier(&path, &metadata) != device {
                    continue;
                }
                let name = name.join(&*transcode_filename_component(
                    &file_name,
                    context.options().iconv(),
                ));
                if descend || context.is_shared(&name) {
                    find_read_errors(context, &path, Some(&child), name, true, failed)?;
                }
            }
            Ok(_) => {}
            Err(ListingError) => complete = false,
        }
    }
    if !complete {
        failed.push(name);
    }
    Ok(())
}

/// The filesystem the sender stays on below `source`, `None` when it enters
/// mount points.
///
/// With `-M` only one half may have `-x`. The source is read by the sender, so
/// its option counts here; the receiver's decides what may be deleted.
///
/// upstream: pipe.c:146-153 gives `-M` to the receiver only; flist.c:3087 and
/// flist.c:1778 are the sender's.
fn sender_boundary(context: &CopyContext, source: &Path) -> Option<u64> {
    if !context.sender_options().one_file_system_enabled() {
        return None;
    }
    fs::metadata(source)
        .ok()
        .and_then(|metadata| device_identifier(source, &metadata))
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
    // upstream: flist.c:1710-1760 - a vanished entry is no general error, and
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
    if !is_dir && convertible || !context.allows(relative, is_dir) {
        return Ok(None);
    }
    // upstream: flist.c:2069-2092.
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
/// (exclude.c:136 and :1737) while the receiver still waits for the list.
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
            let source_device = sender_boundary(context, &operand.path);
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
/// upstream: flist.c:703-711 and flist.c:3030-3038 set IOERR_GENERAL.
fn operand_read_error(
    context: &CopyContext,
    plan: &LocalCopyPlan,
    operands: &[ListedOperand],
) -> bool {
    plan.sources().iter().enumerate().any(|(index, source)| {
        if operands.iter().any(|operand| operand.index == index) {
            return false;
        }
        if operand_dir_failure(context, source).is_some() {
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
        // upstream: flist.c:1778-1792 lists a mount point without contents.
        if !context.recursive_enabled()
            || source_device.is_some() && device_identifier(&path, &metadata) != source_device
        {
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
/// upstream: flist.c:499-526 `readlink_stat()`.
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::local_copy::{
        DirMergeOptions, DirMergeRule, FilterProgram, FilterProgramEntry, LocalCopyExecution,
        LocalCopyOptions,
    };
    use std::os::unix::fs::PermissionsExt;

    /// The directories below `source`, named `b`, that cannot be read when each
    /// may hold a merge file.
    fn failed_below(source: &Path) -> Result<Vec<PathBuf>, LocalCopyError> {
        let program = FilterProgram::new([FilterProgramEntry::DirMerge(DirMergeRule::new(
            ".rules",
            DirMergeOptions::default(),
        ))])
        .expect("program compiles");
        let context = CopyContext::new(
            LocalCopyExecution::Apply,
            LocalCopyOptions::default()
                .recursive(true)
                .with_filter_program(Some(program)),
            None,
            source.with_file_name("dst"),
        );
        let mut failed = Vec::new();
        find_read_errors(&context, source, None, "b".into(), true, &mut failed)?;
        Ok(failed)
    }

    /// A closed directory also hides its merge file. That is one read error, at
    /// this directory, and never the fatal error of a bad merge file.
    #[test]
    fn a_closed_directory_is_a_read_error() {
        if rustix::process::geteuid().is_root() {
            return;
        }
        for (mode, rules_mode, expected) in [
            (0o000, 0o644, vec![PathBuf::from("b/sub")]),
            (0o444, 0o644, vec![PathBuf::from("b/sub")]),
            (0o311, 0o644, vec![PathBuf::from("b/sub")]),
            // A merge file that cannot be opened is passed over.
            (0o755, 0o000, Vec::new()),
        ] {
            let temp = tempfile::tempdir().expect("tempdir");
            let closed = temp.path().join("src/sub");
            fs::create_dir_all(&closed).expect("source directory");
            fs::write(closed.join("k"), b"k").expect("source file");
            fs::write(closed.join(".rules"), b"- none\n").expect("merge file");
            let chmod = |path: &Path, mode| {
                fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
            };
            chmod(&closed.join(".rules"), rules_mode);
            chmod(&closed, mode);
            let failed = failed_below(&temp.path().join("src"));
            chmod(&closed, 0o755);
            let failed = failed.expect("a read error does not end the run");
            assert_eq!(failed, expected, "{mode:o} {rules_mode:o}");
        }
    }

    /// A directory at the name of the merge file opens and cannot be read, so its
    /// rules are not known. The run ends here, before anything is deleted.
    ///
    /// upstream: exclude.c parse_filter_file() exits RERR_FILEIO.
    #[test]
    fn a_directory_at_the_merge_file_name_ends_the_run() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(temp.path().join("src/sub/.rules")).expect("source directory");
        let error = failed_below(&temp.path().join("src")).expect_err("a stop");
        assert_eq!(error.exit_code(), 11, "{error}");
    }

    /// A directory that is gone when it is listed stops neither the run nor the
    /// delete pass.
    ///
    /// upstream: flist.c:2454-2458 reports it as vanished, which is not the
    /// general error generator.c:365 tests.
    #[test]
    fn a_vanished_directory_is_no_read_error() {
        let temp = tempfile::tempdir().expect("tempdir");
        let failed = failed_below(&temp.path().join("gone")).expect("no stop");
        assert!(failed.is_empty(), "{failed:?}");
    }
}
