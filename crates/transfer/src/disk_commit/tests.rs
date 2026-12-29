//! Tests for the disk commit thread.

use std::ffi::OsString;
use std::fs;

use crate::pipeline::messages::{BeginMessage, FileMessage};
use crate::pipeline::spsc::TryRecvError;

use super::config::{BackupConfig, DELAY_UPDATES_PARTIAL_DIR, DiskCommitConfig, PartialMode};
use super::thread::spawn_disk_thread;

/// Builds the config a `--delay-updates` receiver actually runs with.
///
/// `--delay-updates` always stages through a partial directory: upstream
/// substitutes the implicit `.~tmp~` when the operator named none
/// (options.c:3052-3053) and oc mirrors that in
/// `TransferConfigBuilder::effective_partial_dir`. Constructing
/// `delay_updates` without a partial mode would exercise a state the
/// production config cannot produce.
fn delay_updates_config() -> DiskCommitConfig {
    DiskCommitConfig {
        delay_updates: true,
        partial_mode: PartialMode::PartialDir(std::path::PathBuf::from(DELAY_UPDATES_PARTIAL_DIR)),
        ..DiskCommitConfig::default()
    }
}

#[test]
fn default_config() {
    let _lock = channel_cap_env::ENV_LOCK.lock().unwrap();
    let _guard = platform::env::EnvGuard::remove(super::config::ENV_CHANNEL_CAPACITY);
    let config = DiskCommitConfig::default();
    assert!(!config.do_fsync);
    assert!(!config.delay_updates);
    assert_eq!(
        config.channel_capacity,
        super::config::DEFAULT_CHANNEL_CAPACITY
    );
    assert_eq!(config.io_uring_policy, fast_io::IoUringPolicy::Auto);
}

mod channel_cap_env {
    use std::ffi::OsStr;
    use std::sync::Mutex;

    use platform::env::EnvGuard;

    use crate::disk_commit::config::{
        DEFAULT_CHANNEL_CAPACITY, DiskCommitConfig, ENV_CHANNEL_CAPACITY,
    };

    /// Serializes env mutation across this module's tests so concurrent
    /// test threads do not race on shared process state.
    pub(super) static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn unset_uses_default() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvGuard::remove(ENV_CHANNEL_CAPACITY);
        let config = DiskCommitConfig::default();
        assert_eq!(config.channel_capacity, DEFAULT_CHANNEL_CAPACITY);
        assert_eq!(config.effective_channel_capacity(), 128);
    }

    #[test]
    fn valid_value_applied() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvGuard::set(ENV_CHANNEL_CAPACITY, OsStr::new("256"));
        let config = DiskCommitConfig::default();
        assert_eq!(config.channel_capacity, 256);
        assert_eq!(config.effective_channel_capacity(), 256);
    }

    #[test]
    fn below_min_clamped() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvGuard::set(ENV_CHANNEL_CAPACITY, OsStr::new("1"));
        let config = DiskCommitConfig::default();
        assert_eq!(config.channel_capacity, 8);
    }

    #[test]
    fn above_max_clamped() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvGuard::set(ENV_CHANNEL_CAPACITY, OsStr::new("100000"));
        let config = DiskCommitConfig::default();
        assert_eq!(config.channel_capacity, 4096);
    }

    #[test]
    fn garbage_falls_back_to_default() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvGuard::set(ENV_CHANNEL_CAPACITY, OsStr::new("not_a_number"));
        let config = DiskCommitConfig::default();
        assert_eq!(config.channel_capacity, DEFAULT_CHANNEL_CAPACITY);
    }

    #[test]
    fn negative_falls_back_to_default() {
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvGuard::set(ENV_CHANNEL_CAPACITY, OsStr::new("-8"));
        let config = DiskCommitConfig::default();
        assert_eq!(config.channel_capacity, DEFAULT_CHANNEL_CAPACITY);
    }
}

#[test]
fn config_io_uring_policy_disabled() {
    let config = DiskCommitConfig {
        io_uring_policy: fast_io::IoUringPolicy::Disabled,
        ..DiskCommitConfig::default()
    };
    assert_eq!(config.io_uring_policy, fast_io::IoUringPolicy::Disabled);
}

#[test]
fn config_io_uring_depth_default_is_none() {
    let config = DiskCommitConfig::default();
    assert_eq!(config.io_uring_depth, None);
}

#[test]
fn config_io_uring_depth_override() {
    let config = DiskCommitConfig {
        io_uring_depth: Some(256),
        ..DiskCommitConfig::default()
    };
    assert_eq!(config.io_uring_depth, Some(256));
}

#[test]
fn config_iocp_policy_disabled() {
    let config = DiskCommitConfig {
        iocp_policy: fast_io::IocpPolicy::Disabled,
        ..DiskCommitConfig::default()
    };
    assert_eq!(config.iocp_policy, fast_io::IocpPolicy::Disabled);
}

#[test]
fn spawn_with_iocp_disabled() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let config = DiskCommitConfig {
        iocp_policy: fast_io::IocpPolicy::Disabled,
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();
    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// EDG-PANIC.5 regression: `spawn_disk_thread` returns `io::Result` so a
/// `thread::Builder::spawn` failure (typically `EAGAIN`/`RLIMIT_NPROC`)
/// propagates to the receiver instead of aborting the process. The OS does
/// not let a unit test induce a spawn failure portably, so the test locks
/// in the signature shape: the call returns a typed result and the success
/// path yields a fully-formed handle.
#[test]
fn spawn_returns_io_result_handle() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let config = DiskCommitConfig::default();
    let result: std::io::Result<super::DiskThreadHandle> = spawn_disk_thread(config);
    let h = result.expect("spawn must succeed on a healthy runtime");
    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

#[test]
fn spawn_with_io_uring_disabled() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let config = DiskCommitConfig {
        io_uring_policy: fast_io::IoUringPolicy::Disabled,
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();
    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

#[test]
fn write_file_with_io_uring_auto_policy() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("io_uring_auto.dat");

    let config = DiskCommitConfig {
        io_uring_policy: fast_io::IoUringPolicy::Auto,
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 5,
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
        })))
        .unwrap();

    h.file_tx
        .send(FileMessage::Chunk(b"uring".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Commit {
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert_eq!(result.bytes_written, 5);
    assert_eq!(fs::read(&file_path).unwrap(), b"uring");

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

#[test]
fn device_target_inplace_commit_does_not_truncate() {
    // upstream: receiver.c:539 gates the in-place ftruncate on !IS_DEVICE, so
    // --write-devices writes into the device without ever truncating it (a
    // block/char device has no settable length; ftruncate would fail EINVAL).
    // A pre-populated regular file stands in for the device open path: with
    // is_device_target set, the committer must leave its length untouched and
    // only overwrite the leading bytes it received in place.
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("device_target.dat");
    fs::write(&file_path, vec![b'x'; 100]).unwrap();

    let h = spawn_disk_thread(DiskCommitConfig::default()).unwrap();
    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 5,
            file_entry_index: 0,
            checksum_verifier: None,
            is_device_target: true,
            is_inplace: true,
            one_inplace_target: None,
            append_offset: 0,
            xattr_list: None,
            xattr_basis: None,
            dest_mode_basis: None,
            file_entry: None,
            log_name: None,
        })))
        .unwrap();
    h.file_tx
        .send(FileMessage::Chunk(b"AAAAA".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Commit {
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert_eq!(result.bytes_written, 5);

    let contents = fs::read(&file_path).unwrap();
    assert_eq!(
        contents.len(),
        100,
        "device target must not be truncated to target_size"
    );
    assert_eq!(&contents[..5], b"AAAAA", "leading bytes written in place");
    assert_eq!(&contents[5..], &[b'x'; 95], "trailing bytes left intact");

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

#[test]
fn channel_capacity_default_passthrough() {
    let config = DiskCommitConfig::default();
    assert_eq!(config.effective_channel_capacity(), 128);
}

#[test]
fn channel_capacity_clamp_below_min() {
    let config = DiskCommitConfig {
        channel_capacity: 1,
        ..DiskCommitConfig::default()
    };
    assert_eq!(config.effective_channel_capacity(), 8);
}

#[test]
fn channel_capacity_clamp_above_max() {
    let config = DiskCommitConfig {
        channel_capacity: 10_000,
        ..DiskCommitConfig::default()
    };
    assert_eq!(config.effective_channel_capacity(), 4096);
}

#[test]
fn channel_capacity_within_range() {
    let config = DiskCommitConfig {
        channel_capacity: 256,
        ..DiskCommitConfig::default()
    };
    assert_eq!(config.effective_channel_capacity(), 256);
}

#[test]
fn channel_capacity_boundary_min() {
    let config = DiskCommitConfig {
        channel_capacity: 8,
        ..DiskCommitConfig::default()
    };
    assert_eq!(config.effective_channel_capacity(), 8);
}

#[test]
fn channel_capacity_boundary_max() {
    let config = DiskCommitConfig {
        channel_capacity: 4096,
        ..DiskCommitConfig::default()
    };
    assert_eq!(config.effective_channel_capacity(), 4096);
}

#[test]
fn spawn_with_custom_capacity() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let config = DiskCommitConfig {
        channel_capacity: 16,
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();
    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

#[test]
fn spawn_and_shutdown() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let h = spawn_disk_thread(DiskCommitConfig::default()).unwrap();
    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

#[test]
fn write_and_commit_file() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("output.dat");

    let h = spawn_disk_thread(DiskCommitConfig::default()).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 1024,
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
        })))
        .unwrap();

    h.file_tx
        .send(FileMessage::Chunk(b"hello world".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Commit {
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert_eq!(result.bytes_written, 11);
    assert_eq!(result.file_entry_index, 0);
    assert!(result.metadata_error.is_none());

    assert_eq!(fs::read(&file_path).unwrap(), b"hello world");

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// Sends matched basis blocks only, then aborts via `abort`, and asserts the
/// pre-existing destination survives untouched.
///
/// Shared by the abort paths because they all consult the same retention gate:
/// fixing one and leaving the siblings is exactly how this class of bug
/// survives a single-path regression test.
fn matched_only_abort_must_not_clobber_dest(
    name: &str,
    abort: impl FnOnce(&crate::disk_commit::DiskThreadHandle),
) {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join(name);

    // A complete, correct destination. The transfer below is a delta whose
    // tokens are ALL basis matches - no literal data is received.
    const ORIGINAL: &[u8] = b"COMPLETE-AND-CORRECT-DESTINATION";
    fs::write(&file_path, ORIGINAL).unwrap();

    let config = DiskCommitConfig {
        partial_mode: PartialMode::Partial,
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: ORIGINAL.len() as u64,
            file_entry_index: 0,
            checksum_verifier: None,
            is_device_target: false,
            // temp+rename, NOT in-place: the path where matched blocks are
            // still written, and the one that renames over the destination.
            is_inplace: false,
            one_inplace_target: None,
            append_offset: 0,
            xattr_list: None,
            xattr_basis: None,
            dest_mode_basis: None,
            file_entry: None,
            log_name: None,
        })))
        .unwrap();

    // Basis copies only. Enough bytes that any byte-count-based gate would fire.
    h.file_tx
        .send(FileMessage::MatchedChunk(b"COMPLETE-AND-".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::MatchedChunk(b"CORRECT-".to_vec()))
        .unwrap();

    abort(&h);

    assert_eq!(
        fs::read(&file_path).unwrap(),
        ORIGINAL,
        "a matched-block-only transfer received NO literal data, so upstream \
         unlinks the temp (cleanup.c:177, :218-219) and leaves the destination \
         intact; renaming a truncated basis copy over it destroys a good file",
    );
}

/// Interrupting a `--partial` delta transfer whose tokens are all basis matches
/// must leave the destination untouched.
///
/// WHY: upstream arms partial retention from `cleanup_got_literal`, set ONLY in
/// the literal branch (`receiver.c:426-437`); the matched branch at
/// `receiver.c:447+` deliberately never sets it. `cleanup.c:177` keeps the temp
/// only when that latch is set and `cleanup.c:218-219` unlinks it otherwise, so
/// "no literal data received" means the destination is never disturbed.
///
/// oc stood that latch in with a plain written-byte counter. Because a
/// temp+rename delta writes matched basis blocks through the same channel as
/// literal data, the counter went non-zero with zero literal bytes, and an
/// interrupted transfer renamed a partial basis copy over a complete file - a
/// silent data-loss bug on the most common delta shape there is (a large,
/// mostly-unchanged file).
#[test]
fn partial_matched_only_abort_preserves_destination() {
    matched_only_abort_must_not_clobber_dest("matched_abort.dat", |h| {
        h.file_tx
            .send(FileMessage::Abort {
                reason: "interrupted".into(),
            })
            .unwrap();
        assert!(h.result_rx.recv().unwrap().is_err());
    });
}

/// Shutdown-path sibling of [`partial_matched_only_abort_preserves_destination`].
#[test]
fn partial_matched_only_shutdown_preserves_destination() {
    matched_only_abort_must_not_clobber_dest("matched_shutdown.dat", |h| {
        h.file_tx.send(FileMessage::Shutdown).unwrap();
        // The disk thread finalises the in-flight file before exiting.
        let _ = h.result_rx.recv();
    });
}

/// Disconnect-path sibling of [`partial_matched_only_abort_preserves_destination`].
///
/// `process_file`'s loop head carries a THIRD copy of the matched-vs-literal
/// retention decision the `Abort` and `Shutdown` arms make: the
/// `file_rx.recv()` -> `Err` arm (`file_ops.rs`), taken when the network
/// thread's sender end drops WITHOUT an explicit `Abort`/`Shutdown` - e.g. the
/// sender unwound on a broken pipe. 402 keyed that arm on `literal_bytes` like
/// its siblings but shipped no regression test for it: the two tests above send
/// explicit messages and never exercise a raw disconnect. A revert of this one
/// arm to the old written-byte counter would leave both of them green while the
/// exact data-loss path returned - a matched-only `--partial` transfer whose
/// peer dies mid-file renames the truncated basis copy over the intact
/// destination. This test drops the sender to take that arm directly.
///
/// upstream: cleanup.c:177 gates retention on `cleanup_got_literal`, set only
/// in the literal branch (receiver.c:426-437); a disconnect with no literal
/// data unlinks the temp (cleanup.c:218-219) instead of renaming it into place.
#[test]
fn partial_matched_only_disconnect_preserves_destination() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("matched_disconnect.dat");

    // A complete, correct destination. The transfer below is a delta whose
    // tokens are ALL basis matches - no literal data is received.
    const ORIGINAL: &[u8] = b"COMPLETE-AND-CORRECT-DESTINATION";
    fs::write(&file_path, ORIGINAL).unwrap();

    let config = DiskCommitConfig {
        partial_mode: PartialMode::Partial,
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: ORIGINAL.len() as u64,
            file_entry_index: 0,
            checksum_verifier: None,
            is_device_target: false,
            // temp+rename, NOT in-place: the path that renames over the dest.
            is_inplace: false,
            one_inplace_target: None,
            append_offset: 0,
            xattr_list: None,
            xattr_basis: None,
            dest_mode_basis: None,
            file_entry: None,
            log_name: None,
        })))
        .unwrap();

    // Basis copies only. Enough bytes that any written-byte gate would fire.
    h.file_tx
        .send(FileMessage::MatchedChunk(b"COMPLETE-AND-".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::MatchedChunk(b"CORRECT-".to_vec()))
        .unwrap();

    // Block until both matched chunks are written: the disk thread recycles a
    // buffer only after `output.write_chunk`, so recovering both proves the
    // temp holds the basis prefix before the disconnect - the exact state that
    // makes a written-byte gate clobber the destination.
    h.buf_return_rx.recv().unwrap();
    h.buf_return_rx.recv().unwrap();

    // Drop the sender WITHOUT an Abort/Shutdown: the disk thread's next
    // `file_rx.recv()` returns `Err`, taking the disconnect retention arm.
    drop(h.file_tx);

    assert!(
        h.result_rx.recv().unwrap().is_err(),
        "a mid-file disconnect surfaces as an error result",
    );
    h.join_handle.join().unwrap();

    assert_eq!(
        fs::read(&file_path).unwrap(),
        ORIGINAL,
        "no literal data arrived, so the disconnect arm must unlink the temp \
         (cleanup.c:177, :218-219) and leave the complete destination intact; \
         renaming a truncated basis copy over it destroys a good file",
    );
}

