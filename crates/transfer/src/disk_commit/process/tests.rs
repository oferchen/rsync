//! Unit tests for the disk commit process submodules.

use super::*;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Verifies the io_uring RENAMEAT2 fallback renames a file regardless of
/// whether io_uring handles it or `std::fs::rename` does.
#[test]
fn rename_with_io_uring_fallback_moves_file() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("rename_src.txt");
    let dst = dir.path().join("rename_dst.txt");

    fs::write(&src, b"io_uring rename data").unwrap();

    rename_with_io_uring_fallback(&src, &dst).unwrap();

    assert!(!src.exists());
    assert!(dst.exists());
    assert_eq!(fs::read(&dst).unwrap(), b"io_uring rename data");
}

/// Verifies the rename replaces an existing destination file.
#[test]
fn rename_with_io_uring_fallback_replaces_existing() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("rename_replace_src.txt");
    let dst = dir.path().join("rename_replace_dst.txt");

    fs::write(&src, b"new data").unwrap();
    fs::write(&dst, b"old data").unwrap();

    rename_with_io_uring_fallback(&src, &dst).unwrap();

    assert!(!src.exists());
    assert_eq!(fs::read(&dst).unwrap(), b"new data");
}

/// Verifies the rename fails with an error when the source does not exist.
#[test]
fn rename_with_io_uring_fallback_fails_for_missing_source() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("missing_src.txt");
    let dst = dir.path().join("rename_fail_dst.txt");

    let result = rename_with_io_uring_fallback(&src, &dst);
    assert!(result.is_err());
}

/// Verifies `is_cross_device` correctly identifies EXDEV errors.
#[test]
fn is_cross_device_detects_exdev() {
    #[cfg(unix)]
    {
        let exdev = io::Error::from_raw_os_error(fast_io::errno::EXDEV);
        assert!(is_cross_device(&exdev));
    }
    let not_found = io::Error::new(io::ErrorKind::NotFound, "not found");
    assert!(!is_cross_device(&not_found));

    let perm = io::Error::from_raw_os_error(1); // EPERM
    assert!(!is_cross_device(&perm));
}

/// Verifies `make_writer` selects [`Writer::Macos`] when sparse mode is
/// disabled and `append_offset` is zero, so the `F_NOCACHE` + `writev`
/// optimization is engaged on the common write path.
///
/// Gated off when `macos-gcd` is enabled: that feature routes the same
/// non-sparse/zero-offset path to [`Writer::MacosGcd`] instead (covered by
/// `make_writer_selects_macos_gcd_when_feature_enabled`).
#[cfg(all(target_os = "macos", not(feature = "macos-gcd")))]
#[test]
fn make_writer_selects_macos_for_non_sparse_zero_offset() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("macos_writer_select.bin");
    let file = fs::File::create(&path).unwrap();
    let mut write_buf = Vec::with_capacity(256 * 1024);

    let writer = make_writer(
        file,
        &mut write_buf,
        None,
        None,
        /* use_sparse */ false,
        /* append_offset */ 0,
        /* is_inplace */ false,
        /* size_hint */ 0,
    )
    .unwrap();

    assert!(
        matches!(writer, Writer::Macos(_)),
        "macOS non-sparse zero-offset writes must select Writer::Macos"
    );
}

/// Verifies `make_writer` falls back to [`Writer::Buffered`] when sparse
/// mode or append mode is active on macOS, preserving `Seek` semantics.
#[cfg(target_os = "macos")]
#[test]
fn make_writer_falls_back_to_buffered_when_seek_required() {
    let dir = tempfile::tempdir().unwrap();

    // Sparse mode forces buffered.
    let sparse_path = dir.path().join("sparse.bin");
    let sparse_file = fs::File::create(&sparse_path).unwrap();
    let mut sparse_buf = Vec::with_capacity(256 * 1024);
    let sparse_writer = make_writer(
        sparse_file,
        &mut sparse_buf,
        None,
        None,
        /* use_sparse */ true,
        /* append_offset */ 0,
        /* is_inplace */ false,
        /* size_hint */ 0,
    )
    .unwrap();
    assert!(
        matches!(sparse_writer, Writer::Buffered(_)),
        "sparse mode must select Writer::Buffered"
    );

    // Append mode forces buffered.
    let append_path = dir.path().join("append.bin");
    let append_file = fs::File::create(&append_path).unwrap();
    let mut append_buf = Vec::with_capacity(256 * 1024);
    let append_writer = make_writer(
        append_file,
        &mut append_buf,
        None,
        None,
        /* use_sparse */ false,
        /* append_offset */ 4096,
        /* is_inplace */ false,
        /* size_hint */ 0,
    )
    .unwrap();
    assert!(
        matches!(append_writer, Writer::Buffered(_)),
        "append mode must select Writer::Buffered"
    );
}

/// Verifies `make_writer` selects [`Writer::MacosGcd`] for the common
/// non-sparse, zero-offset path when the `macos-gcd` feature is enabled, so
/// the GCD (`dispatch_io`) writer replaces the F_NOCACHE + writev writer.
#[cfg(all(target_os = "macos", feature = "macos-gcd"))]
#[test]
fn make_writer_selects_macos_gcd_when_feature_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("macos_gcd_select.bin");
    let file = fs::File::create(&path).unwrap();
    let mut write_buf = Vec::with_capacity(256 * 1024);

    let writer = make_writer(
        file,
        &mut write_buf,
        None,
        None,
        /* use_sparse */ false,
        /* append_offset */ 0,
        /* is_inplace */ false,
        /* size_hint */ 0,
    )
    .unwrap();

    assert!(
        matches!(writer, Writer::MacosGcd(_)),
        "macOS non-sparse zero-offset writes must select Writer::MacosGcd \
         when the macos-gcd feature is on"
    );
}

/// Verifies the GCD writer falls back to [`Writer::Buffered`] under sparse or
/// append mode, which both require `Seek` that the channel cannot provide.
#[cfg(all(target_os = "macos", feature = "macos-gcd"))]
#[test]
fn make_writer_macos_gcd_falls_back_to_buffered_for_seek() {
    let dir = tempfile::tempdir().unwrap();

    let sparse_path = dir.path().join("gcd_sparse.bin");
    let sparse_file = fs::File::create(&sparse_path).unwrap();
    let mut sparse_buf = Vec::with_capacity(256 * 1024);
    let sparse_writer = make_writer(
        sparse_file,
        &mut sparse_buf,
        None,
        None,
        /* use_sparse */ true,
        /* append_offset */ 0,
        /* is_inplace */ false,
        /* size_hint */ 0,
    )
    .unwrap();
    assert!(
        matches!(sparse_writer, Writer::Buffered(_)),
        "sparse mode must fall back to Writer::Buffered even with macos-gcd on"
    );

    let append_path = dir.path().join("gcd_append.bin");
    let append_file = fs::File::create(&append_path).unwrap();
    let mut append_buf = Vec::with_capacity(256 * 1024);
    let append_writer = make_writer(
        append_file,
        &mut append_buf,
        None,
        None,
        /* use_sparse */ false,
        /* append_offset */ 4096,
        /* is_inplace */ false,
        /* size_hint */ 0,
    )
    .unwrap();
    assert!(
        matches!(append_writer, Writer::Buffered(_)),
        "append mode must fall back to Writer::Buffered even with macos-gcd on"
    );
}

/// Verifies a full write-then-commit through [`Writer::MacosGcd`] produces
/// byte-for-byte the same on-disk file as the buffered writer, exercising the
/// real `write_chunk` -> `flush_and_sync` -> `finish` disk-commit lifecycle.
#[cfg(all(target_os = "macos", feature = "macos-gcd"))]
#[test]
fn macos_gcd_writer_matches_buffered_byte_for_byte() {
    let dir = tempfile::tempdir().unwrap();

    // Representative payload: several chunks spanning the direct-write
    // threshold so both the small-buffered and large-direct paths are hit on
    // the buffered side, and the same bytes flow through the GCD channel.
    let chunks: Vec<Vec<u8>> = vec![
        (0..1024u32).map(|i| (i % 251) as u8).collect(),
        (0..64 * 1024u32).map(|i| (i % 239) as u8).collect(),
        (0..37u32).map(|i| (i % 211) as u8).collect(),
        (0..256 * 1024u32).map(|i| (i % 193) as u8).collect(),
    ];

    let write_all = |mut w: Writer<'_>, path: &Path| {
        for c in &chunks {
            w.write_chunk(c).unwrap();
        }
        w.flush_and_sync(/* do_fsync */ true, path).unwrap();
        w.finish(/* do_fsync */ true, path).unwrap();
    };

    // Obtain a `Writer::Buffered` through `make_writer` by requesting sparse
    // mode, which always falls back to the buffered variant. The stored writer
    // carries no sparse state, so `write_chunk` writes the bytes verbatim.
    let buffered_path = dir.path().join("parity_buffered.bin");
    let buffered_file = fs::File::create(&buffered_path).unwrap();
    let mut buffered_buf = Vec::with_capacity(256 * 1024);
    let buffered_writer = make_writer(
        buffered_file,
        &mut buffered_buf,
        None,
        None,
        /* use_sparse */ true,
        /* append_offset */ 0,
        /* is_inplace */ false,
        /* size_hint */ 0,
    )
    .unwrap();
    assert!(matches!(buffered_writer, Writer::Buffered(_)));
    write_all(buffered_writer, &buffered_path);

    let gcd_path = dir.path().join("parity_gcd.bin");
    let gcd_file = fs::File::create(&gcd_path).unwrap();
    let gcd_writer = Writer::MacosGcd(fast_io::GcdWriter::from_file(gcd_file).unwrap());
    write_all(gcd_writer, &gcd_path);

    assert_eq!(
        fs::read(&buffered_path).unwrap(),
        fs::read(&gcd_path).unwrap(),
        "GCD writer output must be byte-identical to the buffered writer"
    );
}

/// Verifies consistent io_uring availability for RENAMEAT2 across calls.
#[test]
fn rename_io_uring_availability_consistent() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("avail_src.txt");
    let dst1 = dir.path().join("avail_dst1.txt");
    let dst2 = dir.path().join("avail_dst2.txt");
    fs::write(&src, b"data").unwrap();

    let first = fast_io::try_rename_via_io_uring(&src, &dst1).is_some();
    // If first call consumed the file, recreate it.
    if first {
        fs::write(&src, b"data").unwrap();
        let _ = fs::remove_file(&dst1);
    }
    let second = fast_io::try_rename_via_io_uring(&src, &dst2).is_some();
    assert_eq!(
        first, second,
        "io_uring RENAMEAT2 availability must be consistent"
    );
}

fn delay_updates_config(partial_mode: crate::disk_commit::PartialMode) -> DiskCommitConfig {
    DiskCommitConfig {
        delay_updates: true,
        partial_mode,
        ..DiskCommitConfig::default()
    }
}

/// Verifies a bare `--delay-updates` stages into `.~tmp~/<basename>` beside
/// the destination file, matching upstream `options.c:3052-3053`, which the
/// receiver applies when deriving its `PartialMode`.
#[test]
fn delay_updates_stages_into_implicit_tmp_dir() {
    let config = delay_updates_config(crate::disk_commit::PartialMode::PartialDir(PathBuf::from(
        crate::disk_commit::DELAY_UPDATES_PARTIAL_DIR,
    )));
    let staging = delay_updates_staging_path(&config, Path::new("/dest/subdir/file.txt"));
    assert_eq!(
        staging,
        Some(PathBuf::from("/dest/subdir/.~tmp~/file.txt")),
        "bare --delay-updates stages into the implicit .~tmp~"
    );
}

/// Verifies an operator-named relative `--partial-dir` is honoured instead of
/// the implicit `.~tmp~`. This is the case a hardcoded staging name silently
/// got wrong: upstream stages `--delay-updates` into whatever `--partial-dir`
/// names (options.c:3052-3053 only substitutes when none was given).
#[test]
fn delay_updates_honours_an_explicit_relative_partial_dir() {
    let config = delay_updates_config(crate::disk_commit::PartialMode::PartialDir(PathBuf::from(
        ".staging",
    )));
    let staging = delay_updates_staging_path(&config, Path::new("/dest/subdir/file.txt"));
    assert_eq!(
        staging,
        Some(PathBuf::from("/dest/subdir/.staging/file.txt")),
        "an explicit --partial-dir must override the implicit .~tmp~"
    );
}

/// Verifies an absolute `--partial-dir` is used as-is rather than being
/// re-anchored under the destination's parent, matching upstream
/// `util1.c partial_dir_fname`'s `*partial_dir != '/'` guard.
#[test]
fn delay_updates_uses_an_absolute_partial_dir_verbatim() {
    let config = delay_updates_config(crate::disk_commit::PartialMode::PartialDir(PathBuf::from(
        "/var/tmp/staging",
    )));
    let staging = delay_updates_staging_path(&config, Path::new("/dest/subdir/file.txt"));
    assert_eq!(
        staging,
        Some(PathBuf::from("/var/tmp/staging/file.txt")),
        "an absolute --partial-dir is not re-anchored under the destination"
    );
}

/// Verifies a config carrying no partial directory stages nothing, leaving the
/// caller on the ordinary rename-to-destination path.
#[test]
fn delay_updates_without_a_partial_dir_stages_nothing() {
    let config = delay_updates_config(crate::disk_commit::PartialMode::None);
    assert_eq!(
        delay_updates_staging_path(&config, Path::new("/dest/file.txt")),
        None
    );
}

/// Verifies `make_backup` returns the upstream-format backup notice with
/// destination-relative paths so the main thread can surface upstream's
/// `INFO_GTE(BACKUP, 1)` line during wire transfers.
///
/// upstream: backup.c:976 - `rprintf(FINFO, "backed up %s to %s\n",
/// fname, buf)` fires on the `success:` label for every backup written.
/// We propagate the notice via [`CommitResult::backup_notice`] because
/// the disk thread's `VerbosityConfig` is not seeded with the user's
/// `--info=backup` selection.
#[test]
fn make_backup_returns_destination_relative_notice() {
    use std::ffi::OsString;

    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("payload.bin");
    fs::write(&file_path, b"existing content").unwrap();

    let config = BackupConfig {
        dir_cache: Default::default(),
        dest_dir: dir.path().to_path_buf(),
        backup_dir: None,
        suffix: OsString::from("~"),
    };
    let notice = make_backup(
        &file_path,
        &config,
        DiskCommitConfig::default().backup_env(),
    )
    .expect("make_backup succeeds")
    .expect("notice produced when an existing file is backed up");

    let backup_path = file_path.with_extension("bin~");
    assert!(
        backup_path.exists(),
        "backup file must exist after the backup"
    );
    // upstream: backup.c:771-776 - the hard-link tier returns 2 and rsync.c:958
    // leaves `fname` alone; the temp->destination rename replaces it afterwards.
    assert!(
        file_path.exists(),
        "the hard-link tier must leave the original in place (upstream ok == 2)"
    );

    assert_eq!(notice.original, PathBuf::from("payload.bin"));
    assert_eq!(notice.backup, PathBuf::from("payload.bin~"));
}