/// Literal data MUST still be retained. The fix narrows the retention gate;
/// this pins that it was not narrowed to nothing - deleting the retention logic
/// outright would otherwise pass both tests above.
#[test]
fn partial_literal_data_is_still_retained_on_abort() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("literal_retained.dat");

    let config = DiskCommitConfig {
        partial_mode: PartialMode::Partial,
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 64,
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
        })))
        .unwrap();

    // A matched block FOLLOWED by literal data: the literal bytes arm the gate
    // even though the matched block alone must not.
    h.file_tx
        .send(FileMessage::MatchedChunk(b"basis-".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Chunk(b"literal".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Abort {
            reason: "interrupted".into(),
        })
        .unwrap();
    assert!(h.result_rx.recv().unwrap().is_err());

    assert!(
        file_path.exists(),
        "literal data was received, so upstream keeps the partial (cleanup.c:177)",
    );
    assert_eq!(fs::read(&file_path).unwrap(), b"basis-literal");

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// A `SkipMatched` message in an in-place update must SEEK past the matched
/// bytes, not rewrite them. This is upstream's `skip_matched()` optimization
/// (receiver.c:503-516 -> fileio.c:228-267): a block that already sits at its
/// destination offset is left untouched on disk while the write position still
/// advances so the following data lands at the correct offset.
///
/// WHY this matters: rewriting bytes that are already correct dirties clean
/// pages and issues a needless write, diverging from upstream's I/O profile.
/// The final file content must stay byte-identical to a full rewrite.
///
/// To observe "not rewritten" directly, the `SkipMatched` payload here
/// deliberately differs from the on-disk bytes: if the disk thread wrote the
/// payload (a bug) the first block would change; because it seeks, the original
/// on-disk bytes survive. The trailing `Chunk` proves the write cursor advanced
/// past the skipped block (it lands at offset 8, not 0).
#[test]
fn inplace_skip_matched_seeks_without_rewriting() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("inplace_skip.dat");

    // Pre-existing destination: block0 already correct, block1 to be replaced.
    fs::write(&file_path, b"AAAAAAAABBBBBBBB").unwrap();

    let h = spawn_disk_thread(DiskCommitConfig::default()).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 16,
            file_entry_index: 0,
            checksum_verifier: None,
            is_device_target: false,
            is_inplace: true,
            one_inplace_target: None,
            append_offset: 0,
            xattr_list: None,
            xattr_basis: None,
            dest_mode_basis: None,
            file_entry: None,
            log_name: None,
        })))
        .unwrap();

    // block0 matches at offset 0: seek past it. The probe payload differs from
    // the on-disk bytes so a stray write would be observable.
    h.file_tx
        .send(FileMessage::SkipMatched(b"XXXXXXXX".to_vec()))
        .unwrap();
    // block1 is new literal data written at the advanced offset (8).
    h.file_tx
        .send(FileMessage::Chunk(b"CCCCCCCC".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Commit {
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    // Both the skipped and the written block count toward the final size so the
    // in-place ftruncate (commit.rs) clips to the right length.
    assert_eq!(result.bytes_written, 16);
    // block0 preserved (seek, not rewrite); block1 overwritten at offset 8.
    assert_eq!(fs::read(&file_path).unwrap(), b"AAAAAAAACCCCCCCC");

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

#[test]
fn abort_cleans_up_temp_file() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("aborted.dat");

    let h = spawn_disk_thread(DiskCommitConfig::default()).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 100,
            file_entry_index: 1,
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
        })))
        .unwrap();

    h.file_tx
        .send(FileMessage::Chunk(b"partial".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Abort {
            reason: "test abort".into(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap();
    assert!(result.is_err());

    assert!(!file_path.exists());

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

#[test]
fn multiple_files_sequential() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let h = spawn_disk_thread(DiskCommitConfig::default()).unwrap();

    for i in 0..3 {
        let path = dir.path().join(format!("file{i}.dat"));
        let data = format!("content-{i}");

        h.file_tx
            .send(FileMessage::Begin(Box::new(BeginMessage {
                file_path: path.clone(),
                target_size: data.len() as u64,
                file_entry_index: i,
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
            })))
            .unwrap();

        h.file_tx
            .send(FileMessage::Chunk(data.into_bytes()))
            .unwrap();
        h.file_tx
            .send(FileMessage::Commit {
                expected_checksum: Default::default(),
            })
            .unwrap();

        let result = h.result_rx.recv().unwrap().unwrap();
        assert_eq!(result.file_entry_index, i);
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("content-{i}"));
    }

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

#[test]
fn channel_disconnect_stops_thread() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let h = spawn_disk_thread(DiskCommitConfig::default()).unwrap();
    drop(h.file_tx);

    h.join_handle.join().unwrap();

    assert!(matches!(
        h.result_rx.try_recv(),
        Err(TryRecvError::Disconnected)
    ));
}

#[test]
fn multi_chunk_file() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("multi_chunk.dat");

    let h = spawn_disk_thread(DiskCommitConfig::default()).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 300,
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
        })))
        .unwrap();

    h.file_tx.send(FileMessage::Chunk(b"aaa".to_vec())).unwrap();
    h.file_tx.send(FileMessage::Chunk(b"bbb".to_vec())).unwrap();
    h.file_tx.send(FileMessage::Chunk(b"ccc".to_vec())).unwrap();
    h.file_tx
        .send(FileMessage::Commit {
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert_eq!(result.bytes_written, 9);
    assert_eq!(fs::read(&file_path).unwrap(), b"aaabbbccc");

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

#[test]
fn buffer_recycling() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("recycle.dat");

    let h = spawn_disk_thread(DiskCommitConfig::default()).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path,
            target_size: 100,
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
        })))
        .unwrap();

    h.file_tx
        .send(FileMessage::Chunk(b"hello".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Chunk(b" world".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Commit {
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert_eq!(result.bytes_written, 11);

    // Disk thread should have returned 2 buffers for recycling.
    let recycled1 = h.buf_return_rx.recv().unwrap();
    let recycled2 = h.buf_return_rx.recv().unwrap();
    assert!(recycled1.capacity() >= 5);
    assert!(recycled2.capacity() >= 6);

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

#[test]
fn whole_file_coalesced() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("whole.dat");

    let h = spawn_disk_thread(DiskCommitConfig::default()).unwrap();

    h.file_tx
        .send(FileMessage::WholeFile {
            begin: Box::new(BeginMessage {
                file_path: file_path.clone(),
                target_size: 9,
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
            }),
            data: b"whole dat".to_vec(),
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert_eq!(result.bytes_written, 9);
    assert_eq!(result.file_entry_index, 0);
    assert!(result.metadata_error.is_none());
    assert_eq!(fs::read(&file_path).unwrap(), b"whole dat");

    // Buffer should be returned for recycling.
    let recycled = h.buf_return_rx.recv().unwrap();
    assert!(recycled.capacity() >= 9);

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// Verifies the io_uring rename dispatch in `commit_file`: the temp-file
/// rename must succeed regardless of whether io_uring handles it or the
/// `std::fs::rename` fallback does. This exercises the same path as
/// production remote transfers.
#[test]
fn commit_file_rename_via_io_uring_or_fallback() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("iouring_rename_commit.dat");

    let config = DiskCommitConfig {
        io_uring_policy: fast_io::IoUringPolicy::Auto,
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 14,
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
        })))
        .unwrap();

    h.file_tx
        .send(FileMessage::Chunk(b"rename content".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Commit {
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert_eq!(result.bytes_written, 14);

    assert!(file_path.exists());
    assert_eq!(fs::read(&file_path).unwrap(), b"rename content");

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// Verifies the io_uring rename works when replacing an existing destination.
#[test]
fn commit_file_rename_replaces_existing_via_io_uring_or_fallback() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("iouring_replace.dat");

    fs::write(&file_path, b"old content").unwrap();

    let config = DiskCommitConfig {
        io_uring_policy: fast_io::IoUringPolicy::Auto,
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 11,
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
        })))
        .unwrap();

    h.file_tx
        .send(FileMessage::Chunk(b"new content".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Commit {
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert_eq!(result.bytes_written, 11);
    assert_eq!(fs::read(&file_path).unwrap(), b"new content");

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// Verifies that with `delay_updates` enabled, the disk thread stages files
/// to `.~tmp~/<filename>` instead of renaming to the final destination.
/// The final rename is deferred to the receiver's phase 2 sweep.
///
/// upstream: receiver.c:1124-1150 - delay_updates stages to partial dir
#[test]
fn delay_updates_stages_to_partial_dir() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("delayed.dat");

    let config = delay_updates_config();
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 13,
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
        })))
        .unwrap();

    h.file_tx
        .send(FileMessage::Chunk(b"delayed write".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Commit {
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert_eq!(result.bytes_written, 13);

    // File should NOT be at the final path yet.
    assert!(
        !file_path.exists(),
        "final path should not exist when delay_updates is active"
    );

    // File should be staged in the .~tmp~ partial dir.
    let staging_path = dir.path().join(".~tmp~").join("delayed.dat");
    assert!(
        staging_path.exists(),
        "file should be staged at .~tmp~/<basename>"
    );
    assert_eq!(fs::read(&staging_path).unwrap(), b"delayed write");

    // CommitResult should report the delayed path.
    assert_eq!(
        result.delayed_path,
        Some(staging_path.clone()),
        "CommitResult must report the staging path"
    );

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();

    // Cleanup: remove .~tmp~ dir
    let _ = fs::remove_file(&staging_path);
    let _ = fs::remove_dir(dir.path().join(".~tmp~"));
}

/// A non-directory standing where the `--delay-updates` staging directory
/// belongs must be cleared, not reported as a failure.
///
/// upstream: util1.c:1738-1745 `handle_partial_dir()` lstats the name and,
/// when it exists and is not a directory, unlinks it before `do_mkdir_at`.
/// oc's `create_dir_all` returns `AlreadyExists` for that shape, and the `?`
/// turned an obstruction upstream clears into a failed transfer. Measured
/// against real rsync 3.5.0 over a daemon push with a regular file planted at
/// the staging name: upstream exits 0 and consumes the plant, oc exited 23.
#[test]
fn delay_updates_clears_a_non_directory_at_the_partial_dir() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("obstructed.dat");
    let staging_dir = dir.path().join(DELAY_UPDATES_PARTIAL_DIR);
    fs::write(&staging_dir, b"plant").unwrap();

    let h = spawn_disk_thread(delay_updates_config()).unwrap();
    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path,
            target_size: 13,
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
        })))
        .unwrap();
    h.file_tx
        .send(FileMessage::Chunk(b"delayed write".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Commit {
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result =
        h.result_rx.recv().unwrap().expect(
            "an obstructing non-directory must be cleared, not reported as a failed commit",
        );
    let staging_path = staging_dir.join("obstructed.dat");
    assert_eq!(
        result.delayed_path,
        Some(staging_path.clone()),
        "the entry must stage through the cleared partial dir"
    );
    assert!(
        staging_dir.is_dir(),
        "the planted file must be replaced by the staging directory"
    );
    assert_eq!(fs::read(&staging_path).unwrap(), b"delayed write");

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
    let _ = fs::remove_file(&staging_path);
    let _ = fs::remove_dir(&staging_dir);
}

/// Mode of the `--delay-updates` staging directory.
///
/// upstream: util1.c:1747 `handle_partial_dir()` creates it with
/// `do_mkdir_at(dir, 0700)`, and an existing directory is reused without a
/// chmod (`S_ISDIR` skips the mkdir). Oracle (3.5.1, umask 022): the staging
/// dir is 700 on local, push and pull; oc's network receiver made it 755.
#[cfg(unix)]
mod staging_dir_mode {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use super::*;

    fn commit_one(dest: &Path) {
        let h = spawn_disk_thread(delay_updates_config()).unwrap();
        h.file_tx
            .send(FileMessage::Begin(Box::new(BeginMessage {
                file_path: dest.join("staged.dat"),
                target_size: 4,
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
            })))
            .unwrap();
        h.file_tx
            .send(FileMessage::Chunk(b"data".to_vec()))
            .unwrap();
        h.file_tx
            .send(FileMessage::Commit {
                expected_checksum: Default::default(),
            })
            .unwrap();
        h.result_rx
            .recv()
            .unwrap()
            .expect("the delayed commit stages");
        h.file_tx.send(FileMessage::Shutdown).unwrap();
        h.join_handle.join().unwrap();
    }

    fn mode_of(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn delay_updates_creates_the_partial_dir_0700() {
        let _registry_lock = test_support::cleanup_registry_test_guard();
        let dir = test_support::create_tempdir();
        commit_one(dir.path());
        assert_eq!(
            mode_of(&dir.path().join(DELAY_UPDATES_PARTIAL_DIR)),
            0o700,
            "a new staging dir is private to the owner, whatever the umask leaves of 0777"
        );
    }

    /// Non-vacuity companion: a fix that chmods the staging dir after the
    /// create would also pass the pin above, but upstream leaves an existing
    /// directory's mode alone.
    #[test]
    fn delay_updates_keeps_an_existing_partial_dir_mode() {
        let _registry_lock = test_support::cleanup_registry_test_guard();
        let dir = test_support::create_tempdir();
        let staging_dir = dir.path().join(DELAY_UPDATES_PARTIAL_DIR);
        fs::create_dir(&staging_dir).unwrap();
        fs::set_permissions(&staging_dir, fs::Permissions::from_mode(0o751)).unwrap();
        commit_one(dir.path());
        assert_eq!(mode_of(&staging_dir), 0o751);
    }
}

/// Non-vacuity companion: clearing the obstruction must not clear a partial
/// directory that is already a directory.
///
/// Without this the pin above would also hold for an over-broad fix that
/// removed the name unconditionally (a `remove_dir_all`), which would destroy
/// partials retained from an earlier interrupted run - upstream reuses an
/// existing directory untouched (util1.c:1739, `S_ISDIR` skips the mkdir).
#[test]
fn delay_updates_reuses_an_existing_partial_dir_untouched() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("reuse.dat");
    let staging_dir = dir.path().join(DELAY_UPDATES_PARTIAL_DIR);
    fs::create_dir(&staging_dir).unwrap();
    let retained = staging_dir.join("retained-from-an-earlier-run.dat");
    fs::write(&retained, b"keep me").unwrap();

    let h = spawn_disk_thread(delay_updates_config()).unwrap();
    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path,
            target_size: 13,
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
        })))
        .unwrap();
    h.file_tx
        .send(FileMessage::Chunk(b"delayed write".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Commit {
            expected_checksum: Default::default(),
        })
        .unwrap();

    h.result_rx
        .recv()
        .unwrap()
        .expect("an existing partial dir is reused");
    assert_eq!(
        fs::read(&retained).unwrap(),
        b"keep me",
        "an existing partial dir must be reused, never cleared"
    );

    let staging_path = staging_dir.join("reuse.dat");
    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
    let _ = fs::remove_file(&staging_path);
    let _ = fs::remove_file(&retained);
    let _ = fs::remove_dir(&staging_dir);
}
/// Verifies that the coalesced WholeFile path also stages to `.~tmp~`
/// when `delay_updates` is enabled.
#[test]
fn delay_updates_whole_file_stages_to_partial_dir() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("whole_delayed.dat");

    let config = delay_updates_config();
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::WholeFile {
            begin: Box::new(BeginMessage {
                file_path: file_path.clone(),
                target_size: 14,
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
            }),
            data: b"whole delayed!".to_vec(),
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert_eq!(result.bytes_written, 14);
    assert!(
        !file_path.exists(),
        "final path should not exist with delay_updates"
    );

    let staging_path = dir.path().join(".~tmp~").join("whole_delayed.dat");
    assert!(staging_path.exists(), "file staged at .~tmp~/<basename>");
    assert_eq!(fs::read(&staging_path).unwrap(), b"whole delayed!");
    assert_eq!(result.delayed_path, Some(staging_path));

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// Verifies the whole-file path also uses the io_uring rename dispatch.
#[test]
fn whole_file_commit_via_io_uring_or_fallback() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("whole_iouring.dat");

    let config = DiskCommitConfig {
        io_uring_policy: fast_io::IoUringPolicy::Auto,
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::WholeFile {
            begin: Box::new(BeginMessage {
                file_path: file_path.clone(),
                target_size: 13,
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
            }),
            data: b"whole iouring".to_vec(),
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert_eq!(result.bytes_written, 13);
    assert_eq!(fs::read(&file_path).unwrap(), b"whole iouring");

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

#[test]
fn partial_mode_default_is_none() {
    let config = DiskCommitConfig::default();
    assert_eq!(config.partial_mode, PartialMode::None);
}

#[test]
fn partial_mode_partial_retains_file_on_shutdown() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("partial_shutdown.dat");

    let config = DiskCommitConfig {
        partial_mode: PartialMode::Partial,
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 100,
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
        })))
        .unwrap();

    h.file_tx
        .send(FileMessage::Chunk(b"partial data".to_vec()))
        .unwrap();
    h.file_tx.send(FileMessage::Shutdown).unwrap();

    let result = h.result_rx.recv().unwrap();
    assert!(result.is_err());

    // With PartialMode::Partial, the temp file should be renamed to dest.
    assert!(
        file_path.exists(),
        "partial file must be retained at destination on shutdown"
    );
    assert_eq!(fs::read(&file_path).unwrap(), b"partial data");

    // Drop the sender so the disk thread's recv() returns Err and exits.
    // The Shutdown above was consumed by process_file, not disk_thread_main.
    drop(h.file_tx);
    h.join_handle.join().unwrap();
}