/// The cross-device copy tier must carry the pre-image's TIMESTAMPS, not just
/// its bytes and mode.
///
/// This is the assertion that separates a faithful copy tier from a bare
/// content copy. The hard-link and rename tiers move the inode, so the clock
/// travels with it and nothing needs restoring; the copy tier builds a brand
/// new inode, and `fs::copy` stamps it with the CURRENT time. Upstream closes
/// exactly that gap on exactly that branch:
/// `set_file_attrs(buf, file, NULL, fname, ATTRS_ACCURATE_TIME)`
/// (`backup.c:963`), reached only from the `copy_file()` arm at `backup.c:943`.
///
/// mtime is the discriminator rather than ownership because a non-root test
/// process cannot chown, so an owner assertion would be untestable in CI while
/// the timestamp is settable by the file's owner.
///
/// The sibling `make_backup_cross_device_uses_copy_fallback` deliberately does
/// NOT assert this - it pins that the fallback runs at all. Both are needed:
/// without that one this cell could pass because no backup was attempted, and
/// without this one the tier could keep silently discarding the clock.
#[test]
fn cross_device_backup_carries_the_pre_image_timestamps() {
    use std::ffi::OsString;
    use std::fs::FileTimes;
    use std::time::{Duration, SystemTime};

    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("payload.bin");
    fs::write(&file_path, b"pre-transfer content").unwrap();

    // Backdate the pre-image well past any plausible test runtime, so "kept the
    // original clock" and "stamped with now" cannot be confused.
    let backdated = SystemTime::now() - Duration::from_hours(24);
    {
        let handle = fs::File::options().write(true).open(&file_path).unwrap();
        handle
            .set_times(FileTimes::new().set_modified(backdated))
            .unwrap();
    }
    let expected = fs::metadata(&file_path).unwrap().modified().unwrap();

    let config = BackupConfig {
        dir_cache: Default::default(),
        dest_dir: dir.path().to_path_buf(),
        backup_dir: None,
        suffix: OsString::from("~"),
    };

    // `-t`: without it upstream would not preserve times either, so the option
    // has to be on for the cell to be asking about the backup tier at all.
    let commit_config = DiskCommitConfig {
        metadata_opts: Some(::metadata::MetadataOptions::default().preserve_times(true)),
        ..DiskCommitConfig::default()
    };

    {
        let _force = ForceExdev::new();
        make_backup(&file_path, &config, commit_config.backup_env())
            .expect("cross-device backup must succeed via the copy fallback")
            .expect("notice produced when an existing file is backed up");
    }

    let backup_path = file_path.with_extension("bin~");
    let actual = fs::metadata(&backup_path).unwrap().modified().unwrap();

    // NON-VACUITY CONTROL, measured rather than assumed. Run the same fixture
    // shape through a BARE `fs::copy` and observe what this platform's copy
    // does on its own:
    //
    // - Linux copies bytes and permission bits only, so the timestamp is
    //   dropped and the assertion below is LETHAL - removing the
    //   `apply_copied_backup_metadata` call reddens this cell.
    // - macOS routes `fs::copy` through `fclonefileat`/`fcopyfile`, which clone
    //   the metadata too. MEASURED: with the apply removed, this cell still
    //   passes there, so on macOS it is a REVERSION GUARD, not a live
    //   discriminator, and the copy tier is accidentally correct for every
    //   attribute a non-root process can observe.
    // - Windows routes `fs::copy` through `CopyFileExW`, which copies the
    //   timestamps as well, so it is a REVERSION GUARD there for the same
    //   reason.
    //
    // The probe below pins that split rather than assuming it. It is asserted
    // in BOTH directions: a platform that STARTS preserving the timestamp has
    // gone vacuous here, and one that STOPS has changed a property this cell
    // relies on. Either way the list must be re-derived from a measurement,
    // never widened just to silence a red.
    let probe_src = dir.path().join("probe.bin");
    let probe_dst = dir.path().join("probe.copy");
    fs::write(&probe_src, b"probe").unwrap();
    {
        let handle = fs::File::options().write(true).open(&probe_src).unwrap();
        handle
            .set_times(FileTimes::new().set_modified(backdated))
            .unwrap();
    }
    let probe_expected = fs::metadata(&probe_src).unwrap().modified().unwrap();
    fs::copy(&probe_src, &probe_dst).unwrap();
    let bare_copy_keeps_mtime =
        fs::metadata(&probe_dst).unwrap().modified().unwrap() == probe_expected;
    assert_eq!(
        bare_copy_keeps_mtime,
        cfg!(any(target_os = "macos", windows)),
        "the platform's own mtime-on-copy behaviour is not what this cell was \
         calibrated against. macOS (fclonefileat/fcopyfile) and Windows \
         (CopyFileExW) carry the source timestamp through a bare fs::copy; \
         Linux carries bytes and permission bits only. The assertion below can \
         only discriminate the metadata apply from its absence where the copy \
         does NOT preserve mtime, so re-derive this list by measuring the new \
         platform rather than widening it to make this pass",
    );

    assert_eq!(
        actual, expected,
        "the cross-device backup must keep the pre-image's mtime - upstream \
         backup.c:963 set_file_attrs() on the copy branch. A bare fs::copy \
         stamps the duplicate with the current time, silently making the \
         backup look newer than the file it preserves",
    );
}

/// Verifies the network regular-file basis backup takes upstream's hard-link
/// tier and emits `make_backup: HLINK`, not `RENAME`.
///
/// `finish_transfer` calls `make_backup(fname, False)` (rsync.c:956), so
/// `link_or_rename` tries `do_link_at` before `do_rename_at` and reports HLINK
/// (backup.c:771-772). Inode identity cannot discriminate the two mechanisms -
/// a same-filesystem rename and a hard link both leave the pre-image inode at
/// the backup name - so the trace text is the assertion.
#[test]
fn make_backup_regular_file_traces_hlink() {
    use logging::{DebugFlag, DiagnosticEvent, VerbosityConfig, drain_events, init};
    use std::ffi::OsString;

    let mut verbosity = VerbosityConfig::default();
    verbosity.debug.backup = 1;
    init(verbosity);
    let _ = drain_events();

    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("payload.bin");
    fs::write(&file_path, b"pre-image").unwrap();

    let config = BackupConfig {
        dir_cache: Default::default(),
        dest_dir: dir.path().to_path_buf(),
        backup_dir: None,
        suffix: OsString::from("~"),
    };
    make_backup(
        &file_path,
        &config,
        DiskCommitConfig::default().backup_env(),
    )
    .expect("make_backup succeeds")
    .expect("notice produced when an existing file is backed up");

    let traces: Vec<String> = drain_events()
        .into_iter()
        .filter_map(|event| match event {
            DiagnosticEvent::Debug {
                flag: DebugFlag::Backup,
                message,
                ..
            } => Some(message),
            _ => None,
        })
        .collect();
    assert!(
        traces.contains(&format!(
            "make_backup: HLINK {} successful.",
            file_path.display()
        )),
        "regular-file basis backup must trace HLINK, got {traces:?}"
    );
}

/// Verifies `make_backup` succeeds when the backup path is on a different
/// filesystem than the destination: the bare rename fails cross-device
/// (`EXDEV`) and upstream's copy tier moves the pre-image by copying its bytes
/// to the backup and unlinking the original.
///
/// Before the copy fallback existed, `make_backup` did a bare rename with no
/// `EXDEV` handling, so a `--backup-dir` on another mount propagated the error
/// and failed the commit. The cross-device condition is injected at the rename
/// boundary via [`ForceExdev`] so the test is deterministic on a single-
/// filesystem CI runner. If the copy tier were removed the rename error would
/// surface and this test would fail.
///
/// upstream: backup.c:980 make_backup() - `copy_file()` + unlink when
/// `do_rename_at` cannot cross the mount.
#[test]
fn make_backup_cross_device_uses_copy_fallback() {
    use std::ffi::OsString;

    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("payload.bin");
    fs::write(&file_path, b"pre-transfer content").unwrap();

    let config = BackupConfig {
        dir_cache: Default::default(),
        dest_dir: dir.path().to_path_buf(),
        backup_dir: None,
        suffix: OsString::from("~"),
    };

    let notice = {
        let _force = ForceExdev::new();
        make_backup(
            &file_path,
            &config,
            DiskCommitConfig::default().backup_env(),
        )
        .expect("cross-device backup must succeed via the copy fallback")
        .expect("notice produced when an existing file is backed up")
    };

    let backup_path = file_path.with_extension("bin~");
    assert!(
        backup_path.exists(),
        "backup must exist after the copy fallback"
    );
    assert!(
        !file_path.exists(),
        "original must be unlinked once the copy completes"
    );
    assert_eq!(
        fs::read(&backup_path).unwrap(),
        b"pre-transfer content",
        "backup must hold the original pre-transfer bytes"
    );

    assert_eq!(notice.original, PathBuf::from("payload.bin"));
    assert_eq!(notice.backup, PathBuf::from("payload.bin~"));
}

/// Verifies `make_backup` is a no-op (and returns `None`) when the file
/// does not exist, mirroring upstream `backup.c:make_backup()` which
/// short-circuits when `stat(fname, &st) != 0`.
#[test]
fn make_backup_missing_file_is_noop() {
    use std::ffi::OsString;

    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("absent.bin");

    let config = BackupConfig {
        dir_cache: Default::default(),
        dest_dir: dir.path().to_path_buf(),
        backup_dir: None,
        suffix: OsString::from("~"),
    };
    let notice = make_backup(
        &file_path,
        &config,
        DiskCommitConfig::default().backup_env(),
    )
    .expect("make_backup succeeds");
    assert!(notice.is_none(), "no notice when nothing was backed up");
}

/// Verifies the network `--backup-dir` path materialises each new backup
/// subdirectory with the corresponding destination directory's attributes,
/// not the umask default.
///
/// Before this wiring the network receiver used a bare `create_dir_all`,
/// skipping the attribute inheritance the local path performs. upstream:
/// backup.c:426-460 `copy_valid_path` re-`x_stat`s the source-tree dir and
/// runs `set_file_attrs` on each freshly created backup subdirectory, so
/// `/bak/sub` mirrors the mode of the destination `sub/` it is displacing.
#[cfg(unix)]
#[test]
fn make_backup_backup_dir_subdir_inherits_source_mode() {
    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let dest_dir = dir.path().join("dst");
    let sub = dest_dir.join("sub");
    fs::create_dir_all(&sub).unwrap();
    // The corresponding destination directory carries a restrictive 0700; the
    // backup subdirectory must inherit *this* mode, proving it is copied from
    // the destination tree rather than left at the umask default.
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o700)).unwrap();

    let file_path = sub.join("payload.bin");
    fs::write(&file_path, b"pre-image").unwrap();

    let backup_dir = dir.path().join("bak");
    let config = BackupConfig {
        dir_cache: Default::default(),
        dest_dir,
        backup_dir: Some(backup_dir.clone()),
        // upstream: options.c:2756-2757 - the default suffix is empty when a
        // backup directory is set.
        suffix: OsString::new(),
    };
    let disk_config = DiskCommitConfig {
        metadata_opts: Some(
            ::metadata::MetadataOptions::new()
                .preserve_permissions(true)
                .preserve_times(true),
        ),
        ..DiskCommitConfig::default()
    };

    make_backup(&file_path, &config, disk_config.backup_env())
        .expect("make_backup succeeds")
        .expect("notice produced for the backed-up file");

    let backup_sub = backup_dir.join("sub");
    assert!(backup_sub.is_dir(), "backup subdirectory must be created");
    let mode = fs::metadata(&backup_sub).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode, 0o700,
        "backup subdir must inherit the destination dir's 0700, got {mode:o}"
    );
    assert!(
        backup_sub.join("payload.bin").exists(),
        "backup file must be placed under the inherited subdirectory"
    );
}

/// Verifies the network `--backup-dir` path removes a non-directory obstruction
/// (a pre-existing file) sitting where a backup subdirectory must go, then
/// recreates it as a directory - rather than failing with `NotADirectory`.
///
/// upstream: backup.c:329-348 `validate_backup_dir` deletes a non-directory in
/// the way (`delete_item(...DEL_FOR_BACKUP|DEL_RECURSE)`) so the element can be
/// recreated as a directory by `copy_valid_path`.
#[cfg(unix)]
#[test]
fn make_backup_backup_dir_clears_nondir_obstruction() {
    use std::ffi::OsString;

    let dir = tempfile::tempdir().unwrap();
    let dest_dir = dir.path().join("dst");
    let sub = dest_dir.join("sub");
    fs::create_dir_all(&sub).unwrap();
    let file_path = sub.join("payload.bin");
    fs::write(&file_path, b"pre-image").unwrap();

    let backup_dir = dir.path().join("bak");
    fs::create_dir_all(&backup_dir).unwrap();
    // A stale FILE sits exactly where the `sub/` backup directory must go.
    let obstruction = backup_dir.join("sub");
    fs::write(&obstruction, b"stale file").unwrap();

    let config = BackupConfig {
        dir_cache: Default::default(),
        dest_dir,
        backup_dir: Some(backup_dir),
        suffix: OsString::new(),
    };
    let disk_config = DiskCommitConfig {
        metadata_opts: Some(::metadata::MetadataOptions::new().preserve_permissions(true)),
        ..DiskCommitConfig::default()
    };

    make_backup(&file_path, &config, disk_config.backup_env())
        .expect("make_backup must succeed after clearing the obstruction")
        .expect("notice produced for the backed-up file");

    assert!(
        obstruction.is_dir(),
        "the obstructing file must be replaced by a directory"
    );
    assert!(
        obstruction.join("payload.bin").exists(),
        "backup file must land inside the recreated directory"
    );
}

/// Another program can remove a backup directory between two files. The next
/// replaced file still gets its backup: the directory is looked at for every
/// backup and made again.
///
/// upstream: rsync 3.5.3 backup.c `copy_valid_path()`.
#[test]
fn make_backup_makes_a_removed_backup_subdir_again() {
    let dir = tempfile::tempdir().unwrap();
    let dest_dir = dir.path().join("dst");
    fs::create_dir_all(dest_dir.join("d")).unwrap();
    let backup_dir = dir.path().join("bak");
    let config = BackupConfig {
        dir_cache: Default::default(),
        dest_dir: dest_dir.clone(),
        backup_dir: Some(backup_dir.clone()),
        suffix: std::ffi::OsString::new(),
    };
    let disk_config = DiskCommitConfig::default();
    let back_up = |name: &str| {
        let file_path = dest_dir.join("d").join(name);
        fs::write(&file_path, name).unwrap();
        make_backup(&file_path, &config, disk_config.backup_env())
    };

    back_up("a").expect("the first backup makes bak/d");
    fs::rename(backup_dir.join("d"), dir.path().join("moved")).unwrap();
    back_up("x").expect("the second backup makes bak/d again");

    assert_eq!(fs::read(backup_dir.join("d/x")).unwrap(), b"x");
}

/// With `--backup-dir` and a suffix, `bak/a.d` can be the backup of `a` and the
/// directory for the backups of `a.d/x`. Removing either loses a backup, so the
/// file is refused, the run ends (exit 11) and all three files stay.
///
/// upstream: rsync 3.5.3 backup.c `backup_suffix_collision()`; rsync.c
/// `finish_transfer()` - `if (!ok) exit_cleanup(RERR_FILEIO)`.
#[test]
fn make_backup_refuses_a_name_that_is_directory_and_suffixed_backup() {
    use crate::temp_guard::{CommitDisposition, CommitOp, commit_op_failure};

    for (replaced, older) in [("a", "a.d/x.d"), ("a.d/x", "a.d")] {
        let dir = tempfile::tempdir().unwrap();
        let (dest_dir, backup_dir) = (dir.path().join("dst"), dir.path().join("bak"));
        for file in [dest_dir.join(replaced), backup_dir.join(older)] {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, b"data").unwrap();
        }
        let config = BackupConfig {
            dir_cache: Default::default(),
            dest_dir: dest_dir.clone(),
            backup_dir: Some(backup_dir.clone()),
            suffix: ".d".into(),
        };

        let error = make_backup(
            &dest_dir.join(replaced),
            &config,
            DiskCommitConfig::default().backup_env(),
        )
        .expect_err("bak/a.d is taken");

        assert_eq!(
            commit_op_failure(&error),
            Some((CommitOp::BackupCollision, backup_dir.join("a.d").as_path()))
        );
        assert!(matches!(
            CommitDisposition::of(&error),
            CommitDisposition::Abort(_)
        ));
        assert_eq!(fs::read(backup_dir.join(older)).unwrap(), b"data");
        assert_eq!(fs::read(dest_dir.join(replaced)).unwrap(), b"data");
    }
}

/// Verifies `make_backup_copy` (the `--inplace --backup` path) DUPLICATES the
/// original to the backup and LEAVES the original in place, unlike `make_backup`
/// which renames it away. Preserving the original is the whole point: under
/// `--inplace` that file is the destination inode about to be rewritten in
/// place, so it must survive the backup step.
///
/// upstream: generator.c:2298 - `copy_file(fname, backupptr, ...)` copies the
/// pre-image aside while the destination stays put for the inplace rewrite.
#[test]
fn make_backup_copy_duplicates_and_keeps_original() {
    use std::ffi::OsString;

    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("payload.bin");
    fs::write(&file_path, b"original bytes").unwrap();

    let config = BackupConfig {
        dir_cache: Default::default(),
        dest_dir: dir.path().to_path_buf(),
        backup_dir: None,
        suffix: OsString::from("~"),
    };
    let (returned_backup_path, notice) = make_backup_copy(
        &file_path,
        &config,
        DiskCommitConfig::default().backup_env(),
    )
    .expect("make_backup_copy succeeds")
    .expect("notice produced when an existing file is copied");

    let backup_path = file_path.with_extension("bin~");
    assert_eq!(
        returned_backup_path, backup_path,
        "the returned absolute backup path names the copy (the delta path \
         selects it as the basis)"
    );
    assert!(backup_path.exists(), "backup copy must exist");
    assert!(
        file_path.exists(),
        "original must REMAIN in place for the inplace rewrite (copy, not rename)"
    );
    assert_eq!(
        fs::read(&backup_path).unwrap(),
        b"original bytes",
        "backup must hold the original pre-transfer bytes"
    );
    assert_eq!(
        fs::read(&file_path).unwrap(),
        b"original bytes",
        "original content is untouched by the copy step"
    );

    assert_eq!(notice.original, PathBuf::from("payload.bin"));
    assert_eq!(notice.backup, PathBuf::from("payload.bin~"));
}

/// Verifies `make_backup_copy` no-ops (returns `None`, writes nothing) when the
/// destination does not yet exist, mirroring upstream's `x_lstat` guard: a
/// first-time inplace create has no pre-image to preserve.
#[test]
fn make_backup_copy_missing_file_is_noop() {
    use std::ffi::OsString;

    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("absent.bin");

    let config = BackupConfig {
        dir_cache: Default::default(),
        dest_dir: dir.path().to_path_buf(),
        backup_dir: None,
        suffix: OsString::from("~"),
    };
    let notice = make_backup_copy(
        &file_path,
        &config,
        DiskCommitConfig::default().backup_env(),
    )
    .expect("make_backup_copy succeeds");
    assert!(notice.is_none(), "no notice when nothing was backed up");
    assert!(
        !file_path.with_extension("bin~").exists(),
        "no backup file created when the destination is absent"
    );
}

/// #507 (TOCTOU regression): the dirfd anchor on the commit rename refuses to
/// land the final file through a destination parent that was swapped for a
/// symlink pointing outside the tree.
///
/// Proven deterministically by program order (no threads, no sleeps): the
/// `DirSandbox` opens the destination root's dirfd before the swap, so a later
/// symlink swap on the `dest_dir` path cannot redirect the anchored
/// `renameat`. The out-of-tree location must stay empty; the final file must
/// land in the real (now-moved-aside) destination directory, never through the
/// symlink. WHY it matters: without the anchor, `fs::rename(temp, dest/name)`
/// would follow the swapped symlink and write the received file outside the
/// destination tree.
#[cfg(unix)]
#[test]
fn commit_rename_refuses_parent_symlink_escape() {
    use std::sync::Arc;

    let tmp = tempfile::tempdir().expect("tempdir");
    let staging = std::fs::canonicalize(tmp.path()).expect("canon");

    // Destination root holds the temp file and the final name.
    let dest_dir = staging.join("dest");
    fs::create_dir(&dest_dir).unwrap();
    let temp_path = dest_dir.join(".tmp.payload");
    fs::write(&temp_path, b"received content").unwrap();
    let final_path = dest_dir.join("payload.bin");

    // Out-of-tree location a redirected rename would land the file in. Must
    // stay empty.
    let outside = staging.join("outside");
    fs::create_dir(&outside).unwrap();
    let dest_aside = staging.join("dest.aside");

    // Open the sandbox at the real dest root BEFORE any swap; the dirfd pins
    // the real inode.
    let sandbox = Arc::new(fast_io::DirSandbox::open_root(&dest_dir).expect("open sandbox"));
    let config = DiskCommitConfig {
        sandbox: Some(sandbox),
        dest_dir: Some(dest_dir.clone()),
        ..DiskCommitConfig::default()
    };

    // Move the real dest aside and plant a symlink at the original path
    // pointing at `outside`. Any path-based resolver now routes
    // `dest/payload.bin` to `outside/payload.bin`; the anchored renameat is
    // immune because its dirfd still names the moved-aside real directory.
    fs::rename(&dest_dir, &dest_aside).expect("move dest aside");
    std::os::unix::fs::symlink(&outside, &dest_dir).expect("plant dest symlink");

    // Pass the ORIGINAL path strings (temp_path, final_path), exactly as
    // production does: the receiver holds `dest_dir/<leaf>` paths that predate
    // the swap. The gate resolves both leaves against the pinned dirfd, so the
    // stale path strings do not follow the symlink.
    let was_copy = rename_config_sandboxed(&config, &temp_path, &final_path)
        .expect("anchored commit rename succeeds");
    assert!(!was_copy, "same-parent rename is never a cross-device copy");

    // The out-of-tree location must be empty: the anchor refused the redirect.
    assert!(
        !outside.join("payload.bin").exists(),
        "final file must not land outside the tree through the swapped symlink",
    );
    // The final file landed in the real (moved-aside) destination directory.
    assert!(
        dest_aside.join("payload.bin").exists(),
        "anchored rename must place the final file inside the real destination",
    );
    assert_eq!(
        fs::read(dest_aside.join("payload.bin")).unwrap(),
        b"received content",
    );
}

/// CVE-2026-29518 secondary residual: the pipelined disk-commit rename must
/// anchor a file committed into a destination *subdirectory*, not just a file
/// directly under the sandbox root. Before the fix the subdir case fell through
/// to a path-based `std::fs::rename`, letting a swapped interior directory
/// redirect the committed file out of the module on a privileged daemon.
///
/// Staging (deterministic, program order - no threads): the temp source is
/// planted inside the out-of-tree location and the interior directory `sub`
/// under the pinned root is a symlink to that location, modelling an attacker
/// who swapped `dest/sub` for a symlink between temp-create and commit. A
/// path-based `rename(dest/sub/.tmp, dest/sub/payload.bin)` would resolve both
/// through the symlink and land the file in `outside/payload.bin` (the escape).
/// The `openat2(RESOLVE_BENEATH)` parent anchor instead refuses to open `sub`
/// (its symlink target escapes beneath the root), so the rename fails safe and
/// nothing lands outside the module.
///
/// upstream: `syscall.c:1518` `do_rename_at()` opens each slashed path's parent
/// via `secure_relative_open()` before `renameat()`.
///
/// Linux + openat2 only, by test scope rather than by capability: off Linux the
/// anchor now resolves through `DirSandbox::open_subdir_confined`, the portable
/// port of upstream's `ds_descend()`, so the refusal this pins is available
/// there too (reported with `ELOOP` instead of `EXDEV`). Extending the cell to
/// macOS/BSD is a coverage gap, not a capability gap - it needs its own run on
/// those targets before the `cfg` comes off.
#[cfg(target_os = "linux")]
#[test]
fn commit_rename_subdir_refuses_interior_symlink_escape() {
    use std::sync::Arc;

    if !fast_io::openat2_supported() {
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let staging = std::fs::canonicalize(tmp.path()).expect("canon");

    // Pinned destination root (sandbox anchor) with a real interior subdir.
    let dest_dir = staging.join("dest");
    fs::create_dir(&dest_dir).unwrap();

    // Out-of-tree location the escape would target; the temp source lives here
    // so a symlink-followed rename would find a valid source and succeed.
    let outside = staging.join("outside");
    fs::create_dir(&outside).unwrap();
    let temp_path = dest_dir.join("sub").join(".tmp.payload");
    let final_path = dest_dir.join("sub").join("payload.bin");
    fs::write(outside.join(".tmp.payload"), b"received content").unwrap();

    // Open the sandbox at the real dest root BEFORE the swap; the dirfd pins the
    // real root inode.
    let sandbox = Arc::new(fast_io::DirSandbox::open_root(&dest_dir).expect("open sandbox"));
    let config = DiskCommitConfig {
        sandbox: Some(sandbox),
        dest_dir: Some(dest_dir.clone()),
        ..DiskCommitConfig::default()
    };

    // Plant the interior directory as a symlink escaping beneath the root. A
    // path-based resolver routes `dest/sub/...` to `outside/...`.
    std::os::unix::fs::symlink(&outside, dest_dir.join("sub")).expect("plant sub symlink");

    // The anchored rename must refuse: opening `sub` under RESOLVE_BENEATH sees
    // a symlink whose target escapes the root and fails (EXDEV), so the commit
    // cannot follow the swap.
    let result = rename_config_sandboxed(&config, &temp_path, &final_path);
    assert!(
        result.is_err(),
        "anchored subdir rename must fail rather than follow the interior symlink swap",
    );

    // The escape must not have happened: no committed file outside the module,
    // and the temp source is left untouched.
    assert!(
        !outside.join("payload.bin").exists(),
        "committed file must not land outside the module through the swapped interior dir",
    );
    assert!(
        outside.join(".tmp.payload").exists(),
        "temp source is left in place when the anchored rename refuses",
    );
}

/// Fallback parity: with no sandbox attached, `rename_config_sandboxed` uses
/// the path-based [`rename_with_io_uring_fallback`], moving the temp file to
/// its final destination exactly as before. Proves the sandbox wiring never
/// regresses a working rename on the common (no-sandbox) path.
#[cfg(unix)]
#[test]
fn commit_rename_without_sandbox_uses_path_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let temp_path = dir.path().join(".tmp.payload");
    let final_path = dir.path().join("payload.bin");
    fs::write(&temp_path, b"fallback content").unwrap();

    let config = DiskCommitConfig::default();
    assert!(config.sandbox.is_none());

    let was_copy = rename_config_sandboxed(&config, &temp_path, &final_path)
        .expect("path-based rename succeeds");
    assert!(!was_copy);
    assert!(!temp_path.exists(), "temp file renamed away");
    assert!(final_path.exists());
    assert_eq!(fs::read(&final_path).unwrap(), b"fallback content");
}

/// Builds a minimal [`BeginMessage`] carrying only the fields
/// `truncate_for_whole_file_sparse` inspects (`append_offset`).
fn begin_with_append_offset(path: &Path, append_offset: u64) -> BeginMessage {
    BeginMessage {
        file_path: path.to_path_buf(),
        target_size: 0,
        file_entry_index: 0,
        checksum_verifier: None,
        is_device_target: false,
        is_inplace: true,
        one_inplace_target: None,
        append_offset,
        xattr_list: None,
        xattr_basis: None,
        dest_mode_basis: None,
        file_entry: None,
        log_name: None,
    }
}