#[test]
fn partial_mode_none_deletes_file_on_shutdown() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("no_partial_shutdown.dat");

    let config = DiskCommitConfig {
        partial_mode: PartialMode::None,
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 100,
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
        })))
        .unwrap();

    h.file_tx
        .send(FileMessage::Chunk(b"will be deleted".to_vec()))
        .unwrap();
    h.file_tx.send(FileMessage::Shutdown).unwrap();

    let result = h.result_rx.recv().unwrap();
    assert!(result.is_err());

    // With PartialMode::None, the temp file should be deleted.
    assert!(
        !file_path.exists(),
        "temp file must be deleted when partial mode is None"
    );

    // Drop the sender so the disk thread's recv() returns Err and exits.
    drop(h.file_tx);
    h.join_handle.join().unwrap();
}

#[test]
fn partial_mode_partial_retains_file_on_abort() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("partial_abort.dat");

    let config = DiskCommitConfig {
        partial_mode: PartialMode::Partial,
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 100,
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
        })))
        .unwrap();

    h.file_tx
        .send(FileMessage::Chunk(b"abort data".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Abort {
            reason: "test abort".into(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap();
    assert!(result.is_err());

    // With PartialMode::Partial, the temp file should be renamed to dest.
    assert!(
        file_path.exists(),
        "partial file must be retained at destination on abort"
    );
    assert_eq!(fs::read(&file_path).unwrap(), b"abort data");

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

#[test]
fn partial_mode_partial_dir_retains_file_in_directory() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("partial_dir_test.dat");
    let partial_dir = dir.path().join(".rsync-partial");

    let config = DiskCommitConfig {
        partial_mode: PartialMode::PartialDir(partial_dir.clone()),
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 100,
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
        })))
        .unwrap();

    h.file_tx
        .send(FileMessage::Chunk(b"partial dir data".to_vec()))
        .unwrap();
    h.file_tx.send(FileMessage::Shutdown).unwrap();

    let result = h.result_rx.recv().unwrap();
    assert!(result.is_err());

    // The temp file should be moved to partial-dir/filename.
    let partial_path = partial_dir.join("partial_dir_test.dat");
    assert!(
        partial_path.exists(),
        "partial file must be retained in partial directory"
    );
    assert_eq!(fs::read(&partial_path).unwrap(), b"partial dir data");
    // The original dest path should not exist.
    assert!(
        !file_path.exists(),
        "destination file must not exist when using partial-dir"
    );

    // Drop the sender so the disk thread's recv() returns Err and exits.
    drop(h.file_tx);
    h.join_handle.join().unwrap();
}

#[test]
fn partial_mode_no_retention_without_data() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("no_data_partial.dat");

    let config = DiskCommitConfig {
        partial_mode: PartialMode::Partial,
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    // Begin but send no chunks - upstream's got_literal would be false.
    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 100,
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
        })))
        .unwrap();

    h.file_tx.send(FileMessage::Shutdown).unwrap();

    let result = h.result_rx.recv().unwrap();
    assert!(result.is_err());

    // No data was written, so no partial retention.
    assert!(
        !file_path.exists(),
        "no partial retention without literal data"
    );

    // Drop the sender so the disk thread's recv() returns Err and exits.
    drop(h.file_tx);
    h.join_handle.join().unwrap();
}

#[test]
fn partial_mode_channel_disconnect_retains_file() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("disconnect_partial.dat");

    let config = DiskCommitConfig {
        partial_mode: PartialMode::Partial,
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 100,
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
        })))
        .unwrap();

    h.file_tx
        .send(FileMessage::Chunk(b"disconnect data".to_vec()))
        .unwrap();

    // Drop the sender to simulate channel disconnect.
    drop(h.file_tx);

    // The disk thread should exit and retain the partial file.
    h.join_handle.join().unwrap();

    assert!(
        file_path.exists(),
        "partial file must be retained on channel disconnect"
    );
    assert_eq!(fs::read(&file_path).unwrap(), b"disconnect data");
}

#[test]
fn partial_mode_relative_partial_dir() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let dest_dir = dir.path().join("dest");
    fs::create_dir(&dest_dir).unwrap();
    let file_path = dest_dir.join("relative_partial.dat");

    // Relative partial-dir: resolved relative to the file's parent directory.
    let config = DiskCommitConfig {
        partial_mode: PartialMode::PartialDir(std::path::PathBuf::from(".rsync-partial")),
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path,
            target_size: 100,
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
        })))
        .unwrap();

    h.file_tx
        .send(FileMessage::Chunk(b"relative partial".to_vec()))
        .unwrap();
    h.file_tx.send(FileMessage::Shutdown).unwrap();

    let result = h.result_rx.recv().unwrap();
    assert!(result.is_err());

    let partial_path = dest_dir.join(".rsync-partial").join("relative_partial.dat");
    assert!(
        partial_path.exists(),
        "partial file must be retained in relative partial directory"
    );
    assert_eq!(fs::read(&partial_path).unwrap(), b"relative partial");

    // Drop the sender so the disk thread's recv() returns Err and exits.
    drop(h.file_tx);
    h.join_handle.join().unwrap();
}

/// Verifies that the disk commit thread registers temp files with the global
/// `CleanupManager` during transfer, and that calling `cleanup()` removes
/// orphaned temp files from disk. This simulates the signal handler path
/// where a SIGINT/SIGTERM fires mid-transfer: the handler calls `cleanup()`
/// before exit, removing temp files that never reached the commit+rename step.
#[test]
fn cleanup_manager_removes_orphaned_temp_files_on_simulated_signal() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let manager = engine::CleanupManager::global();
    manager.reset_for_testing();

    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("orphan_cleanup.dat");

    let config = DiskCommitConfig::default();
    let h = spawn_disk_thread(config).unwrap();

    // Send Begin (creates temp file and registers it with CleanupManager)
    // and a Chunk so that data is written.
    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 1024,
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
        })))
        .unwrap();

    h.file_tx
        .send(FileMessage::Chunk(b"orphan data".to_vec()))
        .unwrap();

    // Wait for the buffer to be recycled - this proves the disk thread has
    // processed both Begin (creating + registering the temp file) and Chunk.
    let _recycled = h.buf_return_rx.recv().unwrap();

    // The temp file is now on disk and registered with CleanupManager.
    assert!(
        manager.temp_file_count() >= 1,
        "temp file must be registered with CleanupManager during active transfer"
    );

    // Find the orphaned temp file on disk. It follows the `.filename.XXXXXX`
    // naming convention in the same directory as the destination file.
    let parent = file_path.parent().unwrap();
    let orphans: Vec<_> = fs::read_dir(parent)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            let name = e.file_name();
            let s = name.to_string_lossy();
            s.starts_with(".orphan_cleanup.dat.")
        })
        .collect();
    assert!(
        !orphans.is_empty(),
        "temp file with .filename.XXXXXX pattern must exist on disk"
    );

    // Simulate SIGINT cleanup: call cleanup() directly, bypassing normal commit.
    manager.cleanup();

    // The orphaned temp file should be removed from disk.
    let remaining: Vec<_> = fs::read_dir(parent)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            let name = e.file_name();
            let s = name.to_string_lossy();
            s.starts_with(".orphan_cleanup.dat.")
        })
        .collect();
    assert!(
        remaining.is_empty(),
        "orphaned temp file must be removed after CleanupManager::cleanup()"
    );

    // The final destination should not exist (never committed).
    assert!(
        !file_path.exists(),
        "destination file must not exist - transfer was never committed"
    );

    // Drop sender to unblock the disk thread so it can exit.
    drop(h.file_tx);
    h.join_handle.join().unwrap();
}