/// A coalesced whole-file rewrite of an existing in-place destination must start
/// the file empty so the sparse writer *seeks* over interior zero runs instead
/// of issuing a `PUNCH_HOLE` syscall per run into the soon-to-be-discarded basis
/// extent. Observable proof (no syscall counting): the destination is physically
/// truncated to zero and the returned `preallocated_len` is 0, which is what
/// drives the sparse writer down the seek path. upstream: receiver.c:receive_data
/// `do_ftruncate(fd, 0); preallocated_len = 0`.
#[test]
fn truncate_for_whole_file_sparse_zeroes_existing_inplace_destination() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("inplace_basis.bin");
    fs::write(&path, vec![0xAB_u8; 4096]).unwrap();
    let file = fs::OpenOptions::new().write(true).open(&path).unwrap();

    // basis_preallocated_len == 4096: the pre-existing in-place basis length that
    // maybe_preallocate would hand a sparse+inplace whole-file write.
    let preallocated_len =
        truncate_for_whole_file_sparse(&file, &begin_with_append_offset(&path, 0), 4096);

    assert_eq!(
        preallocated_len, 0,
        "whole-file inplace sparse rewrite must seek over zero runs, so preallocated_len drops to 0"
    );
    assert_eq!(
        file.metadata().unwrap().len(),
        0,
        "destination must be truncated to zero before the whole-file rewrite"
    );
}

/// Append mode must never truncate: the existing prefix is exactly what the tail
/// is appended to. Upstream forbids `--append` with `--whole-file`
/// (options.c:2880), so the `do_ftruncate(fd, 0)` branch is unreachable there;
/// this guards against it explicitly by keeping the basis length (stale interior
/// zero runs are punched, never seeked, when the prefix is retained).
#[test]
fn truncate_for_whole_file_sparse_preserves_append_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("append_basis.bin");
    fs::write(&path, vec![0xCD_u8; 4096]).unwrap();
    let file = fs::OpenOptions::new().write(true).open(&path).unwrap();

    let preallocated_len =
        truncate_for_whole_file_sparse(&file, &begin_with_append_offset(&path, 1024), 4096);

    assert_eq!(
        preallocated_len, 4096,
        "append mode keeps the basis length so stale zero runs are punched, not seeked"
    );
    assert_eq!(
        file.metadata().unwrap().len(),
        4096,
        "append prefix must be preserved, never truncated"
    );
}

/// A fresh temp/direct target, or any non-sparse / non-inplace write, reaches
/// this helper with `preallocated_len == 0` (maybe_preallocate returns 0 for all
/// of those): there is nothing to truncate and the value passes through unchanged
/// so the seek-vs-punch decision is untouched on paths the optimization does not
/// apply to.
#[test]
fn truncate_for_whole_file_sparse_noop_when_no_basis() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fresh.bin");
    let file = fs::File::create(&path).unwrap();

    let preallocated_len =
        truncate_for_whole_file_sparse(&file, &begin_with_append_offset(&path, 0), 0);

    assert_eq!(preallocated_len, 0);
    assert_eq!(file.metadata().unwrap().len(), 0);
}

/// Builds the `--backup-dir` fixture the metadata-option cells share and
/// returns `(tempdir, dest_dir, backup_dir, file_path, inherited_mode)`.
///
/// `inherited_mode` is picked so a plainly-created directory under the current
/// umask can NEVER carry it: the mode a bare `mkdir` produces is measured
/// first, and the destination subdirectory is given a different one. Without
/// that step a umask of 077 would make "the backup subdir did not inherit
/// 0700" true by coincidence and the cell inert.
#[cfg(unix)]
fn backup_dir_mode_fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf, u32) {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().expect("tempdir");
    let probe = dir.path().join("umask_probe");
    fs::create_dir(&probe).expect("create probe dir");
    let plain_mode = fs::metadata(&probe)
        .expect("stat probe")
        .permissions()
        .mode()
        & 0o777;
    let inherited_mode = if plain_mode == 0o700 { 0o711 } else { 0o700 };

    let dest_dir = dir.path().join("dst");
    let sub = dest_dir.join("sub");
    fs::create_dir_all(&sub).expect("create dst/sub");
    let file_path = sub.join("payload.bin");
    fs::write(&file_path, b"pre-image").expect("write pre-image");
    fs::set_permissions(&sub, fs::Permissions::from_mode(inherited_mode)).expect("chmod dst/sub");

    let backup_dir = dir.path().join("bak");
    (dir, dest_dir, backup_dir, file_path, inherited_mode)
}

#[cfg(unix)]
fn dir_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    fs::metadata(path).expect("stat").permissions().mode() & 0o777
}

/// The `metadata_opts` the commit configuration carries must reach the
/// `--backup-dir` attribute copy rather than being replaced by a default.
///
/// `create_backup_path_parents` does
/// `env.metadata_opts.cloned().unwrap_or_default()`, and
/// `MetadataOptions::default()` preserves times - so
/// [`make_backup_backup_dir_subdir_inherits_source_mode`] passes identically
/// whether the field is threaded or dropped: the default agrees with it. This
/// cell asks for `preserve_times(false)`, which no default can supply, so the
/// freshly created backup subdirectory must keep its wall-clock mtime instead
/// of the destination directory's seeded one.
///
/// The permission leg cannot discriminate here: upstream's backup.c:459
/// `set_file_attrs(backup_dir_buf, file, NULL, NULL, 0)` chmods the backup
/// subdirectory to the destination directory's mode VERBATIM regardless of
/// `--perms` (no `dest_mode()` collapse sits on the backup path - measured
/// against rsync 3.5.0: dest dir 0700, `-r` without `-p` -> backup dir 0700),
/// so that verbatim copy is pinned alongside.
///
/// The two cells are each other's companions: this one proves the caller's
/// options are consulted, that one proves the attribute copy runs at all.
#[cfg(unix)]
#[test]
fn make_backup_backup_dir_parent_honours_the_supplied_metadata_options() {
    use std::ffi::OsString;

    let (_dir, dest_dir, backup_dir, file_path, inherited_mode) = backup_dir_mode_fixture();

    // Seed a recognisable old mtime on the destination subdirectory; a dropped
    // metadata_opts (default: preserve_times on) would copy it to the backup
    // subdirectory.
    let seeded = filetime::FileTime::from_unix_time(1_000_000_000, 0);
    test_support::file_times::set_file_mtime(dest_dir.join("sub"), seeded)
        .expect("seed dest sub mtime");

    let config = BackupConfig {
        dir_cache: Default::default(),
        dest_dir,
        backup_dir: Some(backup_dir.clone()),
        suffix: OsString::new(),
    };
    let disk_config = DiskCommitConfig {
        metadata_opts: Some(
            ::metadata::MetadataOptions::new()
                .preserve_permissions(false)
                .preserve_times(false),
        ),
        ..DiskCommitConfig::default()
    };

    make_backup(&file_path, &config, disk_config.backup_env())
        .expect("make_backup succeeds")
        .expect("notice produced for the backed-up file");

    let backup_sub = backup_dir.join("sub");
    assert!(backup_sub.is_dir(), "backup subdirectory must be created");
    assert!(
        backup_sub.join("payload.bin").exists(),
        "the fixture must actually place a backup under the new subdirectory"
    );
    let backup_mtime =
        test_support::file_times::mtime_of(&fs::metadata(&backup_sub).expect("stat backup sub"));
    assert_ne!(
        backup_mtime, seeded,
        "preserve_times(false) must reach the backup-dir attribute copy; a \
         dropped metadata_opts falls back to a default that DOES preserve times"
    );
    // upstream: backup.c:459 - the mode is copied verbatim even without -p.
    let mode = dir_mode(&backup_sub);
    assert_eq!(
        mode, inherited_mode,
        "the backup subdirectory must inherit the destination directory's \
         permission bits verbatim, --perms or not (backup.c:459)"
    );
}

/// Fixture for the `--backup` destination-anchor pins: a destination root whose
/// PATH was swapped for a symlink to an out-of-tree directory *after* the
/// receiver's [`fast_io::DirSandbox`] pinned its dirfd.
///
/// Deterministic by program order - no threads, no sleeps. `open_root` captures
/// the real inode first; the swap happens afterwards, leaving exactly the state
/// an attacker who flips `dest` between the sandbox open and the backup would
/// produce. Every path handed to the ladder afterwards is the pre-swap
/// `dest/<leaf>` string, which is what the receiver actually holds.
///
/// The two wirings are then distinguishable by PLACEMENT: an `*at()` call
/// anchored on `sandbox.current_dirfd()` lands in `pinned`, while any
/// path-based resolution of the same string lands in `outside`. The ownership
/// walk in the fallback follows the swapped symlink by design - it is owned by
/// our own euid (`syscall.c:477-479`) - which is why the dirfd anchor, not the
/// walk, is what keeps the backup inside the tree here.
#[cfg(unix)]
struct SwappedDestRoot {
    _temp: tempfile::TempDir,
    /// The destination root string the ladder is given; now a symlink.
    dest_dir: PathBuf,
    /// The real directory the sandbox dirfd pins.
    pinned: PathBuf,
    /// Out-of-tree directory the swapped path resolves to.
    outside: PathBuf,
    sandbox: std::sync::Arc<fast_io::DirSandbox>,
}

#[cfg(unix)]
fn swapped_dest_root() -> SwappedDestRoot {
    let temp = tempfile::tempdir().expect("tempdir");
    let staging = fs::canonicalize(temp.path()).expect("canon");
    let dest_dir = staging.join("dest");
    let pinned = staging.join("dest.pinned");
    let outside = staging.join("outside");
    fs::create_dir(&dest_dir).expect("create dest");
    fs::create_dir(&outside).expect("create outside");

    let sandbox = std::sync::Arc::new(fast_io::DirSandbox::open_root(&dest_dir).expect("sandbox"));

    fs::rename(&dest_dir, &pinned).expect("move the real dest aside");
    std::os::unix::fs::symlink(&outside, &dest_dir).expect("plant the dest symlink");

    SwappedDestRoot {
        _temp: temp,
        dest_dir,
        pinned,
        outside,
        sandbox,
    }
}

/// The [`BackupEnv`](super::super::config::BackupEnv) sandbox/`dest_dir` pair
/// must reach the hard-link tier: the backup's NEW endpoint is resolved against
/// the pinned dirfd, so a destination root swapped for a symlink cannot carry
/// the pre-image out of the tree.
///
/// upstream: `backup.c:980-993` `make_backup()` raises `operator_path_resolve`
/// around the whole ladder, and `link_or_rename()` (`backup.c:770`) runs
/// `do_link_at()` FIRST - so confining only the rename would leave the escape
/// wide open on every platform where the link succeeds. oc's SEC-1.h equivalent
/// is `linkat_via_sandbox_or_fallback`, reached only when `env.sandbox` and
/// `env.dest_dir` are both threaded through.
///
/// Observable difference, not a call count: with the anchor the backup file is
/// at `pinned/payload.bin~`; without it, at `outside/payload.bin~`. See
/// [`make_backup_without_the_destination_anchor_follows_the_root_swap`] for the
/// non-vacuity companion that runs the same fixture unanchored.
#[cfg(unix)]
#[test]
fn make_backup_hardlink_tier_anchors_the_backup_on_the_pinned_destination() {
    use std::ffi::OsString;

    let fx = swapped_dest_root();
    fs::write(fx.pinned.join("payload.bin"), b"pre-transfer bytes").unwrap();
    // The decoy the link source would reach through the swap by path.
    fs::write(fx.outside.join("payload.bin"), b"decoy outside the tree").unwrap();

    let config = DiskCommitConfig {
        sandbox: Some(fx.sandbox.clone()),
        dest_dir: Some(fx.dest_dir.clone()),
        ..DiskCommitConfig::default()
    };
    let backup_config = BackupConfig {
        dir_cache: Default::default(),
        dest_dir: fx.dest_dir.clone(),
        backup_dir: None,
        suffix: OsString::from("~"),
    };

    let notice = make_backup(
        &fx.dest_dir.join("payload.bin"),
        &backup_config,
        config.backup_env(),
    )
    .expect("anchored backup succeeds")
    .expect("notice produced for the backed-up file");

    assert!(
        !fx.outside.join("payload.bin~").exists(),
        "the backup must not be placed out of tree through the swapped destination root"
    );
    assert!(
        fx.pinned.join("payload.bin~").exists(),
        "the anchored link must place the backup inside the pinned destination"
    );
    assert_eq!(
        fs::read(fx.pinned.join("payload.bin~")).unwrap(),
        b"pre-transfer bytes",
        "the backup must carry the destination's pre-transfer bytes verbatim"
    );
    assert_eq!(notice.backup, PathBuf::from("payload.bin~"));
}

/// upstream: backup.c:767 - the existence and regular-file probes are
/// `x_lstat` beneath the destination. With the pre-image only in the pinned
/// tree, a path probe through the swapped root would see nothing and skip the
/// backup, and a path `is_regular` would drop the hard-link tier so the
/// rename tier moved the destination away.
#[cfg(unix)]
#[test]
fn make_backup_probes_the_pinned_destination_not_the_swapped_path() {
    use std::ffi::OsString;

    let fx = swapped_dest_root();
    fs::write(fx.pinned.join("payload.bin"), b"pre-transfer bytes").unwrap();

    let config = DiskCommitConfig {
        sandbox: Some(fx.sandbox.clone()),
        dest_dir: Some(fx.dest_dir.clone()),
        ..DiskCommitConfig::default()
    };
    let backup_config = BackupConfig {
        dir_cache: Default::default(),
        dest_dir: fx.dest_dir.clone(),
        backup_dir: None,
        suffix: OsString::from("~"),
    };

    let notice = make_backup(
        &fx.dest_dir.join("payload.bin"),
        &backup_config,
        config.backup_env(),
    )
    .expect("anchored backup succeeds");

    assert!(notice.is_some(), "the pinned pre-image must be backed up");
    assert_eq!(
        fs::read(fx.pinned.join("payload.bin~")).unwrap(),
        b"pre-transfer bytes"
    );
    assert!(
        fx.pinned.join("payload.bin").exists(),
        "a regular pre-image takes the hard-link tier, which leaves it in place"
    );
}

/// Non-vacuity companion for
/// [`make_backup_hardlink_tier_anchors_the_backup_on_the_pinned_destination`]:
/// the SAME fixture with `env.sandbox`/`env.dest_dir` absent resolves the backup
/// name by path and therefore DOES follow the swap.
///
/// This is what stops the anchored cell reading as a pass for the wrong reason.
/// If the fixture simply could not produce a backup - a missing pre-image, a
/// ladder that bailed out early - this test would fail too, because it asserts a
/// backup file was written (out of tree).
#[cfg(unix)]
#[test]
fn make_backup_without_the_destination_anchor_follows_the_root_swap() {
    use std::ffi::OsString;

    let fx = swapped_dest_root();
    fs::write(fx.outside.join("payload.bin"), b"pre-transfer bytes").unwrap();

    let config = DiskCommitConfig::default();
    assert!(config.sandbox.is_none() && config.dest_dir.is_none());
    let backup_config = BackupConfig {
        dir_cache: Default::default(),
        dest_dir: fx.dest_dir.clone(),
        backup_dir: None,
        suffix: OsString::from("~"),
    };

    make_backup(
        &fx.dest_dir.join("payload.bin"),
        &backup_config,
        config.backup_env(),
    )
    .expect("unanchored backup still succeeds")
    .expect("notice produced for the backed-up file");

    let escaped_backup = fx.outside.join("payload.bin~");
    assert!(
        escaped_backup.exists(),
        "the fixture must be able to produce a backup at all; nothing was written"
    );
    assert_eq!(
        fs::read(&escaped_backup).unwrap(),
        b"pre-transfer bytes",
        "without the anchor the ladder resolves the backup name by path and \
         follows the swap - the fixture can and does produce a backup, so the \
         anchored cell's placement assertion is discriminating, not vacuous"
    );
    assert!(
        !fx.pinned.join("payload.bin~").exists(),
        "nothing reaches the pinned directory when no dirfd anchor is supplied"
    );
}

/// The sandbox/`dest_dir` pair must reach the RENAME tier too: both endpoints
/// resolve against the pinned dirfd, so the pre-image that moves is the one
/// inside the real destination and the out-of-tree file is left alone.
///
/// [`ForceExdev`] knocks out the hard-link tier exactly as a real `--backup-dir`
/// on another mount does (`link(2)` fails `EXDEV` before `rename(2)` can), which
/// is the documented purpose of the guard. It also proves the anchored rename is
/// the leg that ran: the guard is consulted only by `backup_rename_syscall`,
/// which the sandbox leg bypasses. Drop `dest_dir` and the injected `EXDEV`
/// instead diverts the ladder onto the copy tier, which path-resolves both
/// endpoints and lands the backup out of tree.
///
/// upstream: `backup.c:780` `do_rename_at()` under `operator_path_resolve`;
/// `syscall.c:2462-2467` confines each side independently.
#[cfg(unix)]
#[test]
fn make_backup_rename_tier_anchors_both_endpoints_on_the_pinned_destination() {
    use std::ffi::OsString;

    let fx = swapped_dest_root();
    // The real pre-image, reachable only through the pinned dirfd.
    fs::write(fx.pinned.join("payload.bin"), b"pinned pre-image").unwrap();
    // The out-of-tree file the swapped PATH resolves to. Deliberately a
    // different length so a byte comparison cannot agree by coincidence.
    fs::write(
        fx.outside.join("payload.bin"),
        b"out-of-tree decoy contents",
    )
    .unwrap();

    let config = DiskCommitConfig {
        sandbox: Some(fx.sandbox.clone()),
        dest_dir: Some(fx.dest_dir.clone()),
        ..DiskCommitConfig::default()
    };
    let backup_config = BackupConfig {
        dir_cache: Default::default(),
        dest_dir: fx.dest_dir.clone(),
        backup_dir: None,
        suffix: OsString::from("~"),
    };

    {
        let _force = ForceExdev::new();
        make_backup(
            &fx.dest_dir.join("payload.bin"),
            &backup_config,
            config.backup_env(),
        )
        .expect("anchored rename succeeds without consulting the EXDEV guard")
        .expect("notice produced for the backed-up file");
    }

    let anchored_backup = fx.pinned.join("payload.bin~");
    assert!(
        anchored_backup.exists(),
        "the anchored rename must place the backup inside the pinned destination"
    );
    assert_eq!(
        fs::read(&anchored_backup).unwrap(),
        b"pinned pre-image",
        "the anchored rename must move the pre-image held by the pinned dirfd"
    );
    assert!(
        !fx.pinned.join("payload.bin").exists(),
        "a rename moves the pre-image; the copy tier would have left it in place"
    );
    assert!(
        !fx.outside.join("payload.bin~").exists(),
        "no backup may be written out of tree through the swapped root"
    );
    assert_eq!(
        fs::read(fx.outside.join("payload.bin")).unwrap(),
        b"out-of-tree decoy contents",
        "the out-of-tree file the swapped PATH names must be untouched"
    );
}

/// `create_dir_all_sandboxed` is the third `BackupEnv` reader: the
/// `--backup-dir` root is a single component under `dest_dir`, so its `mkdir` is
/// anchored on the pinned dirfd and cannot be redirected by the swapped root.
///
/// The ladder then FAILS CLOSED: the link/rename tiers see a backup name two
/// components deep, outside the SEC-1.h single-leaf shape, so they path-resolve
/// into `outside/bak` - which does not exist, because the anchored `mkdir`
/// created the real one inside the pinned root. Nothing is written out of tree.
/// Without the anchor the same fixture creates `outside/bak` and completes the
/// backup there; see
/// [`make_backup_backup_dir_without_the_anchor_escapes_the_swapped_root`].
///
/// upstream: `backup.c:498` `make_path(dirbuf, 0)` ensures the backup root, run
/// under the `operator_path_resolve` that `make_backup()` raises.
#[cfg(unix)]
#[test]
fn make_backup_backup_dir_root_mkdir_anchors_on_the_pinned_destination() {
    use std::ffi::OsString;

    let fx = swapped_dest_root();
    fs::write(fx.pinned.join("payload.bin"), b"pre-transfer bytes").unwrap();
    fs::write(fx.outside.join("payload.bin"), b"decoy outside the tree").unwrap();

    let config = DiskCommitConfig {
        sandbox: Some(fx.sandbox.clone()),
        dest_dir: Some(fx.dest_dir.clone()),
        metadata_opts: Some(::metadata::MetadataOptions::new().preserve_permissions(true)),
        ..DiskCommitConfig::default()
    };
    let backup_config = BackupConfig {
        dir_cache: Default::default(),
        dest_dir: fx.dest_dir.clone(),
        backup_dir: Some(PathBuf::from("bak")),
        // upstream: options.c - the default suffix is cleared once a backup
        // directory is named.
        suffix: OsString::new(),
    };

    let result = make_backup(
        &fx.dest_dir.join("payload.bin"),
        &backup_config,
        config.backup_env(),
    );

    assert!(
        fx.pinned.join("bak").is_dir(),
        "the --backup-dir root mkdir must be anchored on the pinned destination"
    );
    assert!(
        !fx.outside.join("bak").exists(),
        "no part of the backup tree may be created out of tree through the swap"
    );
    result.expect("the anchored backup completes inside the pinned tree");
    assert_eq!(
        fs::read(fx.pinned.join("bak/payload.bin")).unwrap(),
        b"pre-transfer bytes",
        "both ends of the backup rename must resolve beneath the pinned \
         destination, so the pinned pre-image lands in the pinned backup dir"
    );
    assert!(
        !fx.outside.join("payload.bin~").exists() && !fx.pinned.join("payload.bin~").exists(),
        "a --backup-dir backup never lands beside the destination"
    );
}

/// Non-vacuity companion for
/// [`make_backup_backup_dir_root_mkdir_anchors_on_the_pinned_destination`]: with
/// `env.sandbox`/`env.dest_dir` absent the same fixture creates the whole backup
/// tree out of tree and completes the backup there, so the anchored cell's
/// "`outside/bak` must not exist" is a real discrimination and its `is_err()` is
/// not a fixture that merely cannot back anything up.
#[cfg(unix)]
#[test]
fn make_backup_backup_dir_without_the_anchor_escapes_the_swapped_root() {
    use std::ffi::OsString;

    let fx = swapped_dest_root();
    fs::write(fx.outside.join("payload.bin"), b"pre-transfer bytes").unwrap();

    let config = DiskCommitConfig {
        metadata_opts: Some(::metadata::MetadataOptions::new().preserve_permissions(true)),
        ..DiskCommitConfig::default()
    };
    let backup_config = BackupConfig {
        dir_cache: Default::default(),
        dest_dir: fx.dest_dir.clone(),
        backup_dir: Some(PathBuf::from("bak")),
        suffix: OsString::new(),
    };

    make_backup(
        &fx.dest_dir.join("payload.bin"),
        &backup_config,
        config.backup_env(),
    )
    .expect("unanchored --backup-dir backup succeeds")
    .expect("notice produced for the backed-up file");

    let escaped_backup = fx.outside.join("bak/payload.bin");
    assert!(
        escaped_backup.exists(),
        "the fixture must be able to produce a --backup-dir backup at all; \
         nothing was written"
    );
    assert_eq!(
        fs::read(&escaped_backup).unwrap(),
        b"pre-transfer bytes",
        "unanchored, the whole backup tree follows the swap - the fixture is \
         fully capable of producing a --backup-dir backup"
    );
    assert!(
        !fx.pinned.join("bak").exists(),
        "nothing reaches the pinned directory when no dirfd anchor is supplied"
    );
}

/// The ORDINARY commit path must hand the ladder its own anchor too:
/// `commit_file` builds the [`BackupEnv`](super::super::config::BackupEnv) from
/// the same `DiskCommitConfig` that carries the sandbox, so the pre-transfer
/// destination is backed up inside the pinned tree and the received file is
/// committed on top of it.
///
/// The `--delay-updates` sweep is pinned separately
/// (`receiver::transfer::tests`); this cell covers the immediate commit, which
/// is the caller upstream reaches through `finish_transfer()`
/// (`rsync.c:956` `make_backup(fname, False)`). Either call site can be
/// downgraded to a default env without the other noticing, so both are pinned.
#[cfg(unix)]
#[test]
fn commit_file_backup_anchors_on_the_pinned_destination() {
    use std::ffi::OsString;

    let fx = swapped_dest_root();
    // The received temp file lives beside the final name inside the PINNED
    // directory, which is where the receiver created it before the swap.
    fs::write(fx.pinned.join(".tmp.payload"), b"received content").unwrap();
    // The pre-transfer destination in the pinned tree, and the decoy the
    // stored path string reaches through the swap.
    fs::write(fx.pinned.join("payload.bin"), b"pre-transfer bytes").unwrap();
    fs::write(fx.outside.join("payload.bin"), b"decoy outside the tree").unwrap();

    let config = DiskCommitConfig {
        sandbox: Some(fx.sandbox.clone()),
        dest_dir: Some(fx.dest_dir.clone()),
        backup: Some(BackupConfig {
            dir_cache: Default::default(),
            dest_dir: fx.dest_dir.clone(),
            backup_dir: None,
            suffix: OsString::from("~"),
        }),
        ..DiskCommitConfig::default()
    };

    let begin = BeginMessage {
        file_path: fx.dest_dir.join("payload.bin"),
        target_size: 16,
        file_entry_index: 0,
        checksum_verifier: None,
        is_device_target: false,
        is_inplace: false,
        one_inplace_target: None,
        append_offset: 0,
        xattr_list: None,
        xattr_basis: None,
        dest_mode_basis: None,
        file_entry: None,
        log_name: None,
    };
    let mut guard = crate::temp_guard::TempFileGuard::new(fx.dest_dir.join(".tmp.payload"));

    let outcome = commit_file(&begin, &config, &mut guard, true, 16, None)
        .expect("the anchored commit must succeed");

    assert!(
        outcome.backup_notice.is_some(),
        "an existing destination must produce a backup notice"
    );
    assert!(
        !fx.outside.join("payload.bin~").exists(),
        "the commit path must not place the backup out of tree through the \
         swapped destination root"
    );
    assert_eq!(
        fs::read(fx.pinned.join("payload.bin~")).unwrap(),
        b"pre-transfer bytes",
        "the backup must hold the destination's pre-transfer bytes verbatim"
    );
    // Non-vacuity: the commit really ran, so the backup assertions are not
    // passing on a fixture where nothing happened.
    assert_eq!(
        fs::read(fx.pinned.join("payload.bin")).unwrap(),
        b"received content",
        "the received file must be committed onto the pinned destination"
    );
}

/// Seconds of `path`'s own mtime, without following a symlink.
#[cfg(unix)]
fn own_mtime_secs(path: &Path) -> i64 {
    std::os::unix::fs::MetadataExt::mtime(&fs::symlink_metadata(path).unwrap())
}

/// Sets `path`'s mtime to `secs` after the epoch.
#[cfg(unix)]
fn set_mtime_secs(path: &Path, secs: u64) {
    let times = fs::FileTimes::new()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs));
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(times)
        .unwrap();
}

/// A plain `--partial` config anchored on a sandbox opened at `dest_dir`.
#[cfg(unix)]
fn abort_partial_config(dest_dir: &Path) -> DiskCommitConfig {
    let sandbox = fast_io::DirSandbox::open_root(dest_dir).expect("open sandbox");
    DiskCommitConfig {
        sandbox: Some(std::sync::Arc::new(sandbox)),
        dest_dir: Some(dest_dir.to_path_buf()),
        partial_mode: crate::disk_commit::PartialMode::Partial,
        ..DiskCommitConfig::default()
    }
}