/// Verifies that successfully committed files are unregistered from
/// `CleanupManager`, so a subsequent `cleanup()` call does not remove them.
/// This is the counterpart to the orphan test: committed files must survive.
#[test]
fn cleanup_manager_unregisters_on_successful_commit() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let manager = engine::CleanupManager::global();
    manager.reset_for_testing();

    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("committed_file.dat");

    let config = DiskCommitConfig::default();
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 13,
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
        })))
        .unwrap();

    h.file_tx
        .send(FileMessage::Chunk(b"committed dat".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Commit {
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert_eq!(result.bytes_written, 13);

    // After successful commit, the temp file is renamed to the final path
    // and unregistered from CleanupManager.
    assert_eq!(
        manager.temp_file_count(),
        0,
        "committed file must be unregistered from CleanupManager"
    );

    // Calling cleanup() should have no effect on the committed file.
    manager.cleanup();
    assert!(
        file_path.exists(),
        "committed file must survive CleanupManager::cleanup()"
    );
    assert_eq!(fs::read(&file_path).unwrap(), b"committed dat");

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// Verifies cleanup across multiple in-flight files: one committed, one
/// orphaned. Only the orphan should be removed by `cleanup()`.
#[test]
fn cleanup_manager_mixed_committed_and_orphaned_files() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let manager = engine::CleanupManager::global();
    manager.reset_for_testing();

    let dir = test_support::create_tempdir();
    let committed_path = dir.path().join("committed.dat");
    let orphan_path = dir.path().join("orphan.dat");

    let config = DiskCommitConfig::default();
    let h = spawn_disk_thread(config).unwrap();

    // File 1: commit successfully.
    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: committed_path.clone(),
            target_size: 4,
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
        })))
        .unwrap();
    h.file_tx
        .send(FileMessage::Chunk(b"good".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Commit {
            expected_checksum: Default::default(),
        })
        .unwrap();
    let result = h.result_rx.recv().unwrap().unwrap();
    assert_eq!(result.bytes_written, 4);

    // File 2: begin + chunk but no commit (will be orphaned).
    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: orphan_path.clone(),
            target_size: 1024,
            file_entry_index: 1,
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
        })))
        .unwrap();
    h.file_tx
        .send(FileMessage::Chunk(b"orphan".to_vec()))
        .unwrap();

    // Wait for the orphan chunk to be processed.
    let _recycled = h.buf_return_rx.recv().unwrap(); // committed file's buffer
    let _recycled = h.buf_return_rx.recv().unwrap(); // orphan file's buffer

    // At this point file 1 is committed (unregistered), file 2 is orphaned
    // (still registered). CleanupManager should have at least 1 entry.
    assert!(
        manager.temp_file_count() >= 1,
        "orphaned temp file must be registered"
    );

    // Verify the orphan temp file exists on disk.
    let parent = dir.path();
    let orphan_temps: Vec<_> = fs::read_dir(parent)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            let name = e.file_name();
            let s = name.to_string_lossy();
            s.starts_with(".orphan.dat.")
        })
        .collect();
    assert!(
        !orphan_temps.is_empty(),
        "orphan temp file must exist on disk before cleanup"
    );

    // Simulate signal: cleanup removes orphaned temp files.
    manager.cleanup();

    // Orphan temp file should be gone.
    let remaining: Vec<_> = fs::read_dir(parent)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            let name = e.file_name();
            let s = name.to_string_lossy();
            s.starts_with(".orphan.dat.")
        })
        .collect();
    assert!(
        remaining.is_empty(),
        "orphaned temp file must be removed after cleanup()"
    );

    // Committed file must survive.
    assert!(
        committed_path.exists(),
        "committed file must survive cleanup()"
    );
    assert_eq!(fs::read(&committed_path).unwrap(), b"good");

    // Orphan destination must not exist.
    assert!(
        !orphan_path.exists(),
        "orphan destination must not exist - never committed"
    );

    // Clean up: drop sender so disk thread exits.
    drop(h.file_tx);
    h.join_handle.join().unwrap();
}

/// Verifies that `WholeFile` (coalesced single-chunk path) also unregisters
/// from `CleanupManager` after commit, matching the chunked path behavior.
#[test]
fn cleanup_manager_whole_file_unregisters_on_commit() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let manager = engine::CleanupManager::global();
    manager.reset_for_testing();

    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("whole_cleanup.dat");

    let config = DiskCommitConfig::default();
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::WholeFile {
            begin: Box::new(BeginMessage {
                file_path: file_path.clone(),
                target_size: 10,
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
            }),
            data: b"whole file".to_vec(),
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert_eq!(result.bytes_written, 10);

    // After WholeFile commit, the temp file is unregistered.
    assert_eq!(
        manager.temp_file_count(),
        0,
        "WholeFile path must unregister from CleanupManager after commit"
    );

    // Cleanup must not affect the committed file.
    manager.cleanup();
    assert!(file_path.exists(), "committed file must survive cleanup()");
    assert_eq!(fs::read(&file_path).unwrap(), b"whole file");

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// Verifies that inplace writes (which skip temp+rename) do not register
/// with `CleanupManager`. Inplace writes go directly to the destination,
/// so there is no orphan temp file to clean up.
#[test]
fn cleanup_manager_inplace_skips_registration() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let manager = engine::CleanupManager::global();
    manager.reset_for_testing();

    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("inplace.dat");

    let config = DiskCommitConfig::default();
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path,
            target_size: 7,
            file_entry_index: 0,
            checksum_verifier: None,
            is_device_target: false,
            is_inplace: true,
            one_inplace_target: None,
            append_offset: 0,
            xattr_list: None,
            xattr_basis: None,
            dest_mode_basis: None,
            file_entry: None,
            log_name: None,
        })))
        .unwrap();
    h.file_tx
        .send(FileMessage::Chunk(b"inplace".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Commit {
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert_eq!(result.bytes_written, 7);

    // Inplace writes go directly to the destination - no temp file registration.
    assert_eq!(
        manager.temp_file_count(),
        0,
        "inplace writes must not register temp files with CleanupManager"
    );

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// #511 (data-loss regression): a mid-transfer error on an `--inplace`
/// transfer must LEAVE the pre-existing destination in place, never delete
/// it. The inplace path writes directly to the real destination (no
/// temp+rename), so the cleanup guard wraps the live dest. A prior
/// implementation dropped that guard on the error path, which unlinked the
/// user's destination - non-adversarial data loss from a network drop.
///
/// WHY it matters: upstream `receiver.c:1152` gates the destination unlink
/// on `!one_inplace`, so an interrupted inplace transfer never removes the
/// dest; the partial write stays (the documented `--inplace` risk the user
/// opted into). This test fails if the guard ever unlinks the inplace dest
/// again.
#[test]
fn inplace_abort_does_not_delete_existing_destination() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("inplace_abort_preexisting.dat");

    // Pre-existing destination the user must not lose.
    fs::write(&file_path, b"the user's existing data").unwrap();
    assert!(file_path.exists());

    let config = DiskCommitConfig::default();
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 100,
            file_entry_index: 0,
            checksum_verifier: None,
            is_device_target: false,
            is_inplace: true,
            one_inplace_target: None,
            append_offset: 0,
            xattr_list: None,
            xattr_basis: None,
            dest_mode_basis: None,
            file_entry: None,
            log_name: None,
        })))
        .unwrap();

    // Partial bytes land directly in the real destination (inplace).
    h.file_tx
        .send(FileMessage::Chunk(b"partial".to_vec()))
        .unwrap();

    // Simulate a mid-transfer error (network drop) via Abort.
    h.file_tx
        .send(FileMessage::Abort {
            reason: "simulated mid-transfer network drop".into(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap();
    assert!(result.is_err(), "abort must surface as an error");

    // The whole fix: the destination must still exist after the aborted
    // inplace transfer. Upstream leaves the partial write; we must not
    // delete the user's file.
    assert!(
        file_path.exists(),
        "inplace abort must NOT delete the pre-existing destination"
    );

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// #511 control: a mid-transfer abort on the default (non-inplace)
/// temp+rename path with `PartialMode::None` still discards the temp file,
/// so a pre-existing destination is left exactly as it was - untouched by
/// the failed new transfer. This proves the fix is scoped to the inplace
/// guard and does not weaken temp-file cleanup on the error path.
#[test]
fn non_inplace_abort_discards_temp_and_leaves_existing_dest() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("non_inplace_abort_preexisting.dat");

    // Pre-existing destination. A non-inplace transfer writes to a temp
    // file and only renames onto this dest on success, so an aborted new
    // transfer must leave it untouched.
    fs::write(&file_path, b"prior destination content").unwrap();

    let config = DiskCommitConfig {
        partial_mode: PartialMode::None,
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 100,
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
        })))
        .unwrap();

    h.file_tx
        .send(FileMessage::Chunk(b"new partial".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Abort {
            reason: "simulated mid-transfer network drop".into(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap();
    assert!(result.is_err());

    // The pre-existing destination is untouched: the temp file was discarded
    // and never renamed over it. The original content survives verbatim.
    assert!(
        file_path.exists(),
        "pre-existing destination must survive a failed non-inplace transfer"
    );
    assert_eq!(
        fs::read(&file_path).unwrap(),
        b"prior destination content",
        "pre-existing destination content must be untouched by the aborted temp transfer"
    );

    // No orphan temp file must remain in the destination directory.
    let leftover_temps: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".non_inplace_abort_preexisting.dat.")
        })
        .collect();
    assert!(
        leftover_temps.is_empty(),
        "aborted non-inplace transfer must discard its temp file"
    );

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// Verifies that aborting a multi-chunk transfer mid-stream with
/// `PartialMode::PartialDir` moves the partial file to the partial-dir,
/// not the final destination. The partial file should contain only the
/// data written before the abort.
///
/// upstream: cleanup.c:121-132 - handle_partial_dir() on abort
#[test]
fn partial_dir_abort_mid_stream_moves_to_partial_dir() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("mid_abort.dat");
    let partial_dir = dir.path().join(".rsync-part");

    let config = DiskCommitConfig {
        partial_mode: PartialMode::PartialDir(partial_dir.clone()),
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    // Begin a file that would be 300 bytes total.
    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 300,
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
        })))
        .unwrap();

    // Write two chunks, then abort before completing.
    h.file_tx
        .send(FileMessage::Chunk(b"first-chunk-".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Chunk(b"second-chunk-".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Abort {
            reason: "simulated mid-transfer kill".into(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap();
    assert!(result.is_err());

    // Partial file must be in the partial-dir, not at the destination.
    let partial_path = partial_dir.join("mid_abort.dat");
    assert!(
        partial_path.exists(),
        "partial file must be in partial-dir after abort"
    );
    assert!(
        !file_path.exists(),
        "destination must NOT have the file after abort with partial-dir"
    );

    // The partial file should have the data written before the abort.
    let content = fs::read(&partial_path).unwrap();
    assert_eq!(content, b"first-chunk-second-chunk-");
    assert!(
        !content.is_empty(),
        "partial file must contain data from written chunks"
    );

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// Verifies that a channel disconnect (simulating SIGKILL / connection drop)
/// during a transfer with `PartialMode::PartialDir` retains the partial
/// file in the partial-dir. The final destination must not exist.
///
/// upstream: cleanup.c - retain partial on unexpected disconnect
#[test]
fn partial_dir_channel_disconnect_moves_to_partial_dir() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("disconnect_dir.dat");
    let partial_dir = dir.path().join(".rsync-part");

    let config = DiskCommitConfig {
        partial_mode: PartialMode::PartialDir(partial_dir.clone()),
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 1024,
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
        })))
        .unwrap();

    h.file_tx
        .send(FileMessage::Chunk(b"data-before-kill".to_vec()))
        .unwrap();

    // Drop the sender to simulate a sudden connection loss / kill.
    drop(h.file_tx);
    h.join_handle.join().unwrap();

    let partial_path = partial_dir.join("disconnect_dir.dat");
    assert!(
        partial_path.exists(),
        "partial file must be in partial-dir after channel disconnect"
    );
    assert!(
        !file_path.exists(),
        "destination must NOT exist after channel disconnect with partial-dir"
    );
    assert_eq!(fs::read(&partial_path).unwrap(), b"data-before-kill");
}

/// Verifies that the partial-dir is auto-created when it does not exist
/// at interrupt time. upstream rsync's cleanup.c creates the directory
/// on demand via handle_partial_dir().
#[test]
fn partial_dir_auto_created_on_interrupt() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("autocreate.dat");
    let partial_dir = dir.path().join(".auto-partial");

    // The partial-dir does NOT exist yet.
    assert!(!partial_dir.exists());

    let config = DiskCommitConfig {
        partial_mode: PartialMode::PartialDir(partial_dir.clone()),
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 200,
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
        })))
        .unwrap();

    h.file_tx
        .send(FileMessage::Chunk(b"trigger-autocreate".to_vec()))
        .unwrap();
    h.file_tx.send(FileMessage::Shutdown).unwrap();

    let result = h.result_rx.recv().unwrap();
    assert!(result.is_err());

    // The partial-dir must have been created on demand.
    assert!(
        partial_dir.exists(),
        "partial-dir must be auto-created when it does not exist"
    );
    assert!(partial_dir.is_dir());

    let partial_path = partial_dir.join("autocreate.dat");
    assert!(
        partial_path.exists(),
        "partial file must be placed in the auto-created directory"
    );
    assert_eq!(fs::read(&partial_path).unwrap(), b"trigger-autocreate");

    // Destination must not exist.
    assert!(
        !file_path.exists(),
        "destination must NOT exist when using partial-dir"
    );

    drop(h.file_tx);
    h.join_handle.join().unwrap();
}