/// An aborted `--partial` keeps the temp with mtime 0 in the directory the
/// receiver holds, and never stamps a file reached through a parent swapped
/// for a symlink during the abort.
///
/// WHY: 3.5.2 sets the epoch on the temp through the held directory, without
/// following, and only then renames it (`utimensat(fd, ".big.X", ...,
/// AT_SYMLINK_NOFOLLOW)` then `renameat(fd, ".big.X", fd, "big")`). Setting it
/// by path after the rename follows the swapped `d -> outside` and zeroes
/// the mtime of `outside/payload.bin`, a file outside the destination.
///
/// The swap is staged in program order: the held directory is opened first,
/// as the receiver holds it while writing the temp, then `d` is replaced.
///
/// upstream: cleanup.c:176-202, rsync.c:965-999 finish_transfer()
#[cfg(unix)]
#[test]
fn abort_partial_epoch_is_set_on_the_held_temp_not_through_a_swapped_parent() {
    let _registry = test_support::cleanup_registry_test_guard();
    let tmp = tempfile::tempdir().expect("tempdir");
    let staging = fs::canonicalize(tmp.path()).expect("canon");
    let dest_dir = staging.join("dest");
    let real_d = dest_dir.join("d");
    fs::create_dir_all(&real_d).unwrap();
    let temp_path = real_d.join(".payload.bin.tmp");
    fs::write(&temp_path, b"partial").unwrap();
    let final_path = real_d.join("payload.bin");

    let outside = staging.join("outside");
    fs::create_dir(&outside).unwrap();
    let victim = outside.join("payload.bin");
    fs::write(&victim, b"outside").unwrap();
    set_mtime_secs(&victim, 1_500_000_000);

    let config = abort_partial_config(&dest_dir);
    let sandbox = config.sandbox.as_ref().unwrap();
    assert!(sandbox.held_parent(Path::new("d")).is_some());
    let moved_d = dest_dir.join("d.real");
    fs::rename(&real_d, &moved_d).unwrap();
    std::os::unix::fs::symlink(&outside, &real_d).unwrap();

    let mut guard = crate::temp_guard::TempFileGuard::new(temp_path);
    commit::retain_partial_file(&config, &mut guard, &final_path, true).expect("retain");

    assert_eq!(
        own_mtime_secs(&victim),
        1_500_000_000,
        "the epoch must not reach a file through the swapped parent"
    );
    assert_eq!(fs::read(&victim).unwrap(), b"outside");
    let kept = moved_d.join("payload.bin");
    assert_eq!(fs::read(&kept).unwrap(), b"partial");
    assert_eq!(own_mtime_secs(&kept), 0, "the kept partial carries mtime 0");
}

/// The epoch is set on the temp without following it: a temp name swapped
/// for a symlink during the abort gets the stamp on the link itself, and
/// the file the link names keeps its mtime.
///
/// WHY: 3.5.2's `utimensat(..., AT_SYMLINK_NOFOLLOW)` on the temp. A
/// following stamp, before or after the rename, reaches the link's target.
///
/// upstream: rsync.c:965-975 set_file_attrs(fnametmp, ...), syscall.c
/// do_utimensat_at()
#[cfg(unix)]
#[test]
fn abort_partial_epoch_does_not_follow_a_temp_swapped_for_a_symlink() {
    let _registry = test_support::cleanup_registry_test_guard();
    let tmp = tempfile::tempdir().expect("tempdir");
    let staging = fs::canonicalize(tmp.path()).expect("canon");
    let dest_dir = staging.join("dest");
    fs::create_dir(&dest_dir).unwrap();
    let outside = staging.join("outside");
    fs::create_dir(&outside).unwrap();
    let victim = outside.join("victim");
    fs::write(&victim, b"outside").unwrap();
    set_mtime_secs(&victim, 1_500_000_000);

    let temp_path = dest_dir.join(".payload.bin.tmp");
    std::os::unix::fs::symlink(&victim, &temp_path).unwrap();
    let final_path = dest_dir.join("payload.bin");

    let config = abort_partial_config(&dest_dir);
    let mut guard = crate::temp_guard::TempFileGuard::new(temp_path);
    commit::retain_partial_file(&config, &mut guard, &final_path, true).expect("retain");

    assert_eq!(
        own_mtime_secs(&victim),
        1_500_000_000,
        "the epoch must not follow the swapped temp"
    );
    assert_eq!(own_mtime_secs(&final_path), 0, "the link itself is stamped");
}

/// An interrupted temp whose `../out` partial dir refuses the move hands its
/// refusal line over when the disk thread's own keep is refused.
///
/// WHY: upstream prints `rename <temp> -> "../out/f"` from `finish_transfer()`
/// (rsync.c:1000-1002) whichever path keeps the temp. The disk thread's guard
/// unregisters the temp when it drops, so a line left in the registry for the
/// abort sweep is never printed on a pull (measured: 3.5.2 prints it, oc did
/// not). The disk thread takes the entry and prints the line itself, once;
/// when the sweep has already taken it, the disk thread says nothing more.
#[test]
fn refused_disk_thread_keep_takes_the_refusal_line() {
    use logging::{DiagnosticEvent, LogCode, VerbosityConfig, drain_events, init};

    let _registry = test_support::cleanup_registry_test_guard();
    let manager = engine::CleanupManager::global();
    manager.reset_for_testing();
    let tmp = tempfile::tempdir().expect("tempdir");
    let dest_dir = tmp.path().join("dst");
    fs::create_dir(&dest_dir).unwrap();
    let temp_path = dest_dir.join(".f.XXXXXX");
    fs::write(&temp_path, b"interrupted").unwrap();
    let final_path = dest_dir.join("f");
    manager.register_refused_partial(
        temp_path.clone(),
        tmp.path().join("out/f"),
        Some("the refusal line".to_owned()),
    );
    let config = DiskCommitConfig {
        partial_mode: crate::disk_commit::PartialMode::PartialDir(PathBuf::from("../out")),
        dest_dir: Some(dest_dir),
        ..DiskCommitConfig::default()
    };
    init(VerbosityConfig::default());
    let _ = drain_events();
    let error_lines = || {
        drain_events()
            .into_iter()
            .filter_map(|event| match event {
                DiagnosticEvent::Info {
                    code: LogCode::ErrorXfer,
                    message,
                    ..
                } => Some(message),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    // The path is printed as the receiver built it, so the separator before
    // `f` is the platform's own.
    let target = format!("-> \"{}\": ", Path::new("../out").join("f").display());

    let mut guard = crate::temp_guard::TempFileGuard::new(temp_path.clone());
    commit::retain_partial_file(&config, &mut guard, &final_path, true).expect("retain");
    let printed = error_lines();
    assert!(
        matches!(printed.as_slice(), [line] if line.contains(&target)),
        "the disk thread prints the refused move once: {printed:?}"
    );
    commit::retain_partial_file(&config, &mut guard, &final_path, true).expect("retain");
    assert_eq!(
        error_lines(),
        Vec::<String>::new(),
        "the line was already printed for this temp"
    );

    assert_eq!(
        manager.take_refusal_notice(&temp_path),
        None,
        "the disk thread must take (and print) the refusal line itself"
    );
    assert!(
        !tmp.path().join("out/f").exists(),
        "kept outside the destination"
    );
}

/// A uid other than the euid, for the owner-walk seam.
#[cfg(unix)]
fn foreign_uid() -> u32 {
    let euid = rustix::process::geteuid().as_raw();
    (1..=8u32)
        .find(|candidate| *candidate != euid)
        .expect("at least one of uids 1..=8 differs from the euid")
}

/// An absolute `--temp-dir` outside the destination whose last component
/// `tmpd` has been swapped for a symlink to `outside`, where a decoy with
/// the temp's name waits. Returns `(dest_dir, decoy, temp_path)`.
#[cfg(unix)]
fn outside_temp_dir_swapped_for_a_symlink(staging: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let dest_dir = staging.join("dest");
    fs::create_dir(&dest_dir).unwrap();
    let outside = staging.join("outside");
    fs::create_dir(&outside).unwrap();
    let decoy = outside.join(".payload.bin.tmp");
    fs::write(&decoy, b"decoy").unwrap();
    set_mtime_secs(&decoy, 1_500_000_000);
    std::os::unix::fs::symlink(&outside, staging.join("tmpd")).unwrap();
    let temp_path = staging.join("tmpd").join(".payload.bin.tmp");
    (dest_dir, decoy, temp_path)
}

/// An aborted `--partial` whose absolute `--temp-dir` became another user's
/// symlink neither stamps nor moves the file the symlink leads to.
///
/// WHY: a temp outside the destination is an operator path. 3.5.2 opens it
/// through the ownership walk, which refuses a symlink owned by neither root
/// nor the receiving user with ELOOP, so the epoch is refused
/// (rsync.c:619-637, :800-805); the rename resolves that side through the
/// same walk and is refused too (syscall.c:2460-2475). A path stamp or rename
/// follows the link and zeroes, then moves, a file outside the transfer.
#[cfg(unix)]
#[test]
fn abort_partial_refuses_a_foreign_owned_outside_temp_dir_symlink() {
    let _registry = test_support::cleanup_registry_test_guard();
    let tmp = tempfile::tempdir().expect("tempdir");
    let staging = fs::canonicalize(tmp.path()).expect("canon");
    let (dest_dir, decoy, temp_path) = outside_temp_dir_swapped_for_a_symlink(&staging);
    let final_path = dest_dir.join("payload.bin");

    let config = abort_partial_config(&dest_dir);
    let mut guard = crate::temp_guard::TempFileGuard::new(temp_path);
    let result = {
        let _owner = fast_io::test_seams::judge_symlink_owner("tmpd", foreign_uid());
        commit::retain_partial_file(&config, &mut guard, &final_path, true)
    };

    // The abort keep logs a refused rename and carries on, as
    // cleanup.c:200-201 ignores finish_transfer()'s result.
    result.expect("the abort keep does not fail the run");
    assert_eq!(
        own_mtime_secs(&decoy),
        1_500_000_000,
        "the epoch must not reach the decoy through another user's symlink"
    );
    assert_eq!(fs::read(&decoy).unwrap(), b"decoy");
    assert!(
        fs::symlink_metadata(&final_path).is_err(),
        "the decoy must not be moved into the destination"
    );
    // The guard's drop then unlinks the unkept temp by path, which 3.5.2's
    // do_unlink() of the temp does too (rsync.c:1006, syscall.c:1250-1283).
    drop(guard);
}

/// An aborted `--partial` refused at a foreign-owned `--temp-dir` symlink
/// reports both refused steps with rsync 3.5.2's lines, in its order.
///
/// WHY: 3.5.2's abort keep runs finish_transfer(), whose set_file_attrs()
/// stats the temp through the ownership walk and, when the walk refuses,
/// prints `stat %s failed` (rsync.c:540-543); the rename is refused by the
/// same walk and prints `rename %s -> "%s"` (rsync.c:1000-1003). Each line
/// follows the walk's own refusal. Logging only at debug level hides from
/// the operator that the partial file was not kept.
#[cfg(unix)]
#[test]
fn abort_partial_refusal_prints_the_stat_and_rename_lines_of_rsync_3_5_2() {
    use logging::{DiagnosticEvent, LogCode, VerbosityConfig, drain_events, init};

    let _registry = test_support::cleanup_registry_test_guard();
    let tmp = tempfile::tempdir().expect("tempdir");
    let staging = fs::canonicalize(tmp.path()).expect("canon");
    let (dest_dir, _decoy, temp_path) = outside_temp_dir_swapped_for_a_symlink(&staging);
    let final_path = dest_dir.join("payload.bin");

    init(VerbosityConfig::default());
    let _ = drain_events();
    let config = abort_partial_config(&dest_dir);
    let mut guard = crate::temp_guard::TempFileGuard::new(temp_path.clone());
    {
        let _owner = fast_io::test_seams::judge_symlink_owner("tmpd", foreign_uid());
        commit::retain_partial_file(&config, &mut guard, &final_path, true).expect("retain");
    }
    let lines: Vec<(LogCode, String)> = drain_events()
        .into_iter()
        .filter_map(|event| match event {
            DiagnosticEvent::Info { code, message, .. } => Some((code, message)),
            _ => None,
        })
        .collect();
    drop(guard);

    let refusal = (
        LogCode::Error,
        fast_io::owner_walk::UNTRUSTED_SYMLINK_REFUSAL.to_owned(),
    );
    let quoted = format!("\"{}\"", temp_path.display());
    let eloop = logging::upstream_errno_text(&io::Error::from_raw_os_error(fast_io::errno::ELOOP));
    assert_eq!(
        lines,
        vec![
            refusal.clone(),
            (
                LogCode::ErrorXfer,
                format!("rsync: [receiver] stat {quoted} failed: {eloop}"),
            ),
            refusal,
            (
                LogCode::ErrorXfer,
                format!("rsync: [receiver] rename {quoted} -> \"payload.bin\": {eloop}"),
            ),
        ],
        "rsync 3.5.2 prints each refusal followed by the step it refused"
    );
}

/// An aborted `--partial-dir` keep refused at a foreign-owned `--temp-dir`
/// symlink prints the same two steps, naming the partial-dir file as target.
///
/// WHY: 3.5.2 keeps through the same finish_transfer() whether or not a
/// partial dir is named (cleanup.c:188-202), so the operator is told either
/// way that no partial was kept.
#[cfg(unix)]
#[test]
fn abort_partial_dir_refusal_prints_the_stat_and_rename_lines_of_rsync_3_5_2() {
    use logging::{DiagnosticEvent, LogCode, VerbosityConfig, drain_events, init};

    let _registry = test_support::cleanup_registry_test_guard();
    let tmp = tempfile::tempdir().expect("tempdir");
    let staging = fs::canonicalize(tmp.path()).expect("canon");
    let (dest_dir, _decoy, temp_path) = outside_temp_dir_swapped_for_a_symlink(&staging);
    let final_path = dest_dir.join("payload.bin");

    init(VerbosityConfig::default());
    let _ = drain_events();
    let mut config = abort_partial_config(&dest_dir);
    config.partial_mode = crate::disk_commit::PartialMode::PartialDir(PathBuf::from(".pd"));
    let mut guard = crate::temp_guard::TempFileGuard::new(temp_path.clone());
    {
        let _owner = fast_io::test_seams::judge_symlink_owner("tmpd", foreign_uid());
        commit::retain_partial_file(&config, &mut guard, &final_path, true).expect("retain");
    }
    let steps: Vec<String> = drain_events()
        .into_iter()
        .filter_map(|event| match event {
            DiagnosticEvent::Info {
                code: LogCode::ErrorXfer,
                message,
                ..
            } => Some(message),
            _ => None,
        })
        .collect();
    drop(guard);

    let quoted = format!("\"{}\"", temp_path.display());
    let eloop = logging::upstream_errno_text(&io::Error::from_raw_os_error(fast_io::errno::ELOOP));
    assert_eq!(
        steps,
        [
            format!("rsync: [receiver] stat {quoted} failed: {eloop}"),
            format!("rsync: [receiver] rename {quoted} -> \".pd/payload.bin\": {eloop}"),
        ]
    );
    assert!(!dest_dir.join(".pd/payload.bin").exists());
}

/// An aborted keep from an outside `--temp-dir` into `--partial-dir=../out`
/// prints one line per refused step and keeps nothing.
///
/// WHY: do_rename_at() judges the temp side first (syscall.c:2460-2475) and the
/// relative partial side second (syscall.c:3786-3790). With a clean temp path
/// the only failure is the `..`, EINVAL; with another user's symlink in the temp
/// path the stat and the rename both report the walk's ELOOP. Either way the
/// partial dir was made first (cleanup.c:188-189) and stays empty.
#[cfg(unix)]
#[test]
fn abort_from_an_outside_temp_dir_into_a_climbing_partial_dir_reports_the_side_refused_first() {
    use logging::{DiagnosticEvent, LogCode, VerbosityConfig, drain_events, init};

    let _registry = test_support::cleanup_registry_test_guard();
    init(VerbosityConfig::default());
    for foreign in [false, true] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let staging = fs::canonicalize(tmp.path()).expect("canon");
        let (dest_dir, _decoy, temp_path) = outside_temp_dir_swapped_for_a_symlink(&staging);
        let mut config = abort_partial_config(&dest_dir);
        config.partial_mode = crate::disk_commit::PartialMode::PartialDir(PathBuf::from("../out"));
        engine::CleanupManager::global().register_refused_partial(
            temp_path.clone(),
            staging.join("out/payload.bin"),
            Some("the sweep's line".to_owned()),
        );

        let _ = drain_events();
        let mut guard = crate::temp_guard::TempFileGuard::new(temp_path.clone());
        {
            let _owner =
                foreign.then(|| fast_io::test_seams::judge_symlink_owner("tmpd", foreign_uid()));
            commit::retain_partial_file(&config, &mut guard, &dest_dir.join("payload.bin"), true)
                .expect("retain");
        }
        let steps: Vec<String> = drain_events()
            .into_iter()
            .filter_map(|event| match event {
                DiagnosticEvent::Info {
                    code: LogCode::ErrorXfer,
                    message,
                    ..
                } => Some(message),
                _ => None,
            })
            .collect();
        drop(guard);

        let quoted = format!("\"{}\"", temp_path.display());
        let text = |errno| logging::upstream_errno_text(&io::Error::from_raw_os_error(errno));
        let eloop = text(fast_io::errno::ELOOP);
        let expected = if foreign {
            vec![
                format!("rsync: [receiver] stat {quoted} failed: {eloop}"),
                format!("rsync: [receiver] rename {quoted} -> \"../out/payload.bin\": {eloop}"),
            ]
        } else {
            let einval = text(fast_io::errno::EINVAL);
            vec![format!(
                "rsync: [receiver] rename {quoted} -> \"../out/payload.bin\": {einval}"
            )]
        };
        assert_eq!(steps, expected, "foreign temp dir: {foreign}");
        assert_eq!(
            fs::read_dir(staging.join("out")).expect("out").count(),
            0,
            "the partial dir is made and stays empty"
        );
        assert!(
            fs::symlink_metadata(&temp_path).is_err(),
            "the temp is unlinked"
        );
    }
}

/// An aborted keep whose outside temp is gone reports the failed stat and the
/// failed rename, each with ENOENT, and creates nothing.
///
/// WHY: set_file_attrs() reports a temp it cannot stat before it touches any
/// attribute (rsync.c:537-544) and robust_rename() then fails the same way
/// (rsync.c:1000-1003). Without the stat line the operator is not told that
/// something removed the temp while the transfer ran.
#[cfg(unix)]
#[test]
fn abort_partial_of_a_missing_outside_temp_prints_the_stat_and_rename_lines_of_rsync_3_5_2() {
    use crate::disk_commit::PartialMode;
    use logging::{DiagnosticEvent, LogCode, VerbosityConfig, drain_events, init};

    let _registry = test_support::cleanup_registry_test_guard();
    init(VerbosityConfig::default());
    for (mode, target) in [
        (PartialMode::Partial, "payload.bin"),
        (
            PartialMode::PartialDir(PathBuf::from(".pd")),
            ".pd/payload.bin",
        ),
    ] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let staging = fs::canonicalize(tmp.path()).expect("canon");
        let dest_dir = staging.join("dest");
        fs::create_dir(&dest_dir).expect("mkdir dest");
        fs::create_dir(staging.join("tmpd")).expect("mkdir tmpd");
        let temp_path = staging.join("tmpd").join(".payload.bin.tmp");
        let config = DiskCommitConfig {
            partial_mode: mode,
            ..abort_partial_config(&dest_dir)
        };

        let _ = drain_events();
        let mut guard = crate::temp_guard::TempFileGuard::new(temp_path.clone());
        let final_path = dest_dir.join("payload.bin");
        commit::retain_partial_file(&config, &mut guard, &final_path, true).expect("retain");
        let steps: Vec<String> = drain_events()
            .into_iter()
            .filter_map(|event| match event {
                DiagnosticEvent::Info {
                    code: LogCode::ErrorXfer,
                    message,
                    ..
                } => Some(message),
                _ => None,
            })
            .collect();
        drop(guard);

        let quoted = format!("\"{}\"", temp_path.display());
        let enoent =
            logging::upstream_errno_text(&io::Error::from_raw_os_error(fast_io::errno::ENOENT));
        assert_eq!(
            steps,
            [
                format!("rsync: [receiver] stat {quoted} failed: {enoent}"),
                format!("rsync: [receiver] rename {quoted} -> \"{target}\": {enoent}"),
            ]
        );
        assert!(fs::symlink_metadata(dest_dir.join(target)).is_err());
    }
}

/// An aborted `--partial-dir` keep whose partial dir cannot be created stops
/// there: no `stat` or `rename` step is tried or reported.
///
/// WHY: 3.5.2 calls finish_transfer() only when handle_partial_dir() returned
/// true (cleanup.c:188-189), so a partial dir behind another user's symlink
/// must not lead to an attempt, or a line, for a rename that upstream never
/// makes.
#[cfg(unix)]
#[test]
fn abort_partial_dir_that_cannot_be_created_tries_no_rename() {
    use logging::{DiagnosticEvent, LogCode, VerbosityConfig, drain_events, init};

    let _registry = test_support::cleanup_registry_test_guard();
    let tmp = tempfile::tempdir().expect("tempdir");
    let staging = fs::canonicalize(tmp.path()).expect("canon");
    let dest_dir = staging.join("dest");
    let temp_dir = staging.join("tmpd");
    let elsewhere = staging.join("elsewhere");
    for dir in [&dest_dir, &temp_dir, &elsewhere] {
        fs::create_dir(dir).expect("mkdir");
    }
    let temp_path = temp_dir.join("payload.bin.abc123");
    fs::write(&temp_path, b"partial").expect("temp");
    std::os::unix::fs::symlink(&elsewhere, staging.join("pdlink")).expect("symlink");
    let final_path = dest_dir.join("payload.bin");

    init(VerbosityConfig::default());
    let _ = drain_events();
    let mut config = abort_partial_config(&dest_dir);
    config.partial_mode =
        crate::disk_commit::PartialMode::PartialDir(staging.join("pdlink").join("pd"));
    let mut guard = crate::temp_guard::TempFileGuard::new(temp_path);
    {
        let _owner = fast_io::test_seams::judge_symlink_owner("pdlink", foreign_uid());
        commit::retain_partial_file(&config, &mut guard, &final_path, true).expect("retain");
    }
    let steps: Vec<String> = drain_events()
        .into_iter()
        .filter_map(|event| match event {
            DiagnosticEvent::Info {
                code: LogCode::ErrorXfer,
                message,
                ..
            } => Some(message),
            _ => None,
        })
        .collect();
    drop(guard);

    assert_eq!(
        steps,
        Vec::<String>::new(),
        "no step follows the refused mkdir"
    );
    assert_eq!(fs::read_dir(&elsewhere).expect("read_dir").count(), 0);
}

/// An aborted `--partial` whose temp leaf was swapped for a symlink, with
/// its directory intact, prints rsync 3.5.2's set-times line, not a stat
/// line, and leaves the file the symlink leads to alone.
///
/// WHY: 3.5.2's stat of the temp is an lstat through the walk, so it
/// succeeds on the symlink itself (rsync.c:537-544). The O_NOFOLLOW leaf open
/// is then refused (rsync.c:619-637) and the stamp reports
/// `failed to set times on %s` with errno forced to ELOOP (rsync.c:804-805,
/// :811-813). A stat line here would tell the operator the temp could not
/// be found when it was the swapped leaf that was refused.
#[cfg(unix)]
#[test]
fn abort_partial_leaf_swapped_for_a_symlink_prints_the_set_times_line_of_rsync_3_5_2() {
    use logging::{DiagnosticEvent, LogCode, VerbosityConfig, drain_events, init};

    let _registry = test_support::cleanup_registry_test_guard();
    let tmp = tempfile::tempdir().expect("tempdir");
    let staging = fs::canonicalize(tmp.path()).expect("canon");
    let dest_dir = staging.join("dest");
    fs::create_dir(&dest_dir).unwrap();
    let outside = staging.join("outside");
    fs::create_dir(&outside).unwrap();
    let decoy = outside.join(".payload.bin.tmp");
    fs::write(&decoy, b"decoy").unwrap();
    set_mtime_secs(&decoy, 1_500_000_000);
    let tmpd = staging.join("tmpd");
    fs::create_dir(&tmpd).unwrap();
    let temp_path = tmpd.join(".payload.bin.tmp");
    std::os::unix::fs::symlink(&decoy, &temp_path).unwrap();
    let final_path = dest_dir.join("payload.bin");

    init(VerbosityConfig::default());
    let _ = drain_events();
    let config = abort_partial_config(&dest_dir);
    let mut guard = crate::temp_guard::TempFileGuard::new(temp_path.clone());
    let _ = commit::retain_partial_file(&config, &mut guard, &final_path, true);
    let lines: Vec<(LogCode, String)> = drain_events()
        .into_iter()
        .filter_map(|event| match event {
            DiagnosticEvent::Info { code, message, .. } => Some((code, message)),
            _ => None,
        })
        .collect();
    drop(guard);

    let quoted = format!("\"{}\"", temp_path.display());
    let eloop = logging::upstream_errno_text(&io::Error::from_raw_os_error(fast_io::errno::ELOOP));
    assert_eq!(
        lines,
        vec![(
            LogCode::ErrorXfer,
            format!("rsync: [receiver] failed to set times on {quoted}: {eloop}"),
        )],
        "rsync 3.5.2 reports the refused leaf open as a set-times failure"
    );
    assert_eq!(
        own_mtime_secs(&decoy),
        1_500_000_000,
        "the file the swapped leaf leads to is not stamped"
    );
    assert_eq!(fs::read(&decoy).unwrap(), b"decoy");
}

/// The receiving user's own symlink in an absolute `--temp-dir` is followed:
/// the aborted partial is stamped and kept through it.
///
/// WHY: 3.5.2's ownership walk trusts root's and the euid's symlinks
/// (syscall.c:980 owner_walk_parent); refusing them would be stricter than
/// upstream and break a temp dir reached through the operator's own link.
#[cfg(unix)]
#[test]
fn abort_partial_follows_the_receivers_own_outside_temp_dir_symlink() {
    let _registry = test_support::cleanup_registry_test_guard();
    let tmp = tempfile::tempdir().expect("tempdir");
    let staging = fs::canonicalize(tmp.path()).expect("canon");
    let (dest_dir, decoy, temp_path) = outside_temp_dir_swapped_for_a_symlink(&staging);
    let final_path = dest_dir.join("payload.bin");

    let config = abort_partial_config(&dest_dir);
    let mut guard = crate::temp_guard::TempFileGuard::new(temp_path);
    commit::retain_partial_file(&config, &mut guard, &final_path, true).expect("retain");

    assert!(fs::symlink_metadata(&decoy).is_err(), "the temp was moved");
    assert_eq!(fs::read(&final_path).unwrap(), b"decoy");
    assert_eq!(
        own_mtime_secs(&final_path),
        0,
        "the kept partial carries mtime 0"
    );
}

/// A completed file's commit rename from an absolute `--temp-dir` that became
/// another user's symlink is refused; nothing outside is moved into place.
///
/// WHY: syscall.c:2460-2475 do_rename_at() resolves an absolute side through
/// the ownership walk. A path rename follows the link and installs a file the
/// sender never sent.
#[cfg(unix)]
#[test]
fn commit_rename_refuses_a_foreign_owned_outside_temp_dir_symlink() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let staging = fs::canonicalize(tmp.path()).expect("canon");
    let (dest_dir, decoy, temp_path) = outside_temp_dir_swapped_for_a_symlink(&staging);
    let final_path = dest_dir.join("payload.bin");

    let config = abort_partial_config(&dest_dir);
    let result = {
        let _owner = fast_io::test_seams::judge_symlink_owner("tmpd", foreign_uid());
        commit::rename_config_sandboxed(&config, &temp_path, &final_path)
    };

    let error = result.expect_err("the rename through another user's symlink is refused");
    assert_eq!(error.raw_os_error(), Some(fast_io::errno::ELOOP));
    assert_eq!(fs::read(&decoy).unwrap(), b"decoy");
    assert!(fs::symlink_metadata(&final_path).is_err());
}

/// With `--insecure-links` the commit rename from an absolute `--temp-dir`
/// is the plain path rename again, following another user's symlink.
///
/// WHY: 3.5.2's opt-out (symlink_optout_allowed()) skips the ownership walk
/// in do_rename_at() (syscall.c:2425-2426, :2470); oc must not be stricter.
#[cfg(unix)]
#[test]
fn commit_rename_follows_an_outside_temp_dir_symlink_under_the_optout() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let staging = fs::canonicalize(tmp.path()).expect("canon");
    let (dest_dir, decoy, temp_path) = outside_temp_dir_swapped_for_a_symlink(&staging);
    let final_path = dest_dir.join("payload.bin");

    // Process-global; nextest runs each test in its own process.
    fast_io::confinement::install_local_session(
        fast_io::confinement::LocalInsecureLinks::from_local_flag(true),
        None,
    );
    let config = abort_partial_config(&dest_dir);
    let result = {
        let _owner = fast_io::test_seams::judge_symlink_owner("tmpd", foreign_uid());
        commit::rename_config_sandboxed(&config, &temp_path, &final_path)
    };

    result.expect("the opt-out keeps upstream's plain rename");
    assert!(fs::symlink_metadata(&decoy).is_err());
    assert_eq!(fs::read(&final_path).unwrap(), b"decoy");
}