/// Verifies mid-stream interrupt with multiple chunks written: the partial
/// file in the partial-dir has a size between zero and the target, proving
/// it captured a true partial transfer.
#[test]
fn partial_dir_mid_stream_has_intermediate_size() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("midsize.dat");
    let partial_dir = dir.path().join(".rsync-part");

    let config = DiskCommitConfig {
        partial_mode: PartialMode::PartialDir(partial_dir.clone()),
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    let target_size: u64 = 1000;
    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size,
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
        })))
        .unwrap();

    // Write 3 chunks of 100 bytes each (300 of 1000 target).
    let chunk = vec![0xAB_u8; 100];
    for _ in 0..3 {
        h.file_tx.send(FileMessage::Chunk(chunk.clone())).unwrap();
    }

    h.file_tx
        .send(FileMessage::Abort {
            reason: "interrupt at 300/1000 bytes".into(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap();
    assert!(result.is_err());

    let partial_path = partial_dir.join("midsize.dat");
    assert!(partial_path.exists());

    let partial_size = fs::metadata(&partial_path).unwrap().len();
    assert!(
        partial_size > 0,
        "partial file must not be empty (got {partial_size} bytes)",
    );
    assert!(
        partial_size < target_size,
        "partial file ({partial_size} bytes) must be smaller than target ({target_size} bytes)",
    );
    assert_eq!(partial_size, 300);

    assert!(!file_path.exists(), "destination must not exist");

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// Verifies that the whole-file (coalesced) path does NOT retain a partial
/// when the transfer completes successfully - only interrupted transfers
/// use the partial-dir.
#[test]
fn partial_dir_whole_file_success_no_leftover_in_partial_dir() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("whole_ok.dat");
    let partial_dir = dir.path().join(".rsync-part");

    let config = DiskCommitConfig {
        partial_mode: PartialMode::PartialDir(partial_dir.clone()),
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::WholeFile {
            begin: Box::new(BeginMessage {
                file_path: file_path.clone(),
                target_size: 12,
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
            }),
            data: b"complete-dat".to_vec(),
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert_eq!(result.bytes_written, 12);

    // Destination should exist with full content.
    assert!(file_path.exists());
    assert_eq!(fs::read(&file_path).unwrap(), b"complete-dat");

    // No leftover in partial-dir (dir may or may not exist, but file must not).
    let would_be_partial = partial_dir.join("whole_ok.dat");
    assert!(
        !would_be_partial.exists(),
        "successful transfer must not leave a file in partial-dir"
    );

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// Verifies the constant matches the upstream rsync `.~tmp~` value.
#[test]
fn delay_updates_partial_dir_constant_matches_upstream() {
    assert_eq!(DELAY_UPDATES_PARTIAL_DIR, ".~tmp~");
}

/// Verifies that a partial file retained via `--partial` has its mtime
/// stamped to epoch 0. Upstream cleanup.c:193-197 does this so that a
/// subsequent `--update` run does not skip the partial file as "up to date".
#[test]
fn partial_mode_partial_stamps_mtime_zero_on_shutdown() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("partial_mtime_zero.dat");

    let config = DiskCommitConfig {
        partial_mode: PartialMode::Partial,
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 100,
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
        })))
        .unwrap();

    h.file_tx
        .send(FileMessage::Chunk(b"partial content".to_vec()))
        .unwrap();
    h.file_tx.send(FileMessage::Shutdown).unwrap();

    let result = h.result_rx.recv().unwrap();
    assert!(result.is_err());

    assert!(file_path.exists(), "partial file must be retained");
    assert_eq!(fs::read(&file_path).unwrap(), b"partial content");

    // The retained partial file must have mtime = Unix epoch (1970-01-01).
    let mtime = test_support::file_times::mtime_of(&fs::metadata(&file_path).unwrap());
    let unix_epoch = filetime::FileTime::from_unix_time(0, 0);
    assert_eq!(
        mtime, unix_epoch,
        "partial file mtime must be stamped to Unix epoch"
    );

    drop(h.file_tx);
    h.join_handle.join().unwrap();
}

/// Verifies that mtime=0 is also stamped on partial files retained via
/// abort (not just shutdown). Both interrupt paths go through
/// `retain_partial_file`.
#[test]
fn partial_mode_partial_stamps_mtime_zero_on_abort() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("partial_mtime_zero_abort.dat");

    let config = DiskCommitConfig {
        partial_mode: PartialMode::Partial,
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 100,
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
        })))
        .unwrap();

    h.file_tx
        .send(FileMessage::Chunk(b"abort partial".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Abort {
            reason: "test abort".into(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap();
    assert!(result.is_err());

    assert!(file_path.exists(), "partial file must be retained on abort");

    let mtime = test_support::file_times::mtime_of(&fs::metadata(&file_path).unwrap());
    let unix_epoch = filetime::FileTime::from_unix_time(0, 0);
    assert_eq!(
        mtime, unix_epoch,
        "partial file mtime must be stamped to Unix epoch on abort"
    );

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// Verifies that partial files retained via `--partial-dir` do NOT have
/// their mtime stamped to 0. Upstream only stamps mtime=0 for plain
/// `--partial` (cleanup.c:193-197), not `--partial-dir`.
#[test]
fn partial_mode_partial_dir_does_not_stamp_mtime_zero() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("partial_dir_mtime.dat");
    let partial_dir = dir.path().join(".rsync-partial");

    let config = DiskCommitConfig {
        partial_mode: PartialMode::PartialDir(partial_dir.clone()),
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path,
            target_size: 100,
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
        })))
        .unwrap();

    h.file_tx
        .send(FileMessage::Chunk(b"partial dir content".to_vec()))
        .unwrap();
    h.file_tx.send(FileMessage::Shutdown).unwrap();

    let result = h.result_rx.recv().unwrap();
    assert!(result.is_err());

    let partial_path = partial_dir.join("partial_dir_mtime.dat");
    assert!(
        partial_path.exists(),
        "partial file must exist in partial-dir"
    );

    // partial-dir files should NOT have mtime stamped to epoch.
    let mtime = test_support::file_times::mtime_of(&fs::metadata(&partial_path).unwrap());
    let unix_epoch = filetime::FileTime::from_unix_time(0, 0);
    assert_ne!(
        mtime, unix_epoch,
        "partial-dir files must not have mtime stamped to epoch"
    );

    drop(h.file_tx);
    h.join_handle.join().unwrap();
}

/// Verifies that mtime=0 is stamped on partial files retained via channel
/// disconnect (connection drop). This is another interrupt path that goes
/// through `retain_partial_file`.
#[test]
fn partial_mode_partial_stamps_mtime_zero_on_disconnect() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("partial_mtime_disconnect.dat");

    let config = DiskCommitConfig {
        partial_mode: PartialMode::Partial,
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 100,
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
        })))
        .unwrap();

    h.file_tx
        .send(FileMessage::Chunk(b"disconnect partial".to_vec()))
        .unwrap();

    // Drop sender to simulate channel disconnect.
    drop(h.file_tx);
    h.join_handle.join().unwrap();

    assert!(
        file_path.exists(),
        "partial file must be retained on disconnect"
    );

    let mtime = test_support::file_times::mtime_of(&fs::metadata(&file_path).unwrap());
    let unix_epoch = filetime::FileTime::from_unix_time(0, 0);
    assert_eq!(
        mtime, unix_epoch,
        "partial file mtime must be stamped to Unix epoch on disconnect"
    );
}