/// Stamps a socket standing at the outside temp's name, last modified at
/// 1500000000. Returns its mtime afterwards and the error lines, with the
/// temp's path shortened to `t.sock`.
///
/// Opening a socket fails with neither ELOOP nor a permission error, for root
/// and for any other user, so both `am_root` arms run whoever runs the test.
#[cfg(unix)]
fn stamp_an_unopenable_outside_temp(am_root: bool) -> (i64, Vec<String>) {
    use logging::{DiagnosticEvent, LogCode, VerbosityConfig, drain_events, init};

    let tmp = tempfile::tempdir().expect("tempdir");
    let staging = fs::canonicalize(tmp.path()).expect("canon");
    let dest_dir = staging.join("dest");
    fs::create_dir(&dest_dir).unwrap();
    let temp_path = staging.join("t.sock");
    let _socket = std::os::unix::net::UnixListener::bind(&temp_path).expect("bind");
    fast_io::set_path_times(
        &temp_path,
        None,
        Some(filetime::FileTime::from_unix_time(1_500_000_000, 0)),
        false,
    )
    .expect("backdate");
    let refused = fs::File::open(&temp_path).expect_err("a socket cannot be opened");
    assert_ne!(refused.raw_os_error(), Some(fast_io::errno::ELOOP));

    let config = DiskCommitConfig {
        am_root: protocol::AmRoot::resolve(Some(am_root), false, false),
        ..abort_partial_config(&dest_dir)
    };
    init(VerbosityConfig::default());
    let _ = drain_events();
    commit::stamp_abort_epoch(&config, &temp_path);
    let shown = temp_path.display().to_string();
    let lines = drain_events()
        .into_iter()
        .filter_map(|event| match event {
            DiagnosticEvent::Info {
                code: LogCode::ErrorXfer,
                message,
                ..
            } => Some(message.replace(&shown, "t.sock")),
            _ => None,
        })
        .collect();
    (own_mtime_secs(&temp_path), lines)
}

/// An unprivileged receiver that cannot open its outside temp for a reason
/// other than a refused symlink still stamps it by path.
///
/// WHY: op_pin refuses only when `am_root != 0 || errno == ELOOP`
/// (rsync.c:636); otherwise set_file_attrs() falls back to the path call.
#[cfg(unix)]
#[test]
fn abort_epoch_on_an_unopenable_outside_temp_falls_back_when_unprivileged() {
    assert_eq!(stamp_an_unopenable_outside_temp(false), (0, Vec::new()));
}

/// A privileged receiver treats any failed open of its outside temp as a race
/// and leaves the file alone, and reports it with ELOOP, not the open's errno.
///
/// WHY: root can open every file it staged, so 3.5.2 takes any failure for a
/// swapped leaf and refuses (rsync.c:623-637). It then forces errno to ELOOP
/// for the set-times line (rsync.c:804-813); the errno of the open would tell
/// the operator about a device or a missing file instead of the refusal.
#[cfg(unix)]
#[test]
fn abort_epoch_on_an_unopenable_outside_temp_is_refused_when_privileged() {
    let eloop = logging::upstream_errno_text(&io::Error::from_raw_os_error(fast_io::errno::ELOOP));
    assert_eq!(
        stamp_an_unopenable_outside_temp(true),
        (
            1_500_000_000,
            vec![format!(
                "rsync: [receiver] failed to set times on \"t.sock\": {eloop}"
            )]
        )
    );
}

/// An outside temp `staging/tmpd/t` and a destination directory `dest/d` that
/// is a symlink to `link_target`. Returns `(dest_dir, temp_path)`.
#[cfg(unix)]
fn destination_directory_is_a_symlink(staging: &Path, link_target: &Path) -> (PathBuf, PathBuf) {
    let dest_dir = staging.join("dest");
    for dir in [&dest_dir, &dest_dir.join("real"), &staging.join("outside")] {
        fs::create_dir(dir).unwrap();
    }
    fs::create_dir(staging.join("tmpd")).unwrap();
    std::os::unix::fs::symlink(link_target, dest_dir.join("d")).unwrap();
    let temp_path = staging.join("tmpd").join("t");
    fs::write(&temp_path, b"received").unwrap();
    (dest_dir, temp_path)
}

/// An outside temp does not loosen the destination side of its rename: a
/// destination directory that became a symlink leaving the tree is refused,
/// even when the receiving user owns the symlink.
///
/// WHY: do_rename_at() confines each side on its own, so "an absolute source
/// never disables confinement of a relative destination" (syscall.c:2460-2467,
/// :2513-2525). The ownership walk used for the temp side would follow this
/// symlink and publish the file outside the destination.
#[cfg(unix)]
#[test]
fn commit_rename_from_an_outside_temp_refuses_a_destination_symlink_leaving_the_tree() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let staging = fs::canonicalize(tmp.path()).expect("canon");
    let outside = staging.join("outside");
    let (dest_dir, temp_path) = destination_directory_is_a_symlink(&staging, &outside);

    let config = abort_partial_config(&dest_dir);
    let error = commit::rename_config_sandboxed(&config, &temp_path, &dest_dir.join("d/f"))
        .expect_err("the destination side stays confined");

    assert_eq!(error.raw_os_error(), Some(fast_io::errno::ELOOP));
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    assert_eq!(fs::read(&temp_path).unwrap(), b"received");
}

/// A destination directory symlink that stays inside the tree is followed by
/// the rename from an outside temp.
///
/// WHY: secure_relative_dirfd() follows a relative in-tree symlink
/// (syscall.c:2513-2525); refusing it would lose the file.
#[cfg(unix)]
#[test]
fn commit_rename_from_an_outside_temp_follows_an_in_tree_destination_symlink() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let staging = fs::canonicalize(tmp.path()).expect("canon");
    let (dest_dir, temp_path) = destination_directory_is_a_symlink(&staging, Path::new("real"));

    let config = abort_partial_config(&dest_dir);
    commit::rename_config_sandboxed(&config, &temp_path, &dest_dir.join("d/f")).expect("rename");

    assert_eq!(fs::read(dest_dir.join("real/f")).unwrap(), b"received");
}

/// With `--insecure-links` the destination side of that rename follows a
/// symlink leaving the tree too.
///
/// WHY: under the opt-out do_rename_at() is do_rename() for both sides
/// (syscall.c:2425-2426), and only the plain rename reaches this target: the
/// confined rename refuses it whatever the opt-out says.
#[cfg(unix)]
#[test]
fn commit_rename_follows_a_destination_symlink_leaving_the_tree_under_the_optout() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let staging = fs::canonicalize(tmp.path()).expect("canon");
    let outside = staging.join("outside");
    let (dest_dir, temp_path) = destination_directory_is_a_symlink(&staging, &outside);

    // Process-global; nextest runs each test in its own process.
    fast_io::confinement::install_local_session(
        fast_io::confinement::LocalInsecureLinks::from_local_flag(true),
        None,
    );
    let config = abort_partial_config(&dest_dir);
    commit::rename_config_sandboxed(&config, &temp_path, &dest_dir.join("d/f"))
        .expect("the opt-out keeps upstream's plain rename");

    assert_eq!(fs::read(outside.join("f")).unwrap(), b"received");
}

/// A `--perms --times` config for `dest_dir`, optionally with
/// `--keep-dirlinks`, and the begin message of a 0640 file stamped 1600000000.
#[cfg(unix)]
fn success_attributes(dest_dir: &Path, keep_dirlinks: bool) -> (DiskCommitConfig, BeginMessage) {
    let root = ::metadata::DestinationRoot::new(dest_dir.to_path_buf());
    let config = DiskCommitConfig {
        metadata_opts: Some(
            ::metadata::MetadataOptions::new()
                .preserve_permissions(true)
                .preserve_times(true)
                .with_keep_dirlinks(keep_dirlinks)
                .with_destination_root(Some(std::sync::Arc::new(root))),
        ),
        ..abort_partial_config(dest_dir)
    };
    let mut entry = protocol::flist::FileEntry::new_file(PathBuf::from("payload.bin"), 5, 0o640);
    entry.set_mtime(1_600_000_000, 0);
    let mut begin = begin_with_append_offset(&dest_dir.join("payload.bin"), 0);
    begin.is_inplace = false;
    begin.file_entry = Some(entry);
    (config, begin)
}

/// The permission bits and mtime seconds of `path`.
#[cfg(unix)]
fn mode_and_mtime(path: &Path) -> (u32, i64) {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::symlink_metadata(path).unwrap().permissions().mode();
    (mode & 0o7777, own_mtime_secs(path))
}

/// A completed file gets its attributes when the absolute `--temp-dir` is
/// reached through the receiving user's own symlink.
///
/// WHY: finish_transfer() sets them through the ownership walk
/// (rsync.c:965-975), which trusts that symlink. Refusing it leaves the file
/// at mode 0600 with the current time and exits 23.
#[cfg(unix)]
#[test]
fn attributes_reach_an_outside_temp_through_the_receivers_own_symlink() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let staging = fs::canonicalize(tmp.path()).expect("canon");
    let (dest_dir, target, temp_path) = outside_temp_dir_swapped_for_a_symlink(&staging);
    let (config, begin) = success_attributes(&dest_dir, false);

    let failure = metadata::apply_file_metadata(&temp_path, &begin, &config, true);

    assert_eq!(failure, None);
    assert_eq!(mode_and_mtime(&target), (0o640, 1_600_000_000));
}

/// No attribute is set through another user's symlink in the `--temp-dir`
/// path, with or without `--keep-dirlinks`, and the failure is rsync 3.5.2's
/// stat line.
///
/// WHY: set_file_attrs() stats the temp through the ownership walk first and
/// returns when that fails (rsync.c:537-544); `--keep-dirlinks` covers
/// destination directories, not an operator's path.
#[cfg(unix)]
#[test]
fn attributes_do_not_reach_an_outside_temp_through_another_users_symlink() {
    for keep_dirlinks in [false, true] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let staging = fs::canonicalize(tmp.path()).expect("canon");
        let (dest_dir, decoy, temp_path) = outside_temp_dir_swapped_for_a_symlink(&staging);
        let (config, begin) = success_attributes(&dest_dir, keep_dirlinks);
        let before = mode_and_mtime(&decoy);

        let failure = {
            let _owner = fast_io::test_seams::judge_symlink_owner("tmpd", foreign_uid());
            metadata::apply_file_metadata(&temp_path, &begin, &config, true)
        };

        let eloop =
            logging::upstream_errno_text(&io::Error::from_raw_os_error(fast_io::errno::ELOOP));
        let line = format!("stat \"{}\" failed: {eloop}", temp_path.display());
        assert_eq!(failure, Some((temp_path, line)));
        assert_eq!(mode_and_mtime(&decoy), before, "-K {keep_dirlinks}");
    }
}

/// A received file whose `--temp-dir` becomes another user's symlink before
/// the commit prints the failed stat, then fails its rename.
///
/// WHY: finish_transfer() reports the attribute step before it tries the
/// rename (rsync.c:974-1003), and a refused rename returns only its own error.
/// The swap waits for the chunk buffer to come back, which happens once
/// the temp exists and its data was written.
#[cfg(unix)]
#[test]
fn a_refused_commit_reports_the_failed_attribute_step_before_the_rename() {
    use crate::pipeline::messages::{ExpectedChecksum, FileMessage};
    use logging::{DiagnosticEvent, VerbosityConfig, drain_events, init};

    let _registry = test_support::cleanup_registry_test_guard();
    let tmp = tempfile::tempdir().expect("tempdir");
    let staging = fs::canonicalize(tmp.path()).expect("canon");
    let dest_dir = staging.join("dest");
    let tmpd = staging.join("tmpd");
    fs::create_dir(&dest_dir).unwrap();
    fs::create_dir(&tmpd).unwrap();
    let (mut config, begin) = success_attributes(&dest_dir, false);
    config.temp_dir = Some(tmpd.clone());

    let (file_tx, file_rx) = crate::pipeline::spsc::channel(4);
    let (buf_tx, buf_rx) = crate::pipeline::spsc::channel(4);
    init(VerbosityConfig::default());
    let _ = drain_events();
    let (result, (temp_path, _owner)) = std::thread::scope(|scope| {
        let swap = scope.spawn(|| {
            // Owned here, so a failed step ends the transfer instead of stalling it.
            let file_tx = file_tx;
            assert!(file_tx.send(FileMessage::Chunk(b"bytes".to_vec())).is_ok());
            buf_rx.recv().expect("the written chunk's buffer");
            let name = fs::read_dir(&tmpd)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .file_name();
            let real = staging.join("real");
            fs::rename(&tmpd, &real).unwrap();
            std::os::unix::fs::symlink(&real, &tmpd).unwrap();
            let owner = fast_io::test_seams::judge_symlink_owner("tmpd", foreign_uid());
            let expected_checksum = ExpectedChecksum::default();
            assert!(
                file_tx
                    .send(FileMessage::Commit { expected_checksum })
                    .is_ok()
            );
            (tmpd.join(name), owner)
        });
        let mut write_buf = Vec::new();
        let result = file_ops::process_file(
            &file_rx,
            &buf_tx,
            &config,
            begin,
            &mut write_buf,
            None,
            None,
        );
        (result, swap.join().expect("swap thread"))
    });
    let lines: Vec<String> = drain_events()
        .into_iter()
        .filter_map(|event| match event {
            DiagnosticEvent::Info { message, .. } => Some(message),
            _ => None,
        })
        .collect();

    assert!(result.is_err(), "the rename is refused");
    let refusal = fast_io::owner_walk::UNTRUSTED_SYMLINK_REFUSAL.to_owned();
    let eloop = logging::upstream_errno_text(&io::Error::from_raw_os_error(fast_io::errno::ELOOP));
    let stat = format!(
        "rsync: [receiver] stat \"{}\" failed: {eloop}",
        temp_path.display()
    );
    // The rename error itself travels back to the session, which prints it.
    assert_eq!(lines, [refusal.clone(), stat, refusal]);
    assert!(!dest_dir.join("payload.bin").exists());
}