/// WHY: a NON-signal whole-file verify FAILURE that keeps the partial (plain
/// `--partial`, no `--partial-dir`) must leave the retained stub's recent
/// temp-creation mtime intact - it must NOT be reset to the epoch. Upstream
/// separates the two retention paths: the signal/abort cleanup
/// (`cleanup.c:193-199`) zeros the modtime, but the ordinary failed-verify keep
/// (`receiver.c:1145`) calls `finish_transfer(..., recv_ok, ...)` with
/// `recv_ok == 0`, which maps to `ATTRS_SKIP_MTIME` (`rsync.c:974-974`) and so
/// keeps the temp mtime. Stamping the epoch here (as oc previously did) is an
/// observable divergence: after a verify failure a `stat` shows 1970 vs
/// upstream's recent time, visible if the run aborts between the phase-1 failure
/// and the phase-2 redo, or on a final phase-2 verify failure. The epoch stamp
/// is asserted separately by the abort/disconnect/shutdown tests above.
#[test]
fn verify_failure_keeps_recent_mtime_on_plain_partial() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("verify_fail_partial.dat");

    let config = DiskCommitConfig {
        partial_mode: PartialMode::Partial,
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    let before = filetime::FileTime::now();

    let data = b"corrupt partial payload";
    h.file_tx
        .send(FileMessage::WholeFile {
            begin: Box::new(BeginMessage {
                file_path: file_path.clone(),
                target_size: data.len() as u64,
                file_entry_index: 0,
                checksum_verifier: Some(md5_verifier()),
                is_device_target: false,
                is_inplace: false,
                one_inplace_target: None,
                append_offset: 0,
                xattr_list: None,
                xattr_basis: None,
                dest_mode_basis: None,
                file_entry: None,
                log_name: None,
            }),
            data: data.to_vec(),
            // Sender's sum is for different bytes: forces a verify mismatch.
            expected_checksum: expected_md5(b"the good bytes"),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert!(
        result.computed_checksum.is_some(),
        "disk thread must still report the computed digest for redo bookkeeping"
    );
    assert!(
        result.delayed_path.is_none(),
        "a verification failure is never staged for the delay-updates sweep"
    );
    assert!(
        file_path.exists(),
        "plain --partial must retain the failed-verify stub at the destination"
    );

    let mtime = test_support::file_times::mtime_of(&fs::metadata(&file_path).unwrap());
    let unix_epoch = filetime::FileTime::from_unix_time(0, 0);
    assert_ne!(
        mtime, unix_epoch,
        "failed-verify keep must NOT reset the stub mtime to the epoch \
         (receiver.c:1145 ok_to_set_time=0 -> ATTRS_SKIP_MTIME keeps the temp mtime)"
    );
    assert!(
        mtime.unix_seconds() >= before.unix_seconds() - 5,
        "retained stub must keep a recent temp-creation mtime ({mtime:?}), not an old time"
    );

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// Verifies that when a transfer with `delay_updates` is interrupted via
/// Shutdown after some files have been committed, already-staged files remain
/// in `.~tmp~/` and are NOT renamed to their final destinations.
///
/// This mirrors upstream behavior: `handle_delayed_updates()` is never called
/// when the transfer is interrupted, so partially-transferred files stay in
/// the staging directory as valid partials for resume.
///
/// upstream: receiver.c:755-756 - handle_delayed_updates() only at phase 2
#[test]
fn delay_updates_interrupt_leaves_committed_files_in_staging() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();

    let config = delay_updates_config();
    let h = spawn_disk_thread(config).unwrap();

    // Commit file 1 successfully - it should be staged in .~tmp~/.
    let file1_path = dir.path().join("file1.dat");
    h.file_tx
        .send(FileMessage::WholeFile {
            begin: Box::new(BeginMessage {
                file_path: file1_path.clone(),
                target_size: 12,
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
            }),
            data: b"file1 staged".to_vec(),
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result1 = h.result_rx.recv().unwrap().unwrap();
    assert_eq!(result1.bytes_written, 12);
    assert!(result1.delayed_path.is_some());

    // Commit file 2 successfully - also staged.
    let file2_path = dir.path().join("file2.dat");
    h.file_tx
        .send(FileMessage::WholeFile {
            begin: Box::new(BeginMessage {
                file_path: file2_path.clone(),
                target_size: 12,
                file_entry_index: 1,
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
            }),
            data: b"file2 staged".to_vec(),
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result2 = h.result_rx.recv().unwrap().unwrap();
    assert_eq!(result2.bytes_written, 12);
    assert!(result2.delayed_path.is_some());

    // Simulate interrupt: send Shutdown instead of continuing the transfer.
    // The rename sweep (handle_delayed_updates) is never called.
    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();

    // Final paths must NOT exist - no rename sweep was performed.
    assert!(
        !file1_path.exists(),
        "file1 final path must not exist after interrupt"
    );
    assert!(
        !file2_path.exists(),
        "file2 final path must not exist after interrupt"
    );

    // Staging paths must still exist with correct content.
    let staging1 = dir.path().join(".~tmp~").join("file1.dat");
    let staging2 = dir.path().join(".~tmp~").join("file2.dat");
    assert!(
        staging1.exists(),
        "file1 must remain in .~tmp~/ after interrupt"
    );
    assert!(
        staging2.exists(),
        "file2 must remain in .~tmp~/ after interrupt"
    );
    assert_eq!(fs::read(&staging1).unwrap(), b"file1 staged");
    assert_eq!(fs::read(&staging2).unwrap(), b"file2 staged");
}

/// Verifies that when a file is mid-transfer (Begin + Chunk sent, no Commit)
/// and the disk thread receives Shutdown with `delay_updates`, the in-progress
/// file's temp file is cleaned up but any previously committed files remain
/// staged in `.~tmp~/`.
///
/// upstream: receiver.c:755 - handle_delayed_updates() only after successful
/// completion; interrupted transfers leave staged files for resume.
#[test]
fn delay_updates_interrupt_mid_file_retains_prior_staged_files() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();

    let config = delay_updates_config();
    let h = spawn_disk_thread(config).unwrap();

    // Commit file 1 successfully.
    let file1_path = dir.path().join("committed.dat");
    h.file_tx
        .send(FileMessage::WholeFile {
            begin: Box::new(BeginMessage {
                file_path: file1_path.clone(),
                target_size: 9,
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
            }),
            data: b"committed".to_vec(),
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result1 = h.result_rx.recv().unwrap().unwrap();
    assert_eq!(result1.bytes_written, 9);

    // Start file 2 but interrupt before Commit.
    let file2_path = dir.path().join("interrupted.dat");
    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file2_path.clone(),
            target_size: 100,
            file_entry_index: 1,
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
        })))
        .unwrap();

    h.file_tx
        .send(FileMessage::Chunk(b"partial".to_vec()))
        .unwrap();

    // Interrupt: Shutdown while file 2 is in progress.
    h.file_tx.send(FileMessage::Shutdown).unwrap();

    // The in-progress file returns an error.
    let result2 = h.result_rx.recv().unwrap();
    assert!(result2.is_err());

    h.join_handle.join().unwrap();

    // File 1 must remain staged in .~tmp~/.
    let staging1 = dir.path().join(".~tmp~").join("committed.dat");
    assert!(
        staging1.exists(),
        "previously committed file must remain staged after interrupt"
    );
    assert_eq!(fs::read(&staging1).unwrap(), b"committed");

    // Neither file should be at the final destination.
    assert!(!file1_path.exists(), "file1 must not be at final path");
    assert!(!file2_path.exists(), "file2 must not be at final path");
}

/// Verifies that the separation between "commit to staging" and "sweep to
/// final" is correct: after committing files with `delay_updates`, the disk
/// thread has only staged them; a manual `fs::rename` sweep confirms the
/// staged content is valid and complete. Without the sweep, files remain
/// as partials for resume.
///
/// upstream: receiver.c:746-783 - handle_delayed_updates() bulk rename
#[test]
fn delay_updates_manual_sweep_after_commit_moves_to_final() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();

    let config = delay_updates_config();
    let h = spawn_disk_thread(config).unwrap();

    // Commit two files.
    let file1_path = dir.path().join("sweep1.dat");
    h.file_tx
        .send(FileMessage::WholeFile {
            begin: Box::new(BeginMessage {
                file_path: file1_path.clone(),
                target_size: 6,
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
            }),
            data: b"sweep1".to_vec(),
            expected_checksum: Default::default(),
        })
        .unwrap();

    let r1 = h.result_rx.recv().unwrap().unwrap();

    let file2_path = dir.path().join("sweep2.dat");
    h.file_tx
        .send(FileMessage::WholeFile {
            begin: Box::new(BeginMessage {
                file_path: file2_path.clone(),
                target_size: 6,
                file_entry_index: 1,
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
            }),
            data: b"sweep2".to_vec(),
            expected_checksum: Default::default(),
        })
        .unwrap();

    let r2 = h.result_rx.recv().unwrap().unwrap();

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();

    // Before sweep: files in staging, not at final path.
    assert!(!file1_path.exists());
    assert!(!file2_path.exists());
    let staging1 = r1.delayed_path.unwrap();
    let staging2 = r2.delayed_path.unwrap();
    assert!(staging1.exists());
    assert!(staging2.exists());

    // Simulate the sweep manually (what handle_delayed_updates does).
    fs::rename(&staging1, &file1_path).unwrap();
    fs::rename(&staging2, &file2_path).unwrap();

    // After sweep: files at final path, staging paths removed.
    assert!(file1_path.exists());
    assert!(file2_path.exists());
    assert_eq!(fs::read(&file1_path).unwrap(), b"sweep1");
    assert_eq!(fs::read(&file2_path).unwrap(), b"sweep2");
    assert!(!staging1.exists());
    assert!(!staging2.exists());
}

/// Verifies that channel disconnect (simulating process crash) with
/// `delay_updates` leaves committed files in `.~tmp~/` staging directory.
///
/// upstream: when rsync is killed mid-transfer, the rename sweep never
/// runs and staged files persist for resume.
#[test]
fn delay_updates_channel_disconnect_preserves_staged_files() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();

    let config = delay_updates_config();
    let h = spawn_disk_thread(config).unwrap();

    // Commit a file successfully.
    let file_path = dir.path().join("disconnect.dat");
    h.file_tx
        .send(FileMessage::WholeFile {
            begin: Box::new(BeginMessage {
                file_path: file_path.clone(),
                target_size: 14,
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
            }),
            data: b"disconnect data".to_vec(),
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert!(result.delayed_path.is_some());

    // Drop the sender to simulate channel disconnect (crash).
    drop(h.file_tx);
    h.join_handle.join().unwrap();

    // File must NOT be at final path.
    assert!(
        !file_path.exists(),
        "final path must not exist after disconnect"
    );

    // File must remain staged.
    let staging = dir.path().join(".~tmp~").join("disconnect.dat");
    assert!(
        staging.exists(),
        "staged file must persist after channel disconnect"
    );
    assert_eq!(fs::read(&staging).unwrap(), b"disconnect data");
}

/// Verifies that committing a file through the pipelined disk thread with
/// `--backup` (default suffix) returns a [`crate::pipeline::messages::BackupNotice`]
/// on the [`crate::pipeline::messages::CommitResult`] when a pre-existing
/// destination file is renamed out of the way. This is the wire-transfer
/// equivalent of upstream `backup.test`'s line 27 invocation:
///
/// ```text
/// rsync -ai --info=backup --no-whole-file --backup '$fromdir/' '$todir/'
/// ```
///
/// Without the notice flowing back to the main thread, the upstream
/// `grep "backed up $fn to $fn~"` would never match because the disk
/// thread's `VerbosityConfig` is never seeded with the user's `--info=backup`.
#[test]
fn pipelined_backup_default_suffix_returns_destination_relative_notice() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let dest_dir = dir.path().to_path_buf();
    let file_path = dest_dir.join("payload.bin");
    fs::write(&file_path, b"pre-existing payload").unwrap();

    let config = DiskCommitConfig {
        dest_dir: Some(dest_dir.clone()),
        backup: Some(BackupConfig {
            dir_cache: Default::default(),
            dest_dir: dest_dir.clone(),
            backup_dir: None,
            suffix: OsString::from("~"),
        }),
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 5,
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
        })))
        .unwrap();
    h.file_tx
        .send(FileMessage::Chunk(b"fresh".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Commit {
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    let notice = result
        .backup_notice
        .expect("disk thread must report the backup notice on the CommitResult");
    assert_eq!(notice.original, std::path::PathBuf::from("payload.bin"));
    assert_eq!(notice.backup, std::path::PathBuf::from("payload.bin~"));

    let backup_path = dest_dir.join("payload.bin~");
    assert_eq!(fs::read(&backup_path).unwrap(), b"pre-existing payload");
    assert_eq!(fs::read(&file_path).unwrap(), b"fresh");

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// Verifies that committing a file with `--backup --backup-dir` reports the
/// backup destination-relative to `dest_dir` so the upstream
/// `backup.test` grep `backed up $fn to .*/$fn$` matches (line 43, 56).
/// Mirrors upstream:
///
/// ```text
/// rsync -ai --info=backup --no-whole-file --backup \
///     --backup-dir='$bakdir' '$fromdir/' '$todir/'
/// ```
#[test]
fn pipelined_backup_with_backup_dir_reports_destination_relative_paths() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let dest_dir = dir.path().join("todir");
    let backup_dir = dir.path().join("bakdir");
    fs::create_dir_all(&dest_dir).unwrap();
    fs::create_dir_all(&backup_dir).unwrap();

    let deep = dest_dir.join("deep");
    fs::create_dir_all(&deep).unwrap();
    let file_path = deep.join("name1");
    fs::write(&file_path, b"pre-existing content").unwrap();

    let config = DiskCommitConfig {
        dest_dir: Some(dest_dir.clone()),
        backup: Some(BackupConfig {
            dir_cache: Default::default(),
            dest_dir,
            backup_dir: Some(backup_dir.clone()),
            suffix: OsString::from("~"),
        }),
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 7,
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
        })))
        .unwrap();
    h.file_tx
        .send(FileMessage::Chunk(b"updated".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Commit {
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    let notice = result
        .backup_notice
        .expect("disk thread must report the backup notice when --backup-dir is set");
    // upstream: backup.c:975 emits paths relative to the destination root
    // for both `fname` and `buf`, matching upstream test grep
    // `backed up $fn to .*/$fn$`.
    assert_eq!(notice.original, std::path::PathBuf::from("deep/name1"));
    assert!(
        notice.backup.ends_with("deep/name1~"),
        "backup path must end with the original relative path; got {:?}",
        notice.backup
    );

    // Original was moved into the backup-dir tree (with the trailing suffix).
    let backup_path = backup_dir.join("deep/name1~");
    assert_eq!(fs::read(&backup_path).unwrap(), b"pre-existing content");
    // Destination now holds the new content.
    assert_eq!(fs::read(&file_path).unwrap(), b"updated");

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// Redo pass with `backup: None` must not create a backup even under inplace.
///
/// upstream: generator.c:3149 `make_backups = -make_backups` negates the flag
/// during the redo pass so the inplace pre-image copy is not repeated. If the
/// backup were re-taken, it would overwrite the good phase-1 backup with the
/// now-corrupted destination data - a data-loss bug.
///
/// This test simulates the redo scenario: the destination already has a backup
/// from phase 1, then a second inplace write (the redo) runs with `backup: None`.
/// The phase-1 backup must survive intact.
#[test]
fn inplace_redo_pass_does_not_overwrite_phase1_backup() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let dest_dir = dir.path().to_path_buf();
    let file_path = dest_dir.join("target.dat");
    let backup_path = dest_dir.join("target.dat~");

    // Phase 1 left behind: destination with corrupted data, backup with original.
    fs::write(&file_path, b"corrupted-in-place").unwrap();
    fs::write(&backup_path, b"original-pre-image").unwrap();

    // Redo pass: backup is None (pipeline.rs clears it for redo).
    let config = DiskCommitConfig {
        dest_dir: Some(dest_dir),
        backup: None,
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 12,
            file_entry_index: 0,
            checksum_verifier: None,
            is_device_target: false,
            is_inplace: true,
            one_inplace_target: None,
            append_offset: 0,
            xattr_list: None,
            xattr_basis: None,
            dest_mode_basis: None,
            file_entry: None,
            log_name: None,
        })))
        .unwrap();
    h.file_tx
        .send(FileMessage::Chunk(b"correct-data".to_vec()))
        .unwrap();
    h.file_tx
        .send(FileMessage::Commit {
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert_eq!(result.bytes_written, 12);
    assert!(
        result.backup_notice.is_none(),
        "redo pass must not produce a backup notice"
    );

    // Destination now holds the corrected data from the redo.
    assert_eq!(fs::read(&file_path).unwrap(), b"correct-data");
    // The phase-1 backup must be untouched - still the original pre-image.
    assert_eq!(
        fs::read(&backup_path).unwrap(),
        b"original-pre-image",
        "redo pass must not overwrite the phase-1 backup"
    );

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// Builds the expected whole-file checksum the disk thread verifies against,
/// using the same MD5 algorithm as [`md5_verifier`].
fn expected_md5(data: &[u8]) -> crate::pipeline::messages::ExpectedChecksum {
    use crate::delta_apply::ChecksumVerifier;
    let mut v = ChecksumVerifier::for_algorithm(protocol::ChecksumAlgorithm::MD5);
    v.update(data);
    let mut bytes = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
    let len = v.finalize_into(&mut bytes);
    crate::pipeline::messages::ExpectedChecksum { bytes, len }
}

/// A live MD5 verifier for the disk thread to hash received bytes into.
fn md5_verifier() -> crate::delta_apply::ChecksumVerifier {
    crate::delta_apply::ChecksumVerifier::for_algorithm(protocol::ChecksumAlgorithm::MD5)
}

/// WHY: a file whose whole-file checksum fails verification must NOT be renamed
/// over the destination. Upstream `receive_data()` returns `recv_ok = 0` on a
/// `memcmp` mismatch (receiver.c:561) and `recv_files()` then skips
/// `finish_transfer()` (receiver.c:1124), so a corrupted transfer never lands
/// at the destination. This pins the coalesced whole-file path.
#[test]
fn whole_file_checksum_mismatch_is_not_committed_to_dest() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("corrupt.dat");

    let h = spawn_disk_thread(DiskCommitConfig::default()).unwrap();

    let data = b"corrupt payload";
    h.file_tx
        .send(FileMessage::WholeFile {
            begin: Box::new(BeginMessage {
                file_path: file_path.clone(),
                target_size: data.len() as u64,
                file_entry_index: 0,
                checksum_verifier: Some(md5_verifier()),
                is_device_target: false,
                is_inplace: false,
                one_inplace_target: None,
                append_offset: 0,
                xattr_list: None,
                xattr_basis: None,
                dest_mode_basis: None,
                file_entry: None,
                log_name: None,
            }),
            data: data.to_vec(),
            // Sender's sum for entirely different bytes: forces a mismatch.
            expected_checksum: expected_md5(b"the good bytes"),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert_eq!(result.bytes_written, data.len() as u64);
    assert!(
        result.computed_checksum.is_some(),
        "disk thread must still report the computed digest for redo bookkeeping"
    );
    assert!(
        result.delayed_path.is_none(),
        "a verification failure is never staged for the delay-updates sweep"
    );
    assert!(
        !file_path.exists(),
        "checksum-failed file must NOT be committed to the destination"
    );

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// The happy-path counterpart: a matching whole-file checksum commits normally.
#[test]
fn whole_file_checksum_match_commits_to_dest() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("verified.dat");

    let h = spawn_disk_thread(DiskCommitConfig::default()).unwrap();

    let data = b"verified payload";
    h.file_tx
        .send(FileMessage::WholeFile {
            begin: Box::new(BeginMessage {
                file_path: file_path.clone(),
                target_size: data.len() as u64,
                file_entry_index: 0,
                checksum_verifier: Some(md5_verifier()),
                is_device_target: false,
                is_inplace: false,
                one_inplace_target: None,
                append_offset: 0,
                xattr_list: None,
                xattr_basis: None,
                dest_mode_basis: None,
                file_entry: None,
                log_name: None,
            }),
            data: data.to_vec(),
            expected_checksum: expected_md5(data),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert_eq!(result.bytes_written, data.len() as u64);
    assert!(result.metadata_error.is_none());
    assert_eq!(
        fs::read(&file_path).unwrap(),
        data,
        "a verified file must be committed to the destination"
    );

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// Same invariant for the multi-message chunked path (Begin + Chunk + Commit).
#[test]
fn chunked_checksum_mismatch_is_not_committed_to_dest() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("chunked_corrupt.dat");

    let h = spawn_disk_thread(DiskCommitConfig::default()).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: 6,
            file_entry_index: 0,
            checksum_verifier: Some(md5_verifier()),
            is_device_target: false,
            is_inplace: false,
            one_inplace_target: None,
            append_offset: 0,
            xattr_list: None,
            xattr_basis: None,
            dest_mode_basis: None,
            file_entry: None,
            log_name: None,
        })))
        .unwrap();
    h.file_tx.send(FileMessage::Chunk(b"aaa".to_vec())).unwrap();
    h.file_tx.send(FileMessage::Chunk(b"bbb".to_vec())).unwrap();
    h.file_tx
        .send(FileMessage::Commit {
            expected_checksum: expected_md5(b"not aaabbb"),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert_eq!(result.bytes_written, 6);
    assert!(
        !file_path.exists(),
        "checksum-failed chunked file must NOT be committed to the destination"
    );

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// The strongest form of the invariant: a corrupted update must leave a good
/// pre-existing destination file untouched. With temp+rename the failed temp
/// is discarded and the original never sees the rename.
#[test]
fn checksum_mismatch_leaves_preexisting_dest_untouched() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("existing.dat");
    fs::write(&file_path, b"original good data").unwrap();

    let h = spawn_disk_thread(DiskCommitConfig::default()).unwrap();

    let data = b"corrupt replacement";
    h.file_tx
        .send(FileMessage::WholeFile {
            begin: Box::new(BeginMessage {
                file_path: file_path.clone(),
                target_size: data.len() as u64,
                file_entry_index: 0,
                checksum_verifier: Some(md5_verifier()),
                is_device_target: false,
                is_inplace: false,
                one_inplace_target: None,
                append_offset: 0,
                xattr_list: None,
                xattr_basis: None,
                dest_mode_basis: None,
                file_entry: None,
                log_name: None,
            }),
            data: data.to_vec(),
            expected_checksum: expected_md5(b"a different payload"),
        })
        .unwrap();

    let _ = h.result_rx.recv().unwrap().unwrap();
    assert_eq!(
        fs::read(&file_path).unwrap(),
        b"original good data",
        "a checksum-failed update must not clobber the existing destination file"
    );

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// Backdated source mtime carried by every sparse regression file. Matches the
/// host reproduction (source files stamped to 2021-03-04 via `touch -d`).
const SPARSE_MTIME_SECS: i64 = 1_614_830_767;

/// Builds a `DiskCommitConfig` whose file list carries a single regular-file
/// entry stamped with [`SPARSE_MTIME_SECS`] and whose metadata options preserve
/// times, so the disk thread applies that mtime via `apply_file_metadata`
/// (upstream `set_file_attrs()` -> `set_modtime()`).
fn sparse_mtime_entry(size: u64) -> protocol::flist::FileEntry {
    let mut entry = protocol::flist::FileEntry::new_file(
        std::path::PathBuf::from("sparse_mtime.dat"),
        size,
        0o644,
    );
    entry.set_mtime(SPARSE_MTIME_SECS, 0);
    entry
}

fn sparse_mtime_config(sparse: bool, _size: u64) -> DiskCommitConfig {
    DiskCommitConfig {
        use_sparse: sparse,
        metadata_opts: Some(
            metadata::MetadataOptions::new()
                .preserve_permissions(true)
                .preserve_times(true),
        ),
        ..DiskCommitConfig::default()
    }
}

/// Reads the destination file's last-modification time in whole seconds.
fn dest_mtime_secs(path: &std::path::Path) -> i64 {
    test_support::file_times::mtime_of(&fs::metadata(path).unwrap()).unix_seconds()
}

/// A sparse payload: leading data, a large zero hole, then trailing data. The
/// interior zero run forces `SparseWriteState` to leave a hole so the commit
/// runs `finalize_sparse` (ftruncate + punch), the operation that used to
/// clobber the applied mtime.
fn sparse_payload() -> Vec<u8> {
    let mut data = Vec::new();
    data.extend_from_slice(b"HEAD");
    data.resize(data.len() + 64 * 1024, 0u8);
    data.extend_from_slice(b"TAIL");
    data
}

/// A sparse transfer over the pipelined (remote) receive path must still apply
/// the source mtime. `finalize_sparse` (set_len + punch_hole) runs before
/// `apply_file_metadata` on the temp+rename path, matching upstream ordering:
/// `fileio.c:50 sparse_end()` inside `receive_data()` precedes
/// `receiver.c` -> `finish_transfer()` -> `set_file_attrs()`. Regression for a
/// remote `-a --sparse` transfer leaving every destination mtime at wall clock.
#[test]
fn sparse_streaming_commit_preserves_source_mtime() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("sparse_stream.dat");

    let payload = sparse_payload();
    let size = payload.len() as u64;
    let h = spawn_disk_thread(sparse_mtime_config(true, size)).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: size,
            file_entry_index: 0,
            checksum_verifier: None,
            is_device_target: false,
            is_inplace: false,
            one_inplace_target: None,
            append_offset: 0,
            xattr_list: None,
            xattr_basis: None,
            dest_mode_basis: None,
            file_entry: Some(sparse_mtime_entry(size)),
            log_name: None,
        })))
        .unwrap();
    h.file_tx.send(FileMessage::Chunk(payload)).unwrap();
    h.file_tx
        .send(FileMessage::Commit {
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert!(result.metadata_error.is_none(), "metadata must apply");
    assert_eq!(
        fs::metadata(&file_path).unwrap().len(),
        size,
        "sparse finalize must truncate to the logical length"
    );
    assert_eq!(
        dest_mtime_secs(&file_path),
        SPARSE_MTIME_SECS,
        "sparse temp+rename commit must preserve the source mtime, not stamp wall clock"
    );

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// The coalesced whole-file path (`process_whole_file`) shares the sparse
/// finalize-before-metadata ordering fix and must likewise preserve the mtime.
#[test]
fn sparse_whole_file_commit_preserves_source_mtime() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("sparse_whole.dat");

    let payload = sparse_payload();
    let size = payload.len() as u64;
    let h = spawn_disk_thread(sparse_mtime_config(true, size)).unwrap();

    h.file_tx
        .send(FileMessage::WholeFile {
            begin: Box::new(BeginMessage {
                file_path: file_path.clone(),
                target_size: size,
                file_entry_index: 0,
                checksum_verifier: None,
                is_device_target: false,
                is_inplace: false,
                one_inplace_target: None,
                append_offset: 0,
                xattr_list: None,
                xattr_basis: None,
                dest_mode_basis: None,
                file_entry: Some(sparse_mtime_entry(size)),
                log_name: None,
            }),
            data: payload,
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert!(result.metadata_error.is_none(), "metadata must apply");
    assert_eq!(
        fs::metadata(&file_path).unwrap().len(),
        size,
        "sparse finalize must truncate to the logical length"
    );
    assert_eq!(
        dest_mtime_secs(&file_path),
        SPARSE_MTIME_SECS,
        "sparse whole-file commit must preserve the source mtime, not stamp wall clock"
    );

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// Control: the non-sparse pipelined path already preserved the mtime and must
/// keep doing so, guarding against a regression that would move the fix's cost
/// onto the common path.
#[test]
fn non_sparse_commit_preserves_source_mtime() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("non_sparse.dat");

    let payload = b"dense payload".to_vec();
    let size = payload.len() as u64;
    let h = spawn_disk_thread(sparse_mtime_config(false, size)).unwrap();

    h.file_tx
        .send(FileMessage::Begin(Box::new(BeginMessage {
            file_path: file_path.clone(),
            target_size: size,
            file_entry_index: 0,
            checksum_verifier: None,
            is_device_target: false,
            is_inplace: false,
            one_inplace_target: None,
            append_offset: 0,
            xattr_list: None,
            xattr_basis: None,
            dest_mode_basis: None,
            file_entry: Some(sparse_mtime_entry(size)),
            log_name: None,
        })))
        .unwrap();
    h.file_tx.send(FileMessage::Chunk(payload)).unwrap();
    h.file_tx
        .send(FileMessage::Commit {
            expected_checksum: Default::default(),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert!(result.metadata_error.is_none(), "metadata must apply");
    assert_eq!(
        dest_mtime_secs(&file_path),
        SPARSE_MTIME_SECS,
        "non-sparse commit must preserve the source mtime"
    );

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}
/// Streams a failing file then a good one through the disk thread and returns
/// one outcome per result: the bytes written, or the error kind.
///
/// The messages go from a separate thread while this one drains results, so a
/// disk thread that answers leftover messages one by one shows up as extra
/// results instead of blocking the test.
fn failing_file_then_good_file(
    config: DiskCommitConfig,
    failing: BeginMessage,
    chunk: Vec<u8>,
    next: std::path::PathBuf,
) -> Vec<Result<u64, std::io::ErrorKind>> {
    let h = spawn_disk_thread(config).unwrap();
    let file_tx = h.file_tx;
    let results = std::thread::scope(|scope| {
        scope.spawn(move || {
            let commit = || FileMessage::Commit {
                expected_checksum: Default::default(),
            };
            file_tx.send(FileMessage::Begin(Box::new(failing))).unwrap();
            for _ in 0..64 {
                file_tx.send(FileMessage::Chunk(chunk.clone())).unwrap();
            }
            file_tx.send(commit()).unwrap();
            file_tx
                .send(FileMessage::Begin(Box::new(BeginMessage {
                    file_path: next,
                    target_size: 4,
                    file_entry_index: 1,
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
                })))
                .unwrap();
            file_tx.send(FileMessage::Chunk(b"tail".to_vec())).unwrap();
            file_tx.send(commit()).unwrap();
            file_tx.send(FileMessage::Shutdown).unwrap();
        });
        std::iter::from_fn(|| h.result_rx.recv().ok()).collect::<Vec<_>>()
    });
    h.join_handle.join().unwrap();
    results
        .iter()
        .map(|r| {
            r.as_ref()
                .map(|c| c.bytes_written)
                .map_err(std::io::Error::kind)
        })
        .collect()
}

/// WHY: a disk error raised before a file's `Commit` must consume the rest of
/// that file's queued messages. Otherwise each leftover `Chunk` comes back as a
/// "message without Begin" error; in production the network thread keeps
/// sending while the disk thread blocks on the full result queue, and the
/// transfer stalls until the peer's idle timeout (the QUIC push stall). The
/// prefix read under `--append-verify` fails here because the destination is
/// shorter than the claimed append offset.
///
/// upstream: receiver.c:1398-1407 discards the failed file's data so the next
/// file starts on a clean stream. The error here is not a per-file commit
/// failure, so the receiver ends the run on it and the next file is drained
/// unwritten with the discard marker.
#[test]
fn setup_error_drains_the_files_remaining_messages() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let short = dir.path().join("short.dat");
    fs::write(&short, b"abc").unwrap();
    let config = DiskCommitConfig {
        append_verify: true,
        ..DiskCommitConfig::default()
    };
    let failing = BeginMessage {
        file_path: short,
        target_size: 4096,
        file_entry_index: 0,
        checksum_verifier: Some(md5_verifier()),
        is_device_target: false,
        is_inplace: true,
        one_inplace_target: None,
        append_offset: 1024,
        xattr_list: None,
        xattr_basis: None,
        dest_mode_basis: None,
        file_entry: None,
        log_name: None,
    };
    let next = dir.path().join("next.dat");
    let outcomes = failing_file_then_good_file(config, failing, vec![0u8; 16], next.clone());
    assert_eq!(
        outcomes,
        [
            Err(std::io::ErrorKind::UnexpectedEof),
            Err(std::io::ErrorKind::Other)
        ]
    );
    assert!(
        !next.exists(),
        "no file is written after a run-ending error"
    );
}

/// WHY: the same drain applies when a chunk write fails mid-file. `/dev/full`
/// rejects every write with ENOSPC, and chunks larger than the write buffer
/// force the failure inside the chunk loop rather than at the commit flush.
/// A failed write ends the run, so the next file is drained unwritten and
/// answered with the discard marker - not misread as orphan chunks.
///
/// upstream: receiver.c:690-692 - `write failed on`, exit_cleanup(RERR_FILEIO).
#[cfg(target_os = "linux")]
#[test]
fn chunk_write_error_drains_the_files_remaining_messages() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let config = DiskCommitConfig {
        io_uring_policy: fast_io::IoUringPolicy::Disabled,
        ..DiskCommitConfig::default()
    };
    let failing = BeginMessage {
        file_path: std::path::PathBuf::from("/dev/full"),
        target_size: 64 << 19,
        file_entry_index: 0,
        checksum_verifier: None,
        is_device_target: true,
        is_inplace: true,
        one_inplace_target: None,
        append_offset: 0,
        xattr_list: None,
        xattr_basis: None,
        dest_mode_basis: None,
        file_entry: None,
        log_name: None,
    };
    let next = dir.path().join("next.dat");
    let outcomes = failing_file_then_good_file(config, failing, vec![0u8; 1 << 19], next.clone());
    assert_eq!(
        outcomes,
        [
            Err(std::io::ErrorKind::StorageFull),
            Err(std::io::ErrorKind::Other)
        ]
    );
    assert!(
        !next.exists(),
        "no file is written after a fatal write error"
    );
}

#[derive(Default)]
struct NameRecorder(std::sync::Mutex<Vec<String>>);

impl logging::DiagnosticSink for NameRecorder {
    fn write(&self, event: &logging::Stamped<logging::DiagnosticEvent>) {
        if let logging::DiagnosticEvent::Info { message, .. } = event.value() {
            self.0.lock().unwrap().push(message.clone());
        }
    }
}

fn named_begin(file_path: std::path::PathBuf, name: &str) -> Box<BeginMessage> {
    Box::new(BeginMessage {
        file_path,
        target_size: 4,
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
        log_name: Some(name.to_owned()),
    })
}

/// A pull client names a file only once its output has opened, so a file
/// whose temp could not be created shows its mkstemp error and no name line.
/// Both disk-thread entry points (chunked and coalesced) must honour it.
/// upstream: receiver.c:1398-1410 (`continue` before `log_item()`).
#[test]
fn a_file_whose_temp_open_fails_is_not_named() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let missing = dir.path().join("no-such-dir");
    let context = logging::LogContext::new();
    let _session = logging::enter(std::sync::Arc::clone(&context));
    logging::apply_info_flag("name1").unwrap();
    let names = std::sync::Arc::new(NameRecorder::default());
    context.install_sink(names.clone());
    let h = spawn_disk_thread(DiskCommitConfig::default()).unwrap();

    for (parent, name) in [
        (&missing, "lost-chunked"),
        (&dir.path().to_path_buf(), "kept-chunked"),
    ] {
        h.file_tx
            .send(FileMessage::Begin(named_begin(parent.join(name), name)))
            .unwrap();
        h.file_tx
            .send(FileMessage::Chunk(b"data".to_vec()))
            .unwrap();
        h.file_tx
            .send(FileMessage::Commit {
                expected_checksum: Default::default(),
            })
            .unwrap();
        let result = h.result_rx.recv().unwrap();
        assert_eq!(result.is_ok(), name.starts_with("kept"), "{name}");
    }
    for (parent, name) in [
        (&missing, "lost-whole"),
        (&dir.path().to_path_buf(), "kept-whole"),
    ] {
        h.file_tx
            .send(FileMessage::WholeFile {
                begin: named_begin(parent.join(name), name),
                data: b"data".to_vec(),
                expected_checksum: Default::default(),
            })
            .unwrap();
        let result = h.result_rx.recv().unwrap();
        assert_eq!(result.is_ok(), name.starts_with("kept"), "{name}");
    }

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
    context.remove_sink();
    assert_eq!(*names.0.lock().unwrap(), ["kept-chunked", "kept-whole"]);
}

/// A `BeginMessage` for `path` with the given verifier, in-place flag and
/// file-list entry; every other field takes its plain-transfer default.
fn verify_begin(
    path: &std::path::Path,
    size: u64,
    is_inplace: bool,
    file_entry: Option<protocol::flist::FileEntry>,
) -> Box<BeginMessage> {
    Box::new(BeginMessage {
        file_path: path.to_path_buf(),
        target_size: size,
        file_entry_index: 0,
        checksum_verifier: Some(md5_verifier()),
        is_device_target: false,
        is_inplace,
        one_inplace_target: None,
        append_offset: 0,
        xattr_list: None,
        xattr_basis: None,
        dest_mode_basis: None,
        file_entry,
        log_name: None,
    })
}

/// A `--backup` config with the default `~` suffix rooted at `dest_dir`.
fn tilde_backup(dest_dir: &std::path::Path) -> Option<BackupConfig> {
    Some(BackupConfig {
        dir_cache: Default::default(),
        dest_dir: dest_dir.to_path_buf(),
        backup_dir: None,
        suffix: OsString::from("~"),
    })
}

/// WHY: under `--partial` (no partial-dir) a file that fails verification is
/// kept over the destination, which destroys the original unless it is backed
/// up first. Upstream keeps it through `finish_transfer(partialptr, ...,
/// !partial_dir)` (receiver.c:1478-1493), whose `overwriting_basis` argument is
/// true here, so `make_backup()` runs before the rename (rsync.c:956-959). The
/// redo pass then skips the backup (receiver.c:1023-1026) precisely because this
/// one was taken.
#[test]
fn verify_failure_under_plain_partial_backs_up_the_destination_first() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let dest_dir = dir.path().to_path_buf();
    let file_path = dest_dir.join("kept.dat");
    fs::write(&file_path, b"original destination").unwrap();

    let config = DiskCommitConfig {
        dest_dir: Some(dest_dir.clone()),
        partial_mode: PartialMode::Partial,
        backup: tilde_backup(&dest_dir),
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    let data = b"corrupt partial payload";
    h.file_tx
        .send(FileMessage::WholeFile {
            begin: verify_begin(&file_path, data.len() as u64, false, None),
            data: data.to_vec(),
            expected_checksum: expected_md5(b"the good bytes"),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    let notice = result
        .backup_notice
        .expect("keeping the partial over the destination must report its backup");
    assert_eq!(notice.backup, std::path::PathBuf::from("kept.dat~"));
    assert_eq!(
        fs::read(dest_dir.join("kept.dat~")).unwrap(),
        b"original destination",
        "the original must survive in the backup"
    );
    assert_eq!(
        fs::read(&file_path).unwrap(),
        data,
        "the partial is kept in place"
    );

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// WHY: with a partial-dir the failed file is moved aside and the destination
/// is untouched, so there is nothing to back up yet: upstream passes
/// `overwriting_basis = !partial_dir` = 0 (receiver.c:1486) and the backup is
/// left to the redo commit that does replace the destination.
#[test]
fn verify_failure_into_partial_dir_leaves_the_backup_to_the_redo() {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let dest_dir = dir.path().to_path_buf();
    let file_path = dest_dir.join("aside.dat");
    fs::write(&file_path, b"original destination").unwrap();

    let config = DiskCommitConfig {
        dest_dir: Some(dest_dir.clone()),
        partial_mode: PartialMode::PartialDir(std::path::PathBuf::from(".pd")),
        backup: tilde_backup(&dest_dir),
        ..DiskCommitConfig::default()
    };
    let h = spawn_disk_thread(config).unwrap();

    let data = b"corrupt partial payload";
    h.file_tx
        .send(FileMessage::WholeFile {
            begin: verify_begin(&file_path, data.len() as u64, false, None),
            data: data.to_vec(),
            expected_checksum: expected_md5(b"the good bytes"),
        })
        .unwrap();

    let result = h.result_rx.recv().unwrap().unwrap();
    assert!(result.backup_notice.is_none());
    assert!(!dest_dir.join("aside.dat~").exists());
    assert_eq!(fs::read(&file_path).unwrap(), b"original destination");

    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
}

/// Sends one in-place file through the streamed (`Begin`/`Chunk`/`Commit`) or
/// coalesced (`WholeFile`) path and returns the destination's mtime.
fn inplace_commit_mtime(whole_file: bool, expected: &[u8]) -> i64 {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("sparse_mtime.dat");
    let data = b"in-place payload";
    fs::write(&file_path, vec![b'x'; data.len()]).unwrap();
    let size = data.len() as u64;

    let h = spawn_disk_thread(sparse_mtime_config(false, size)).unwrap();
    let begin = verify_begin(&file_path, size, true, Some(sparse_mtime_entry(size)));
    if whole_file {
        h.file_tx
            .send(FileMessage::WholeFile {
                begin,
                data: data.to_vec(),
                expected_checksum: expected_md5(expected),
            })
            .unwrap();
    } else {
        h.file_tx.send(FileMessage::Begin(begin)).unwrap();
        h.file_tx.send(FileMessage::Chunk(data.to_vec())).unwrap();
        h.file_tx
            .send(FileMessage::Commit {
                expected_checksum: expected_md5(expected),
            })
            .unwrap();
    }
    let result = h.result_rx.recv().unwrap().unwrap();
    assert!(result.metadata_error.is_none());
    let mtime = dest_mtime_secs(&file_path);
    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
    mtime
}

/// WHY: an in-place file that fails verification holds damaged bytes at the
/// destination. Upstream's `finish_transfer()` sets its attributes with
/// `ATTRS_SKIP_MTIME` because `ok_to_set_time` is the file's `recv_ok`
/// (rsync.c:974-974, :1021-1021), so the file keeps the mtime of its writes. Had
/// it taken the sender's mtime, a run that ends before the redo would leave a
/// file a later quick check takes for up to date. A verified in-place file
/// still gets the sender's mtime.
#[test]
fn inplace_verify_failure_keeps_the_write_mtime() {
    for whole_file in [false, true] {
        assert_ne!(
            inplace_commit_mtime(whole_file, b"the good bytes"),
            SPARSE_MTIME_SECS,
            "whole_file={whole_file}: a failed in-place file must not get the sender's mtime"
        );
        assert_eq!(
            inplace_commit_mtime(whole_file, b"in-place payload"),
            SPARSE_MTIME_SECS,
            "whole_file={whole_file}: a verified in-place file gets the sender's mtime"
        );
    }
}

/// Appends `sent` after a kept 4-byte prefix through the streamed or
/// coalesced path, with the file list claiming `listed` bytes, and returns
/// the destination's contents.
fn append_commit(whole_file: bool, listed: u64, sent: &[u8]) -> Vec<u8> {
    let _registry_lock = test_support::cleanup_registry_test_guard();
    let dir = test_support::create_tempdir();
    let file_path = dir.path().join("appended.dat");
    fs::write(&file_path, b"KEEP").unwrap();

    let h = spawn_disk_thread(DiskCommitConfig::default()).unwrap();
    let mut begin = verify_begin(&file_path, listed, true, None);
    begin.append_offset = 4;
    if whole_file {
        h.file_tx
            .send(FileMessage::WholeFile {
                begin,
                data: sent.to_vec(),
                expected_checksum: expected_md5(sent),
            })
            .unwrap();
    } else {
        h.file_tx.send(FileMessage::Begin(begin)).unwrap();
        h.file_tx.send(FileMessage::Chunk(sent.to_vec())).unwrap();
        h.file_tx
            .send(FileMessage::Commit {
                expected_checksum: expected_md5(sent),
            })
            .unwrap();
    }
    h.result_rx.recv().unwrap().unwrap();
    h.file_tx.send(FileMessage::Shutdown).unwrap();
    h.join_handle.join().unwrap();
    fs::read(&file_path).unwrap()
}

/// WHY: the sender sends the file's size when it opens it, which differs from
/// the file-list length when the source changed in between (sender.c:878
/// `match_sums(..., st.st_size)`). Upstream truncates to the offset it
/// received to (receiver.c:700-704), so the destination holds exactly what
/// was sent and verified. Truncating to the file-list length instead cuts off
/// verified data from a grown source, or pads a shrunk one with zeros.
#[test]
fn append_truncates_to_the_received_length_not_the_listed_one() {
    for whole_file in [false, true] {
        assert_eq!(
            append_commit(whole_file, 10, b"grown-source"),
            b"KEEPgrown-source",
            "whole_file={whole_file}: a grown source keeps every received byte"
        );
        assert_eq!(
            append_commit(whole_file, 20, b"shrunk"),
            b"KEEPshrunk",
            "whole_file={whole_file}: a shrunk source is not padded to the listed length"
        );
    }
}
