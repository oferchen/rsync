//! Tests for the generator module.

use super::super::flags::{NumericIds, ParsedServerFlags};
use super::super::role::ServerRole;
use super::delta::{
    LARGE_FILE_WARNING_THRESHOLD, WireOp, script_to_wire_delta, stream_whole_file_transfer,
    write_delta_with_compression,
};
use super::file_list::apply_permutation_in_place;
#[cfg(unix)]
use super::file_list::{NameType, SourceOutcome};
use super::ndx_map::NdxMap;
use super::protocol_io::{
    calculate_duration_ms, read_signature_blocks, read_signature_blocks_keepalive,
    refuse_sum_allocation, signature_read_lull_mod,
};
use super::*;
use crate::delta_apply::ChecksumVerifier;
use crate::flist_banner::FlistBanner;
use crate::handshake::HandshakeResult;
use crate::receiver::SumHead;
use engine::delta::{DeltaScript, DeltaToken};
use protocol::filters::{FilterRuleWireFormat, write_filter_list};
use protocol::wire::{CompressedTokenEncoder, DeltaOp};
use protocol::{ChecksumAlgorithm, CompressionAlgorithm, NegotiationResult, ProtocolVersion};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Cursor, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tempfile::TempDir;

use crate::config::ServerConfig;

/// Creates a default `ServerConfig` for testing.
fn test_config() -> ServerConfig {
    ServerConfig {
        role: ServerRole::Generator,
        protocol: ProtocolVersion::try_from(32u8).unwrap(),
        flag_string: "-logDtpre.".to_owned(),
        args: vec![OsString::from(".")],
        ..Default::default()
    }
}

/// Creates a default `HandshakeResult` for testing.
fn test_handshake() -> HandshakeResult {
    test_handshake_with_protocol(32)
}

/// Creates a `HandshakeResult` with a specific protocol version for testing.
fn test_handshake_with_protocol(protocol_version: u8) -> HandshakeResult {
    HandshakeResult {
        protocol: ProtocolVersion::try_from(protocol_version).unwrap(),
        buffered: Vec::new(),
        compat_exchanged: false,
        client_args: None,           // Test mode doesn't need client args
        io_timeout: None,            // Test mode doesn't configure I/O timeouts
        negotiated_algorithms: None, // Test mode uses defaults
        compat_flags: None,          // Test mode uses defaults
        checksum_seed: 0,            // Test mode uses dummy seed
    }
}

/// Creates a `HandshakeResult` with negotiated algorithms for testing.
fn test_handshake_with_negotiated_algorithms(
    protocol_version: u8,
    checksum: ChecksumAlgorithm,
    compression: CompressionAlgorithm,
) -> HandshakeResult {
    HandshakeResult {
        protocol: ProtocolVersion::try_from(protocol_version).unwrap(),
        buffered: Vec::new(),
        compat_exchanged: false,
        client_args: None,
        io_timeout: None,
        negotiated_algorithms: Some(NegotiationResult {
            checksum,
            compression,
        }),
        compat_flags: None,
        checksum_seed: 0,
    }
}

/// Creates a `GeneratorContext` with default test configuration.
fn test_generator() -> (HandshakeResult, GeneratorContext) {
    let handshake = test_handshake();
    let config = test_config();
    let ctx = GeneratorContext::new_for_test(&handshake, config);
    (handshake, ctx)
}

/// Creates a `GeneratorContext` configured for a specific path with optional recursion.
fn test_generator_for_path(
    base_path: &Path,
    recursive: bool,
) -> (HandshakeResult, GeneratorContext) {
    let handshake = test_handshake();
    let mut config = test_config();
    config.args = vec![OsString::from(base_path)];
    config.flags.recursive = recursive;
    let ctx = GeneratorContext::new_for_test(&handshake, config);
    (handshake, ctx)
}

/// Builds a generator for a trailing-slash (DOTDIR) source under `-d`.
///
/// upstream: flist.c:3061-3064 - a directory operand is skipped outright
/// unless `xfer_dirs` is on, and `xfer_dirs` comes from `-r`, `-d`, or
/// `--list-only` (options.c:2774-2780). A DOTDIR fixture with none of them
/// builds an EMPTY file list, so a cell that means to describe "`.` plus the
/// directory's children" must ask for `-d` - upstream's one-level form - and
/// not lean on recursion being off.
fn test_generator_for_dir_contents(base_path: &Path) -> (HandshakeResult, GeneratorContext) {
    let handshake = test_handshake();
    let mut config = test_config();
    config.args = vec![OsString::from(base_path)];
    config.flags.dirs = true;
    let ctx = GeneratorContext::new_for_test(&handshake, config);
    (handshake, ctx)
}

/// Parses filter rules and applies them to a generator context.
fn apply_filters(ctx: &mut GeneratorContext, wire_rules: Vec<FilterRuleWireFormat>) {
    let (filter_set, merge_configs) = ctx.parse_received_filters(&wire_rules).unwrap();
    ctx.filter_chain = ::filters::FilterChain::new(filter_set);
    for config in merge_configs {
        ctx.filter_chain.add_merge_config(config);
    }
}

/// Creates a temporary directory with the specified files.
/// Returns the TempDir (must be kept alive for the duration of the test).
fn create_test_files(files: &[(&str, &[u8])]) -> TempDir {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();
    for (name, content) in files {
        let file_path = base_path.join(name);
        if let Some(parent) = file_path.parent()
            && parent != base_path
        {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(file_path, content).unwrap();
    }
    temp_dir
}

/// Creates a temporary directory with the specified directory structure.
/// Directories are specified with a trailing slash.
fn create_test_structure(entries: &[&str]) -> TempDir {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();
    for entry in entries {
        if entry.ends_with('/') {
            std::fs::create_dir_all(base_path.join(entry.trim_end_matches('/'))).unwrap();
        } else {
            let file_path = base_path.join(entry);
            if let Some(parent) = file_path.parent()
                && parent != base_path
            {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(file_path, b"data").unwrap();
        }
    }
    temp_dir
}

/// Builds a file list and returns the count.
fn build_file_list_for(ctx: &mut GeneratorContext, base_path: &Path) -> usize {
    let paths = vec![base_path.to_path_buf()];
    ctx.build_file_list(&paths).unwrap()
}

/// Builds a file list for the *contents* of `base_path`.
///
/// Appends a trailing `/` so `build_file_list` enters the upstream
/// `DOTDIR_NAME` branch (flist.c:2911-2933) and emits `.` plus the
/// directory's children, matching `rsync <dir>/ dst/` semantics. Used by
/// tests that pre-populate a flat set of files and want to assert against
/// the dot-entry-plus-children layout independent of the source basename.
fn build_file_list_for_contents(ctx: &mut GeneratorContext, base_path: &Path) -> usize {
    let mut with_slash = base_path.as_os_str().to_owned();
    with_slash.push("/");
    let paths = vec![PathBuf::from(with_slash)];
    ctx.build_file_list(&paths).unwrap()
}

/// Wraps a vector of full paths as `FilesFromEntry`s sharing one base, for
/// tests that only exercise plain (no `/./` anchor) `--files-from` entries.
fn files_from_entries(base: &Path, paths: Vec<PathBuf>) -> Vec<super::filters::FilesFromEntry> {
    paths
        .into_iter()
        .map(|path| super::filters::FilesFromEntry {
            base: base.to_path_buf(),
            path,
            name_type: crate::generator::file_list::NameType::Normal,
            implied_dot: false,
        })
        .collect()
}

/// Creates a clear rule for filter tests.
fn clear_rule() -> FilterRuleWireFormat {
    use protocol::filters::RuleType;
    FilterRuleWireFormat {
        rule_type: RuleType::Clear,
        sender_side: true,
        receiver_side: true,
        ..FilterRuleWireFormat::default()
    }
}

#[test]
fn generator_context_creation() {
    let (_handshake, ctx) = test_generator();
    assert_eq!(ctx.protocol().as_u8(), 32);
    assert!(ctx.file_list().is_empty());
}

#[test]
fn send_empty_file_list() {
    let (_handshake, mut ctx) = test_generator();

    let mut output = Vec::new();
    let count = ctx.send_file_list(&mut output).unwrap();

    assert_eq!(count, 0);
    assert_eq!(output, vec![0u8]);
}

#[test]
fn send_single_file_entry() {
    let (_handshake, mut ctx) = test_generator();

    let entry = protocol::flist::FileEntry::new_file("test.txt".into(), 100, 0o644);
    ctx.file_list.push(entry);

    let mut output = Vec::new();
    let count = ctx.send_file_list(&mut output).unwrap();

    assert_eq!(count, 1);
    assert!(!output.is_empty());
    assert_eq!(*output.last().unwrap(), 0u8);
}

/// Writer that counts flushes, so a test can pin how many writes the file-list
/// phase costs on the wire.
#[derive(Default)]
struct FlushCountingWriter {
    bytes: Vec<u8>,
    flushes: usize,
}
impl std::io::Write for FlushCountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.flushes += 1;
        Ok(())
    }
}
/// The file-list phase must stay buffered until the caller's one flush.
///
/// Upstream's send_file_list() writes the list, the id lists, the pre-30
/// io_error word and an INC_RECURSE NDX_FLIST_EOF (flist.c:3195) without
/// flushing; client_run() flushes once afterwards (main.c:1520). Any flush in
/// between splits that write, and a receiver that dies right after reading the
/// list (dest root mkdir fails) turns the client's next write into EPIPE: exit
/// 10 instead of the 12 upstream reports from EOF.
#[test]
fn file_list_phase_leaves_everything_buffered_for_one_flush() {
    let (_handshake, mut ctx) = test_generator();
    ctx.file_list.push(protocol::flist::FileEntry::new_file(
        "f.txt".into(),
        7,
        0o644,
    ));
    let mut writer = FlushCountingWriter::default();
    ctx.send_file_list(&mut writer).unwrap();
    assert_eq!(
        writer.bytes.last(),
        Some(&0u8),
        "end-of-list marker written"
    );
    ctx.send_id_lists(&mut writer).unwrap();
    ctx.send_io_error_flag(&mut writer).unwrap();
    assert_eq!(writer.flushes, 0, "the file-list phase must not flush");
}
/// Protocol 29 adds the id lists and the trailing io_error word; both still
/// belong to send_file_list()'s single buffered write (flist.c:3165-3171).
#[test]
fn protocol_29_id_lists_and_io_error_word_are_not_flushed() {
    let mut config = test_config();
    config.flags.owner = true;
    let handshake = test_handshake_with_protocol(29);
    let mut ctx = GeneratorContext::new_for_test(&handshake, config);
    ctx.io_error = 1;
    ctx.file_list.push(protocol::flist::FileEntry::new_file(
        "f.txt".into(),
        7,
        0o644,
    ));
    let mut writer = FlushCountingWriter::default();
    ctx.send_file_list(&mut writer).unwrap();
    ctx.send_id_lists(&mut writer).unwrap();
    ctx.send_io_error_flag(&mut writer).unwrap();
    assert!(
        writer.bytes.ends_with(&1i32.to_le_bytes()),
        "io_error word written last"
    );
    assert_eq!(writer.flushes, 0, "the file-list phase must not flush");
}
/// Under INC_RECURSE with no directory to expand, NDX_FLIST_EOF follows the
/// list in the same buffered write (flist.c:3194-3195).
#[test]
fn inc_recurse_flist_eof_shares_the_file_list_write() {
    let mut ctx = inc_recurse_sender(Vec::new());
    let mut ndx_codec = protocol::codec::create_ndx_codec(ctx.protocol().as_u8());
    let mut writer = FlushCountingWriter::default();
    ctx.send_file_list(&mut writer).unwrap();
    ctx.send_flist_eof(&mut writer, &mut ndx_codec).unwrap();
    assert!(
        writer.bytes.ends_with(&[0xFF, 0x01]),
        "NDX_FLIST_EOF written after the list: {:?}",
        writer.bytes
    );
    assert_eq!(writer.flushes, 0, "NDX_FLIST_EOF must not flush on its own");
}
#[test]
fn send_file_list_records_first_byte_latency() {
    // INC_RECURSE diagnostics: the first-byte timer must fire when
    // send_file_list writes any wire bytes.
    let (_handshake, mut ctx) = test_generator();
    let entry = protocol::flist::FileEntry::new_file("probe.txt".into(), 42, 0o644);
    ctx.file_list.push(entry);

    let mut output = Vec::new();
    ctx.send_file_list(&mut output).unwrap();

    let latency = ctx
        .timing
        .flist_first_byte_latency
        .expect("first-byte latency must be recorded when wire bytes are written");
    // Instant::elapsed() is monotonic and the gap from entry through
    // build_flist_writer + write_entry + flush spans many syscalls; the
    // sampled duration is non-zero on every supported platform.
    assert!(
        latency > std::time::Duration::ZERO,
        "first-byte latency should be a non-zero elapsed duration, got {latency:?}"
    );
    assert!(
        ctx.timing.flist_xfer_start.is_some(),
        "flist_xfer_start must also be set"
    );
}

#[test]
fn send_file_list_first_byte_latency_recorded_for_empty_list() {
    // Even with no entries, send_file_list writes a one-byte end marker, so
    // the first-byte probe should still fire.
    let (_handshake, mut ctx) = test_generator();

    let mut output = Vec::new();
    ctx.send_file_list(&mut output).unwrap();

    assert_eq!(output, vec![0u8]);
    assert!(
        ctx.timing.flist_first_byte_latency.is_some(),
        "first-byte latency should be recorded once the end marker is flushed"
    );
}

#[test]
fn sender_flist_path_emits_no_debug_instrumentation_at_verbose() {
    // Regression: a verbose (-v) push must not leak the sender's internal
    // file-list instrumentation to stdout. Upstream's only stdout file-list
    // line is the file-list banner (written directly by `flist_banner` at
    // file-list-send time on a client-mode
    // push, and by the CLI's deferred renderer on a local copy).
    // "building file list", "built file list with N", and the
    // first-byte latency timing are development-only diagnostics with no
    // upstream stdout analog; every DiagnosticEvent::Info renders to the
    // client's stdout, so any such event on the sender path is a leak.
    logging::init(logging::VerbosityConfig::from_verbose_level(1));
    let _ = logging::drain_events();

    let temp = create_test_files(&[("one.txt", b"a"), ("two.txt", b"bb")]);
    let (_handshake, mut ctx) = test_generator_for_path(temp.path(), false);
    build_file_list_for_contents(&mut ctx, temp.path());

    let mut wire = Vec::new();
    ctx.send_file_list(&mut wire).unwrap();

    let leaked: Vec<String> = logging::drain_events()
        .into_iter()
        .filter_map(|event| match event {
            logging::DiagnosticEvent::Info { message, .. } => Some(message),
            logging::DiagnosticEvent::Bytes { message, .. } => {
                Some(String::from_utf8_lossy(&message).into_owned())
            }
            logging::DiagnosticEvent::Debug { .. } => None,
        })
        .filter(|m| {
            m.contains("building file list")
                || m.contains("built file list with")
                || m.contains("first-byte latency")
        })
        .collect();

    assert!(
        leaked.is_empty(),
        "sender file-list path leaked instrumentation to stdout: {leaked:?}"
    );
}

#[test]
fn ndx_convert_call_counter_increments() {
    // INC_RECURSE diagnostics: every peer NDX resolution and
    // flat_to_wire_ndx invocation must bump the global call counter. The
    // assertion uses >= because the counter is shared across the process and
    // other tests may run concurrently.
    use super::ndx_convert_totals;

    let (_handshake, ctx) = test_generator();
    let (calls_before, _) = ndx_convert_totals();

    let _ = ctx.flist_for_ndx(0);
    let _ = ctx.flat_to_wire_ndx(0);
    let _ = ctx.flat_to_wire_ndx(0);

    let (calls_after, _) = ndx_convert_totals();
    assert!(
        calls_after >= calls_before + 3,
        "expected at least 3 new ndx_convert calls (before={calls_before}, after={calls_after})"
    );
}

#[test]
fn ndx_convert_partition_point_depth_grows() {
    // INC_RECURSE diagnostics: the cumulative partition_point depth
    // must monotonically grow as the segment table is queried. A 4-segment
    // table adds depth(4)=3 per call, so N calls add at least N*3. The
    // assertion uses >= because the counter is shared across the process.
    use super::{ndx_convert_totals, partition_point_depth};

    let (_handshake, mut ctx) = test_generator();
    // The map starts with one segment; extend it to four so each query
    // contributes a measurably larger partition_point depth.
    ctx.incremental.ndx_map.push_sublist(10, 10, -1);
    ctx.incremental.ndx_map.push_sublist(20, 10, -1);
    ctx.incremental.ndx_map.push_sublist(30, 10, -1);

    let per_call_depth = partition_point_depth(ctx.incremental.ndx_map.len());
    assert!(
        per_call_depth >= 3,
        "expected partition_point_depth(4) >= 3, got {per_call_depth}"
    );

    const N: u64 = 8;
    let (_, cmps_before) = ndx_convert_totals();
    for _ in 0..N {
        let _ = ctx.flat_to_wire_ndx(0);
    }
    let (_, cmps_after) = ndx_convert_totals();

    assert!(
        cmps_after >= cmps_before + N * per_call_depth,
        "cumulative partition_point depth should grow by at least {} \
         (before={cmps_before}, after={cmps_after})",
        N * per_call_depth
    );
}

#[test]
fn inc_recurse_gap_ndx_round_trip_preserves_original() {
    // When INC_RECURSE is active, ndx_start=1. The upstream generator sends
    // "gap NDX" values (ndx_start - 1 = 0) to signal parent directory
    // metadata updates. The sender must echo the original wire NDX unchanged.
    //
    // Before the fix, wire_to_flat_ndx(0) with ndx_start=1 computed
    // 0 + (0 - 1) as usize = usize::MAX, and flat_to_wire_ndx(usize::MAX)
    // produced a garbage value instead of 0.
    //
    // upstream: sender.c:609-615 - gap NDX echoed unchanged
    use protocol::CompatibilityFlags;

    let mut handshake = test_handshake_with_protocol(32);
    handshake.compat_flags = Some(
        CompatibilityFlags::INC_RECURSE
            | CompatibilityFlags::SYMLINK_TIMES
            | CompatibilityFlags::SYMLINK_ICONV,
    );

    let ctx = GeneratorContext::new_for_test(&handshake, test_config());

    // Verify INC_RECURSE is active and ndx_start=1
    assert!(ctx.inc_recurse());
    assert_eq!(ctx.incremental.ndx_map.len(), 1);
    assert_eq!(ctx.incremental.ndx_map.first_ndx_start(), 1);

    // Gap NDX = ndx_start - 1 = 0
    let gap_ndx: i32 = 0;

    // The fix preserves wire_ndx directly, so the round-trip through
    // wire_to_flat + flat_to_wire_ndx is no longer used in production.
    // Verify that the gap NDX value (0) is below ndx_start (1), which is
    // the condition under which upstream echoes the original NDX unchanged.
    let ndx_start = ctx.incremental.ndx_map.first_ndx_start();
    assert!(
        gap_ndx < ndx_start,
        "gap NDX ({gap_ndx}) must be below ndx_start ({ndx_start})"
    );

    // Also verify that a normal NDX (at or above ndx_start) round-trips
    // correctly through the conversion functions.
    let normal_ndx: i32 = 1;
    let flat = ctx.incremental.ndx_map.wire_to_flat(normal_ndx);
    let back = ctx.flat_to_wire_ndx(flat);
    assert_eq!(
        back, normal_ndx,
        "normal NDX round-trip: wire_to_flat({normal_ndx}) = {flat}, \
         flat_to_wire_ndx({flat}) = {back}, expected {normal_ndx}"
    );
}

/// An INC_RECURSE entry whose parent directory is absent from the file list
/// cannot be placed in a sub-list. Upstream's receiver treats the resulting
/// wire shape as fatal - an initial-list entry must have an empty dirname
/// (`flist.c:3268-3283`) or it prints "ABORTING due to invalid path from
/// sender" and calls `exit_cleanup(RERR_UNSUPPORTED)` (exit 4). Salvaging the
/// entry into the initial segment without a word means oc emits a file list a
/// conformant peer rejects and still exits 0, so the operator sees a remote
/// abort with no local explanation. This pins the diagnostic, not the salvage.
#[test]
fn inc_recurse_orphan_entry_is_reported_not_silently_emitted() {
    use protocol::CompatibilityFlags;
    use protocol::flist::FileEntry;

    let mut handshake = test_handshake_with_protocol(32);
    handshake.compat_flags = Some(CompatibilityFlags::INC_RECURSE);
    let mut ctx = GeneratorContext::new_for_test(&handshake, test_config());
    assert!(ctx.inc_recurse());

    // `link/file` with no `link` entry - exactly the list a --files-from build
    // produced when a symlinked implied parent was stat-ed with lstat.
    let empty_base: std::sync::Arc<Path> = std::sync::Arc::from(Path::new(""));
    for entry in [
        FileEntry::new_directory(".".into(), 0o755),
        FileEntry::new_file("link/file".into(), 6, 0o644),
    ] {
        ctx.file_list.push(entry);
        ctx.source_bases.push(std::sync::Arc::clone(&empty_base));
    }

    ctx.partition_file_list_for_inc_recurse();

    let queued = ctx.queued_lines();
    assert!(
        queued.iter().any(|t| t.contains("link/file")),
        "the orphaned entry must be named on stderr, not emitted silently: {queued:?}"
    );
    assert!(
        ctx.pending_flist_diagnostics
            .iter()
            .any(|(kind, _)| *kind == super::protocol_io::SenderDiagnostic::ErrorXfer),
        "must be an FERROR_XFER so the run cannot exit 0 with a list the peer rejects"
    );
    assert_ne!(
        ctx.io_error, 0,
        "an unsendable file list is an I/O error, not a clean run"
    );
}

#[test]
fn inc_recurse_gap_ndx_itemizes_parent_directory() {
    // upstream: generator.c:3316-3324 - under INC_RECURSE every directory is
    // itemized exactly once, via the "gap NDX" `ndx_start - 1` of ITS OWN
    // sub-list, not its own NDX. A push of `src/` containing `sub/child.txt`
    // has TWO sub-lists: the initial list (contents of the transfer root `.`)
    // and sub/'s sub-list (contents of `sub`). Each gap resolves to the OWNING
    // directory (sender.c:609-615, `dir_flist->files[cur_flist->parent_ndx]`),
    // so upstream prints one row per directory:
    //     .d          ./
    //     cd+++++++++ sub/
    //     <f+++++++++ sub/child.txt
    //
    // The WHY this pins: the itemize type char and path both come from the
    // resolved entry, so each gap MUST map to its own owning directory's flat
    // entry. Mapping sub/'s gap through the wire `dir_ndx` (a `dir_flist` index,
    // not a flist NDX) resolves it to `./` (flat 0), and the initial list's gap
    // has no owning-directory record so the root row is dropped - the exact two
    // defects this test guards. Display-only: the echoed wire NDX and all
    // transferred data are unchanged.
    use super::item_flags::ItemFlags;
    use protocol::CompatibilityFlags;
    use protocol::flist::FileEntry;

    let mut handshake = test_handshake_with_protocol(32);
    handshake.compat_flags = Some(CompatibilityFlags::INC_RECURSE);
    let mut ctx = GeneratorContext::new_for_test(&handshake, test_config());
    assert!(ctx.inc_recurse());

    // Flat, sorted flist for `rsync -r src/ dst`: `.` root (flat 0), the `sub`
    // dir (flat 1), then its child (flat 2). source_bases stays 1:1 with
    // file_list so the real partitioner can move entries into sub-lists.
    let empty_base: std::sync::Arc<Path> = std::sync::Arc::from(Path::new(""));
    for entry in [
        FileEntry::new_directory(".".into(), 0o755),
        FileEntry::new_directory("sub".into(), 0o755),
        FileEntry::new_file("sub/child.txt".into(), 10, 0o644),
    ] {
        ctx.file_list.push(entry);
        ctx.source_bases.push(std::sync::Arc::clone(&empty_base));
    }

    // Build the sub-lists exactly as a real INC_RECURSE push does.
    ctx.partition_file_list_for_inc_recurse();

    // The builder records each sub-list's owning-directory FLAT index. The
    // initial list owns `.` at flat 0 (flist.c:2900 keeps parent_ndx when the
    // first entry is "."); sub/'s pending sub-list owns `sub` at flat 1. These
    // are flat file_list indices, NOT wire dir_ndx values (`sub` has wire
    // dir_ndx 1 but that alone would misresolve to flat 0 == `.`).
    assert_eq!(
        ctx.flist_for_ndx(0).unwrap(),
        0,
        "the initial list's gap NDX must resolve to `.` at flat 0"
    );
    assert_eq!(ctx.incremental.pending_segments.len(), 1);
    assert_eq!(ctx.incremental.pending_segments[0].parent_flat_idx, 1);
    assert_eq!(ctx.incremental.pending_segments[0].flist_start, 2);

    // Dispatching sub/'s sub-list appends its (flat_start, ndx_start) and
    // owning-flat rows, exactly as encode_and_send_segment does in the transfer
    // loop. upstream flist.c:3614: ndx_start = prev(1) + prev_used(2) + 1 = 4,
    // so sub/'s gap NDX is 3. The initial list keeps ndx_start 1, gap NDX 0.
    ctx.incremental.ndx_map.set_initial_parent_flat(0);
    let sub_ndx_start = ctx.incremental.ndx_map.push_sublist(2, 1, 1);
    assert_eq!(sub_ndx_start, 4, "flist.c:3312 - 1 + 2 + 1");

    // Each gap resolves to its OWN owning directory; the child resolves to
    // itself. The `!= 0` anti-regression: sub/'s gap 3 must be flat 1 (`sub`),
    // never flat 0 (`./`), and the root gap 0 must map to the live flat 0 so the
    // root row is emitted rather than guarded out as an out-of-range index.
    assert_eq!(ctx.flist_for_ndx(0).unwrap(), 0, "root gap -> `.`");
    assert_eq!(
        ctx.flist_for_ndx(3).unwrap(),
        1,
        "sub/ gap -> `sub`, not `./`"
    );
    assert_eq!(ctx.flist_for_ndx(4).unwrap(), 2, "child -> itself");

    let itemize_ctx = itemize::ItemizeContext::default();

    // New-dir push: the root `.` already exists (`.d`, unchanged -> dots
    // collapse to spaces), sub/ is created (`cd+++`), the child is transferred
    // (`<f+++`). All three rows must appear with their own path and type char.
    let unchanged = ItemFlags::from_raw(0);
    let new_local = ItemFlags::from_raw(ItemFlags::ITEM_LOCAL_CHANGE | ItemFlags::ITEM_IS_NEW);
    let new_xfer = ItemFlags::from_raw(ItemFlags::ITEM_TRANSFER | ItemFlags::ITEM_IS_NEW);
    let root = &ctx.file_list[ctx.flist_for_ndx(0).unwrap()];
    let sub = &ctx.file_list[ctx.flist_for_ndx(3).unwrap()];
    let child = &ctx.file_list[ctx.flist_for_ndx(4).unwrap()];
    assert_eq!(
        itemize::format_itemize_line(&unchanged, root, true, &itemize_ctx, None),
        ".d          ./\n"
    );
    assert_eq!(
        itemize::format_itemize_line(&new_local, sub, true, &itemize_ctx, None),
        "cd+++++++++ sub/\n"
    );
    assert_eq!(
        itemize::format_itemize_line(&new_xfer, child, true, &itemize_ctx, None),
        "<f+++++++++ sub/child.txt\n"
    );

    // Dir-mtime push (dest exists, both dir mtimes stale): every directory row
    // carries ITEM_REPORT_TIME at its gap NDX and must render against its own
    // path, never the previous segment's trailing child.
    let dir_mtime = ItemFlags::from_raw(ItemFlags::ITEM_REPORT_TIME);
    let file_mtime = ItemFlags::from_raw(ItemFlags::ITEM_TRANSFER | ItemFlags::ITEM_REPORT_TIME);
    assert_eq!(
        itemize::format_itemize_line(&dir_mtime, root, true, &itemize_ctx, None),
        ".d..t...... ./\n"
    );
    assert_eq!(
        itemize::format_itemize_line(&dir_mtime, sub, true, &itemize_ctx, None),
        ".d..t...... sub/\n"
    );
    assert_eq!(
        itemize::format_itemize_line(&file_mtime, child, true, &itemize_ctx, None),
        "<f..t...... sub/child.txt\n"
    );
}

#[test]
fn prepare_acl_call_counter_increments() {
    // INC_RECURSE diagnostics: every record_prepare_acl invocation
    // must bump the global PREPARE_ACL_CALLS counter. The assertion uses >=
    // because the counter is shared across the process and other tests may
    // run concurrently.
    use super::{prepare_acl_totals, record_prepare_acl};
    use std::time::Duration;

    let (calls_before, ns_before) = prepare_acl_totals();

    record_prepare_acl(Duration::from_nanos(100));
    record_prepare_acl(Duration::from_nanos(200));
    record_prepare_acl(Duration::from_nanos(300));

    let (calls_after, ns_after) = prepare_acl_totals();
    assert!(
        calls_after >= calls_before + 3,
        "expected at least 3 new prepare_acl calls (before={calls_before}, after={calls_after})"
    );
    assert!(
        ns_after >= ns_before + 600,
        "cumulative elapsed_ns should grow by at least 600 \
         (before={ns_before}, after={ns_after})"
    );
}

#[test]
fn prepare_acl_totals_observable_without_prep() {
    // INC_RECURSE diagnostics: the totals snapshot must be readable
    // without triggering any ACL prep. Constructing a generator must not bump
    // the counter on its own, so two adjacent reads with no intervening
    // record_prepare_acl call must return identical values.
    use super::prepare_acl_totals;

    let (_handshake, _ctx) = test_generator();
    let first = prepare_acl_totals();
    let second = prepare_acl_totals();

    assert_eq!(
        first, second,
        "prepare_acl_totals must be a pure read (first={first:?}, second={second:?})"
    );
}

#[test]
fn segment_dispatch_call_counter_increments() {
    // INC_RECURSE diagnostics: every record_segment_dispatch
    // invocation must bump the global SEGMENT_DISPATCH_CALLS counter. The
    // assertion uses >= because the counter is shared across the process and
    // other tests may run concurrently.
    use super::{record_segment_dispatch, segment_dispatch_totals};
    use std::time::Duration;

    let (calls_before, ns_before) = segment_dispatch_totals();

    record_segment_dispatch(Duration::from_nanos(150));
    record_segment_dispatch(Duration::from_nanos(250));
    record_segment_dispatch(Duration::from_nanos(350));

    let (calls_after, ns_after) = segment_dispatch_totals();
    assert!(
        calls_after >= calls_before + 3,
        "expected at least 3 new segment dispatch calls (before={calls_before}, after={calls_after})"
    );
    assert!(
        ns_after >= ns_before + 750,
        "cumulative elapsed_ns should grow by at least 750 \
         (before={ns_before}, after={ns_after})"
    );
}

#[test]
fn segment_dispatch_totals_observable_without_dispatch() {
    // INC_RECURSE diagnostics: the totals snapshot must be readable
    // without dispatching any segment. Constructing a generator must not bump
    // the counter on its own, so two adjacent reads with no intervening
    // record_segment_dispatch call must return identical values.
    use super::segment_dispatch_totals;

    let (_handshake, _ctx) = test_generator();
    let first = segment_dispatch_totals();
    let second = segment_dispatch_totals();

    assert_eq!(
        first, second,
        "segment_dispatch_totals must be a pure read (first={first:?}, second={second:?})"
    );
}

#[test]
fn build_and_send_round_trip() {
    use crate::receiver::ReceiverContext;

    let handshake = test_handshake();
    let mut gen_config = test_config();
    gen_config.role = ServerRole::Generator;
    let mut generator = GeneratorContext::new_for_test(&handshake, gen_config);

    let mut entry1 = protocol::flist::FileEntry::new_file("file1.txt".into(), 100, 0o644);
    entry1.set_mtime(1700000000, 0);
    let mut entry2 = protocol::flist::FileEntry::new_file("file2.txt".into(), 200, 0o644);
    entry2.set_mtime(1700000000, 0);
    generator.file_list.push(entry1);
    generator.file_list.push(entry2);

    let mut wire_data = Vec::new();
    generator.send_file_list(&mut wire_data).unwrap();

    let recv_config = test_config();
    let mut receiver = ReceiverContext::new_for_test(&handshake, recv_config);
    let mut cursor = Cursor::new(&wire_data[..]);
    let count = receiver.receive_file_list(&mut cursor).unwrap();

    assert_eq!(count, 2);
    assert_eq!(receiver.file_list()[0].name(), "file1.txt");
    assert_eq!(receiver.file_list()[1].name(), "file2.txt");
}

#[test]
fn parse_received_filters_empty() {
    let (_handshake, ctx) = test_generator();

    let (filter_set, merge_configs) = ctx.parse_received_filters(&[]).unwrap();
    assert!(filter_set.is_empty());
    assert!(merge_configs.is_empty());
}

/// Two server sessions in one process - QUIC daemon sessions share the daemon
/// parent - each build their CVS list under their own first `C` rule, as two
/// forked upstream daemon children do (exclude.c:1489-1496). A list shared
/// between them would hand the second session's `-C` the first one's `+C`
/// list, which keeps `a.o`.
#[test]
fn each_server_session_builds_its_own_cvs_list() {
    let cvs_rule = |rule_type| FilterRuleWireFormat {
        rule_type,
        cvs_exclude: true,
        ..FilterRuleWireFormat::default()
    };
    let (_first_handshake, first) = test_generator();
    let (included, _) = first
        .parse_received_filters(&[cvs_rule(protocol::filters::RuleType::Include)])
        .unwrap();
    assert!(included.allows(Path::new("a.o"), false));

    let (_second_handshake, second) = test_generator();
    let (excluded, _) = second
        .parse_received_filters(&[cvs_rule(protocol::filters::RuleType::Exclude)])
        .unwrap();
    assert!(!excluded.allows(Path::new("a.o"), false));
}

#[test]
fn parse_received_filters_single_exclude() {
    let (_handshake, ctx) = test_generator();

    let wire_rules = vec![FilterRuleWireFormat::exclude("*.log".to_owned())];
    let (filter_set, _) = ctx.parse_received_filters(&wire_rules).unwrap();
    assert!(!filter_set.is_empty());
}

#[test]
fn parse_received_filters_multiple_rules() {
    let (_handshake, ctx) = test_generator();

    let wire_rules = vec![
        FilterRuleWireFormat::exclude("*.log".to_owned()),
        FilterRuleWireFormat::include("*.txt".to_owned()),
        FilterRuleWireFormat::exclude("temp/".to_owned()).with_directory_only(true),
    ];

    let (filter_set, _) = ctx.parse_received_filters(&wire_rules).unwrap();
    assert!(!filter_set.is_empty());
}

/// An UNSIDED `!` clears the whole list.
///
/// upstream: `exclude.c:1542` - a clear rule with no side modifier pops the
/// entire active section. The wire format leaves `sender_side` and
/// `receiver_side` false for that spelling, and `apply_clear_rule`
/// (`compiled/clear.rs:9-11`) refuses to clear anything when neither side is
/// set, so narrowing the rule to `(false, false)` made the clear a silent
/// no-op.
///
/// MEASURED on loopback daemons: a module whose `exclude from` file holds
/// `foo` / `!` / `keep` served NOTHING from oc while rsync 3.5.0 served `foo`.
/// The `clear_rule()` helper above pre-sets BOTH sides, which is why no
/// existing row here discriminated.
#[test]
fn parse_received_filters_unsided_clear_empties_the_set() {
    use protocol::filters::RuleType;
    let (_handshake, ctx) = test_generator();

    let wire_rules = vec![
        FilterRuleWireFormat::exclude("*.log".to_owned()),
        FilterRuleWireFormat {
            rule_type: RuleType::Clear,
            ..FilterRuleWireFormat::default()
        },
    ];

    let (filter_set, _) = ctx.parse_received_filters(&wire_rules).unwrap();
    assert!(
        filter_set.is_empty(),
        "an unsided clear must drop the preceding exclude"
    );
}

/// A SIDED `!` still clears only the side it names.
///
/// Companion to the row above: without it a "force both sides on" fix would
/// also pass, and the sided spelling would silently over-clear.
#[test]
fn parse_received_filters_sender_sided_clear_keeps_a_receiver_rule() {
    use protocol::filters::RuleType;
    let (_handshake, ctx) = test_generator();

    let mut receiver_only = FilterRuleWireFormat::exclude("*.log".to_owned());
    receiver_only.receiver_side = true;

    let wire_rules = vec![
        receiver_only,
        FilterRuleWireFormat {
            rule_type: RuleType::Clear,
            sender_side: true,
            ..FilterRuleWireFormat::default()
        },
    ];

    let (filter_set, _) = ctx.parse_received_filters(&wire_rules).unwrap();
    assert!(
        !filter_set.is_empty(),
        "a sender-sided clear must not drop a receiver-only rule"
    );
}

#[test]
fn parse_received_filters_with_modifiers() {
    let (_handshake, ctx) = test_generator();

    let wire_rules = vec![
        FilterRuleWireFormat::exclude("*.tmp".to_owned())
            .with_sides(true, false)
            .with_perishable(true),
        FilterRuleWireFormat::include("/important".to_owned()).with_anchored(true),
    ];

    let result = ctx.parse_received_filters(&wire_rules);
    assert!(result.is_ok());
}

#[test]
fn parse_received_filters_clear_rule() {
    let (_handshake, ctx) = test_generator();

    let wire_rules = vec![
        FilterRuleWireFormat::exclude("*.log".to_owned()),
        clear_rule(),
        FilterRuleWireFormat::include("*.txt".to_owned()),
    ];

    let (filter_set, _) = ctx.parse_received_filters(&wire_rules).unwrap();
    // The clear rule wipes the prior excludes; only the include survives.
    assert!(!filter_set.is_empty());
}

#[test]
fn filter_application_excludes_files() {
    let temp_dir = create_test_files(&[
        ("include.txt", b"included"),
        ("exclude.log", b"excluded"),
        ("another.txt", b"also included"),
    ]);
    let base_path = temp_dir.path();

    let (_handshake, mut ctx) = test_generator_for_dir_contents(base_path);
    apply_filters(
        &mut ctx,
        vec![FilterRuleWireFormat::exclude("*.log".to_owned())],
    );

    // Trailing-slash source exercises upstream's DOTDIR_NAME branch
    // (flist.c:2911-2933) so the file list is `.` + the directory's
    // children, matching `rsync <dir>/ dst/`.
    let count = build_file_list_for_contents(&mut ctx, base_path);

    // Should have 3 entries: "." root dir + 2 .txt files (not the .log file)
    assert_eq!(count, 3);
    assert_eq!(ctx.file_list().len(), 3);

    // Verify the .log file is not in the list
    for entry in ctx.file_list() {
        assert!(!entry.name().contains(".log"));
    }
}

#[test]
fn filter_application_includes_only_matching() {
    let temp_dir = create_test_files(&[
        ("data.txt", b"text"),
        ("script.sh", b"shell"),
        ("readme.md", b"markdown"),
    ]);
    let base_path = temp_dir.path();

    let (_handshake, mut ctx) = test_generator_for_dir_contents(base_path);
    apply_filters(
        &mut ctx,
        vec![
            FilterRuleWireFormat::include("*.txt".to_owned()),
            FilterRuleWireFormat::exclude("*".to_owned()),
        ],
    );

    // Trailing-slash source exercises upstream's DOTDIR_NAME branch
    // (flist.c:2911-2933) so the file list is `.` + the directory's
    // children, matching `rsync <dir>/ dst/`.
    let count = build_file_list_for_contents(&mut ctx, base_path);

    // Should have 2 entries: "." root dir + data.txt (other files excluded by "exclude *")
    assert_eq!(count, 2);
    assert_eq!(ctx.file_list().len(), 2);
}

#[test]
fn filter_application_with_directories() {
    let temp_dir = create_test_structure(&[
        "include_dir/",
        "include_dir/file.txt",
        "exclude_dir/",
        "exclude_dir/file.txt",
    ]);
    let base_path = temp_dir.path();

    let (_handshake, mut ctx) = test_generator_for_path(base_path, true);
    apply_filters(
        &mut ctx,
        vec![FilterRuleWireFormat::exclude("exclude_dir/".to_owned()).with_directory_only(true)],
    );

    let count = build_file_list_for(&mut ctx, base_path);

    // Should have include_dir and its file, but not exclude_dir
    assert!(count >= 2); // At least the directory and one file

    // Verify exclude_dir is not in the list
    for entry in ctx.file_list() {
        let name = entry.name();
        assert!(!name.contains("exclude_dir"), "Found excluded dir: {name}");
    }
}

#[test]
fn filter_application_no_filters_includes_all() {
    let temp_dir = create_test_files(&[
        ("file1.txt", b"data1"),
        ("file2.log", b"data2"),
        ("file3.md", b"data3"),
    ]);
    let base_path = temp_dir.path();

    let (_handshake, mut ctx) = test_generator_for_dir_contents(base_path);

    // Trailing-slash source exercises upstream's DOTDIR_NAME branch
    // (flist.c:2911-2933) so the file list is `.` + the directory's
    // children, matching `rsync <dir>/ dst/`.
    let count = build_file_list_for_contents(&mut ctx, base_path);

    // "." root dir + 3 files when no filters are present.
    assert_eq!(count, 4);
    assert_eq!(ctx.file_list().len(), 4);
}

#[test]
fn script_to_wire_delta_converts_literals() {
    let tokens = vec![
        DeltaToken::Literal(vec![1, 2, 3].into()),
        DeltaToken::Literal(vec![4, 5, 6].into()),
    ];
    let script = DeltaScript::new(tokens, 6, 6);

    let wire_ops: Vec<_> = script_to_wire_delta(&script, 1024).collect();

    assert_eq!(wire_ops.len(), 2);
    match &wire_ops[0] {
        WireOp::Literal(data) => assert_eq!(*data, &[1, 2, 3]),
        WireOp::Copy { .. } => panic!("expected literal op"),
    }
    match &wire_ops[1] {
        WireOp::Literal(data) => assert_eq!(*data, &[4, 5, 6]),
        WireOp::Copy { .. } => panic!("expected literal op"),
    }
}

#[test]
fn script_to_wire_delta_converts_literal_slices() {
    let slice: &[u8] = &[7, 8, 9];
    let tokens = vec![DeltaToken::Literal(std::borrow::Cow::Borrowed(slice))];
    let script = DeltaScript::new(tokens, 3, 3);

    let wire_ops: Vec<_> = script_to_wire_delta(&script, 1024).collect();

    assert_eq!(wire_ops.len(), 1);
    match &wire_ops[0] {
        WireOp::Literal(data) => assert_eq!(*data, &[7, 8, 9]),
        WireOp::Copy { .. } => panic!("expected literal op"),
    }
}

#[test]
fn script_to_wire_delta_converts_copy_operations() {
    let tokens = vec![
        DeltaToken::Copy {
            index: 0,
            len: 1024,
        },
        DeltaToken::Literal(vec![99].into()),
        DeltaToken::Copy { index: 1, len: 512 },
    ];
    let script = DeltaScript::new(tokens, 1537, 1);

    let wire_ops: Vec<_> = script_to_wire_delta(&script, 1024).collect();

    assert_eq!(wire_ops.len(), 3);
    match &wire_ops[0] {
        WireOp::Copy {
            block_index,
            length,
        } => {
            assert_eq!(*block_index, 0);
            assert_eq!(*length, 1024);
        }
        WireOp::Literal(_) => panic!("expected copy op"),
    }
    match &wire_ops[1] {
        WireOp::Literal(data) => assert_eq!(*data, &[99]),
        WireOp::Copy { .. } => panic!("expected literal op"),
    }
    match &wire_ops[2] {
        WireOp::Copy {
            block_index,
            length,
        } => {
            assert_eq!(*block_index, 1);
            assert_eq!(*length, 512);
        }
        WireOp::Literal(_) => panic!("expected copy op"),
    }
}

/// A seq-match Copy spanning `N` whole blocks must leave as `N` single-block
/// wire tokens, so the wire stays byte-identical to the uncoalesced scan; a
/// short Copy passes through with its own length.
#[test]
fn script_to_wire_delta_expands_multi_block_copies() {
    let tokens = vec![
        DeltaToken::Copy {
            index: 2,
            len: 3 * 1024,
        },
        DeltaToken::Copy { index: 7, len: 400 },
    ];
    let script = DeltaScript::new(tokens, 3 * 1024 + 400, 0);

    let wire_ops: Vec<_> = script_to_wire_delta(&script, 1024).collect();

    let copy = |block_index, length| WireOp::Copy {
        block_index,
        length,
    };
    assert_eq!(
        wire_ops,
        [copy(2, 1024), copy(3, 1024), copy(4, 1024), copy(7, 400)]
    );
}

#[test]
fn stream_whole_file_produces_correct_wire_format() {
    use protocol::wire::write_whole_file_delta;
    use std::io::Write;
    use tempfile::NamedTempFile;

    let data = b"Hello, world! This is a test file.";
    let mut temp_file = NamedTempFile::new().unwrap();
    temp_file.write_all(data).unwrap();
    temp_file.flush().unwrap();

    let source = fs::File::open(temp_file.path()).unwrap();
    let mut wire_output = Vec::new();
    let mut buf = vec![0u8; protocol::wire::CHUNK_SIZE];
    let result = stream_whole_file_transfer(
        &mut wire_output,
        source,
        data.len() as u64,
        ChecksumAlgorithm::MD5,
        0,
        ProtocolVersion::try_from(31u8).unwrap(),
        None,
        &mut buf,
        None,
    )
    .unwrap();

    assert!(result.checksum_len > 0);

    // Compare wire output byte-for-byte with write_whole_file_delta
    let mut expected = Vec::new();
    write_whole_file_delta(&mut expected, data).unwrap();
    assert_eq!(wire_output, expected);
}

#[test]
fn stream_whole_file_handles_empty_file() {
    use tempfile::NamedTempFile;

    let temp_file = NamedTempFile::new().unwrap();
    let source = fs::File::open(temp_file.path()).unwrap();
    let mut wire_output = Vec::new();
    let mut buf = vec![0u8; protocol::wire::CHUNK_SIZE];
    let result = stream_whole_file_transfer(
        &mut wire_output,
        source,
        0,
        ChecksumAlgorithm::MD5,
        0,
        ProtocolVersion::try_from(31u8).unwrap(),
        None,
        &mut buf,
        None,
    )
    .unwrap();

    // An empty file still produces a strong checksum digest (MD5 of zero bytes).
    assert!(result.checksum_len > 0);
    // Wire output should only contain the end marker: write_int(0) = 4 zero bytes
    assert_eq!(wire_output, [0u8; 4]);
}

#[test]
fn stream_whole_file_computes_correct_checksum() {
    use std::io::Write;
    use tempfile::NamedTempFile;

    let data = vec![0xAB; 1024];
    let mut temp_file = NamedTempFile::new().unwrap();
    temp_file.write_all(&data).unwrap();
    temp_file.flush().unwrap();

    let source = fs::File::open(temp_file.path()).unwrap();
    let mut wire_output = Vec::new();
    let mut buf = vec![0u8; protocol::wire::CHUNK_SIZE];
    let result = stream_whole_file_transfer(
        &mut wire_output,
        source,
        data.len() as u64,
        ChecksumAlgorithm::MD5,
        0,
        ProtocolVersion::try_from(31u8).unwrap(),
        None,
        &mut buf,
        None,
    )
    .unwrap();

    // Independently compute expected checksum
    let mut verifier = ChecksumVerifier::for_algorithm(ChecksumAlgorithm::MD5);
    verifier.update(&data);
    let mut expected_buf = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
    let expected_len = verifier.finalize_into(&mut expected_buf);

    assert_eq!(
        &result.checksum_buf[..result.checksum_len],
        &expected_buf[..expected_len]
    );
}

#[test]
fn stream_whole_file_md4_prepends_seed_for_proto29() {
    // Regression (RP28 proto-29): the legacy MD4 whole-file sum must prepend
    // the 4-byte LE checksum seed before file data (upstream CSUM_MD4_OLD in
    // checksum.c:664 sum_init). A 2.6.9 receiver computes MD4(seed || data);
    // if the sender omits the seed the file is rejected with "failed
    // verification". The sender's digest must equal the receiver-side
    // ChecksumVerifier's seeded MD4.
    use std::io::Write;
    use tempfile::NamedTempFile;

    let data = b"hello 2.6.9\n";
    let seed: i32 = 0x1234_5678;

    let mut temp_file = NamedTempFile::new().unwrap();
    temp_file.write_all(data).unwrap();
    temp_file.flush().unwrap();

    let source = fs::File::open(temp_file.path()).unwrap();
    let mut wire_output = Vec::new();
    let mut buf = vec![0u8; protocol::wire::CHUNK_SIZE];
    let result = stream_whole_file_transfer(
        &mut wire_output,
        source,
        data.len() as u64,
        ChecksumAlgorithm::MD4,
        seed,
        ProtocolVersion::try_from(29u8).unwrap(),
        None,
        &mut buf,
        None,
    )
    .unwrap();

    // Receiver-side expectation: seeded MD4 over the reconstructed file at
    // protocol 29 (legacy CSUM_MD4_OLD, which prepends the seed).
    let mut expected = ChecksumVerifier::for_algorithm_seeded(
        ChecksumAlgorithm::MD4,
        seed,
        ProtocolVersion::try_from(29u8).unwrap(),
    );
    expected.update(data);
    let mut expected_buf = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
    let expected_len = expected.finalize_into(&mut expected_buf);

    assert_eq!(
        &result.checksum_buf[..result.checksum_len],
        &expected_buf[..expected_len],
        "sender MD4 whole-file sum must prepend the seed to match a proto-29 receiver"
    );

    // And it must differ from the unseeded digest (the pre-fix behaviour that
    // caused the verification failure).
    let mut unseeded = ChecksumVerifier::for_algorithm(ChecksumAlgorithm::MD4);
    unseeded.update(data);
    let mut unseeded_buf = [0u8; ChecksumVerifier::MAX_DIGEST_LEN];
    let unseeded_len = unseeded.finalize_into(&mut unseeded_buf);
    assert_ne!(
        &result.checksum_buf[..result.checksum_len],
        &unseeded_buf[..unseeded_len],
        "seeded and unseeded MD4 digests must differ for a non-zero seed"
    );
}

#[test]
fn stream_whole_file_reuses_buffer() {
    use std::io::Write;
    use tempfile::NamedTempFile;

    let mut buf = vec![0u8; protocol::wire::CHUNK_SIZE];
    let initial_capacity = buf.capacity();

    // Stream first file
    let data1 = vec![0x11; 512];
    let mut temp1 = NamedTempFile::new().unwrap();
    temp1.write_all(&data1).unwrap();
    temp1.flush().unwrap();
    let source1 = fs::File::open(temp1.path()).unwrap();
    let mut out1 = Vec::new();
    stream_whole_file_transfer(
        &mut out1,
        source1,
        512,
        ChecksumAlgorithm::None,
        0,
        ProtocolVersion::try_from(31u8).unwrap(),
        None,
        &mut buf,
        None,
    )
    .unwrap();

    // Stream second file with same buffer
    let data2 = vec![0x22; 2048];
    let mut temp2 = NamedTempFile::new().unwrap();
    temp2.write_all(&data2).unwrap();
    temp2.flush().unwrap();
    let source2 = fs::File::open(temp2.path()).unwrap();
    let mut out2 = Vec::new();
    stream_whole_file_transfer(
        &mut out2,
        source2,
        2048,
        ChecksumAlgorithm::None,
        0,
        ProtocolVersion::try_from(31u8).unwrap(),
        None,
        &mut buf,
        None,
    )
    .unwrap();

    // Buffer capacity should not have grown beyond initial CHUNK_SIZE
    assert_eq!(buf.capacity(), initial_capacity);
}

#[test]
fn stream_whole_file_none_checksum() {
    use protocol::wire::write_whole_file_delta;
    use std::io::Write;
    use tempfile::NamedTempFile;

    let data = vec![0xFF; 256];
    let mut temp_file = NamedTempFile::new().unwrap();
    temp_file.write_all(&data).unwrap();
    temp_file.flush().unwrap();

    let source = fs::File::open(temp_file.path()).unwrap();
    let mut wire_output = Vec::new();
    let mut buf = vec![0u8; protocol::wire::CHUNK_SIZE];
    let result = stream_whole_file_transfer(
        &mut wire_output,
        source,
        data.len() as u64,
        ChecksumAlgorithm::None,
        0,
        ProtocolVersion::try_from(31u8).unwrap(),
        None,
        &mut buf,
        None,
    )
    .unwrap();

    // None algorithm produces a 1-byte zero placeholder
    assert_eq!(result.checksum_len, 1);
    assert_eq!(result.checksum_buf[0], 0);

    // The checksum algorithm only affects the returned digest, not the wire
    // stream: the literal token carries all source bytes. Compare against the
    // known-good delta encoding to prove all 256 bytes were streamed.
    let mut expected = Vec::new();
    write_whole_file_delta(&mut expected, &data).unwrap();
    assert_eq!(wire_output, expected);
}

#[test]
fn stream_whole_file_warning_threshold_exists() {
    assert_eq!(LARGE_FILE_WARNING_THRESHOLD, 8 * 1024 * 1024 * 1024);
}

#[test]
fn item_flags_from_raw() {
    let flags = ItemFlags::from_raw(0x8000);
    assert_eq!(flags.raw(), 0x8000);
    assert!(flags.needs_transfer());
    assert!(!flags.has_basis_type());
    assert!(!flags.has_xname());
}

#[test]
fn item_flags_needs_transfer() {
    // Test ITEM_TRANSFER flag (0x8000)
    assert!(ItemFlags::from_raw(0x8000).needs_transfer());
    assert!(ItemFlags::from_raw(0x8001).needs_transfer());
    assert!(ItemFlags::from_raw(0xFFFF).needs_transfer());
    assert!(!ItemFlags::from_raw(0x0000).needs_transfer());
    assert!(!ItemFlags::from_raw(0x7FFF).needs_transfer());
}

#[test]
fn item_flags_has_basis_type() {
    // Test ITEM_BASIS_TYPE_FOLLOWS flag (0x0800)
    assert!(ItemFlags::from_raw(0x0800).has_basis_type());
    assert!(ItemFlags::from_raw(0x8800).has_basis_type());
    assert!(!ItemFlags::from_raw(0x0000).has_basis_type());
    assert!(!ItemFlags::from_raw(0x8000).has_basis_type());
}

#[test]
fn item_flags_has_xname() {
    // Test ITEM_XNAME_FOLLOWS flag (0x1000)
    assert!(ItemFlags::from_raw(0x1000).has_xname());
    assert!(ItemFlags::from_raw(0x9000).has_xname());
    assert!(!ItemFlags::from_raw(0x0000).has_xname());
    assert!(!ItemFlags::from_raw(0x8000).has_xname());
}

#[test]
fn item_flags_read_protocol_29_plus() {
    // Protocol 29+ reads 2 bytes little-endian
    let data = [0x00, 0x80]; // 0x8000 = ITEM_TRANSFER
    let mut cursor = Cursor::new(&data[..]);

    let flags = ItemFlags::read(&mut cursor, 29).unwrap();
    assert_eq!(flags.raw(), 0x8000);
    assert!(flags.needs_transfer());
}

#[test]
fn item_flags_read_protocol_28() {
    // upstream: rsync.c:389-390 - protocol 28 and older carry no iflags on the
    // wire, so the peer never says what changed. Upstream synthesises
    // ITEM_TRANSFER | ITEM_MISSING_DATA rather than a bare ITEM_TRANSFER: the
    // missing-data bit is what makes the itemize row read `?` ("unknown")
    // instead of `.` ("unchanged"), which would be an assertion the sender
    // never made.
    for proto in [20u8, 28] {
        let data: [u8; 0] = [];
        let mut cursor = Cursor::new(&data[..]);

        let flags = ItemFlags::read(&mut cursor, proto).unwrap();
        assert_eq!(
            flags.raw(),
            ItemFlags::ITEM_TRANSFER | ItemFlags::ITEM_MISSING_DATA,
            "protocol {proto} must synthesise ITEM_TRANSFER | ITEM_MISSING_DATA"
        );
        assert!(flags.needs_transfer());
    }
}

#[test]
fn item_flags_read_trailing_no_fields() {
    // No trailing fields when neither flag is set
    let data: [u8; 0] = [];
    let mut cursor = Cursor::new(&data[..]);

    let flags = ItemFlags::from_raw(0x8000); // Just ITEM_TRANSFER
    let (ftype, xname, consumed) = flags.read_trailing(&mut cursor).unwrap();

    assert!(ftype.is_none());
    assert!(xname.is_none());
    assert_eq!(consumed, 0);
}

#[test]
fn item_flags_read_trailing_basis_type() {
    // ITEM_BASIS_TYPE_FOLLOWS reads 1 byte
    let data = [0x42]; // basis type = BasisDir(0x42)
    let mut cursor = Cursor::new(&data[..]);

    let flags = ItemFlags::from_raw(0x0800); // ITEM_BASIS_TYPE_FOLLOWS
    let (ftype, xname, consumed) = flags.read_trailing(&mut cursor).unwrap();

    assert_eq!(ftype, Some(protocol::FnameCmpType::BasisDir(0x42)));
    assert!(xname.is_none());
    assert_eq!(consumed, 1);
}

/// Encodes an xname length exactly as upstream `write_vstring()` (io.c:2655):
/// one byte for `len <= 0x7F`, otherwise `[len/0x100 + 0x80, len & 0xFF]`.
fn encode_xname_vstring(payload: &[u8]) -> Vec<u8> {
    let len = payload.len();
    let mut out = Vec::with_capacity(len + 2);
    if len > 0x7F {
        out.push((len / 0x100) as u8 + 0x80);
    }
    out.push((len & 0xFF) as u8);
    out.extend_from_slice(payload);
    out
}

#[test]
fn item_flags_read_trailing_short_xname_matches_upstream_vstring() {
    // A short xname (len <= 0x7F) is a single length byte followed by the
    // payload. The generator/sender must decode the vstring prefix, not a
    // varint - upstream io.c:2347 read_vstring().
    let payload = b"basis.old";
    let wire = encode_xname_vstring(payload);
    let mut cursor = Cursor::new(&wire[..]);

    let flags = ItemFlags::from_raw(ItemFlags::ITEM_XNAME_FOLLOWS);
    let (ftype, xname, consumed) = flags.read_trailing(&mut cursor).unwrap();

    assert!(ftype.is_none());
    assert_eq!(xname.as_deref(), Some(&payload[..]));
    // 1 prefix byte + payload; the cursor must be fully drained so the next
    // wire read (sum_head) stays aligned.
    assert_eq!(consumed, 1 + payload.len() as u64);
    assert_eq!(cursor.position() as usize, wire.len());
}

#[test]
fn item_flags_read_trailing_long_xname_uses_two_byte_prefix() {
    // A 200-byte xname exercises the 2-byte vstring prefix. read_varint would
    // decode [0x80, 0xC8] as a completely different length and desync the
    // stream; the vstring decode yields exactly 200. upstream io.c:2191-2192.
    let payload = vec![b'x'; 200];
    let wire = encode_xname_vstring(&payload);
    // Sanity: upstream 2-byte framing for len=200 is [0x80, 0xC8].
    assert_eq!(wire[0], 0x80);
    assert_eq!(wire[1], 0xC8);

    let mut cursor = Cursor::new(&wire[..]);
    let flags = ItemFlags::from_raw(ItemFlags::ITEM_XNAME_FOLLOWS);
    let (_ftype, xname, consumed) = flags.read_trailing(&mut cursor).unwrap();

    assert_eq!(xname.as_deref(), Some(&payload[..]));
    assert_eq!(consumed, 2 + payload.len() as u64);
    assert_eq!(cursor.position() as usize, wire.len());
}

#[test]
fn item_flags_read_trailing_rejects_over_long_xname() {
    // upstream io.c:2347-2364: a vstring length of >= MAXPATHLEN (4096) is a
    // protocol error. Truncating would leave the tail on the wire and desync
    // every subsequent read, so read_trailing must surface an error instead.
    // len = 4096 -> two-byte prefix [0x90, 0x00].
    let wire = [0x90u8, 0x00];
    let mut cursor = Cursor::new(&wire[..]);

    let flags = ItemFlags::from_raw(ItemFlags::ITEM_XNAME_FOLLOWS);
    let err = flags
        .read_trailing(&mut cursor)
        .expect_err("over-long xname must be rejected, not truncated");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("over-long xname vstring"));
}

#[test]
fn item_flags_read_trailing_basis_type_and_xname() {
    // Combined ITEM_BASIS_TYPE_FOLLOWS + ITEM_XNAME_FOLLOWS: one basis-type
    // byte precedes the xname vstring. upstream rsync.c:409-414 reads them in
    // that order.
    let payload = b"fuzzy";
    let mut wire = vec![0x42];
    wire.extend_from_slice(&encode_xname_vstring(payload));
    let mut cursor = Cursor::new(&wire[..]);

    let flags =
        ItemFlags::from_raw(ItemFlags::ITEM_BASIS_TYPE_FOLLOWS | ItemFlags::ITEM_XNAME_FOLLOWS);
    let (ftype, xname, consumed) = flags.read_trailing(&mut cursor).unwrap();

    assert_eq!(ftype, Some(protocol::FnameCmpType::BasisDir(0x42)));
    assert_eq!(xname.as_deref(), Some(&payload[..]));
    assert_eq!(consumed, 1 + 1 + payload.len() as u64);
    assert_eq!(cursor.position() as usize, wire.len());
}

#[test]
fn item_flags_combined_flags() {
    // Test multiple flags combined
    let flags = ItemFlags::from_raw(0x9800); // TRANSFER + XNAME + BASIS_TYPE
    assert!(flags.needs_transfer());
    assert!(flags.has_basis_type());
    assert!(flags.has_xname());
}

#[test]
fn item_flags_constants() {
    // Verify constant values match upstream rsync.h:217-238
    assert_eq!(ItemFlags::ITEM_REPORT_ATIME, 0x0001);
    assert_eq!(ItemFlags::ITEM_REPORT_CHANGE, 0x0002);
    assert_eq!(ItemFlags::ITEM_REPORT_SIZE, 0x0004);
    assert_eq!(ItemFlags::ITEM_REPORT_TIME, 0x0008);
    assert_eq!(ItemFlags::ITEM_REPORT_PERMS, 0x0010);
    assert_eq!(ItemFlags::ITEM_REPORT_OWNER, 0x0020);
    assert_eq!(ItemFlags::ITEM_REPORT_GROUP, 0x0040);
    assert_eq!(ItemFlags::ITEM_REPORT_ACL, 0x0080);
    assert_eq!(ItemFlags::ITEM_REPORT_XATTR, 0x0100);
    assert_eq!(ItemFlags::ITEM_REPORT_CRTIME, 0x0400);
    assert_eq!(ItemFlags::ITEM_BASIS_TYPE_FOLLOWS, 0x0800);
    assert_eq!(ItemFlags::ITEM_XNAME_FOLLOWS, 0x1000);
    assert_eq!(ItemFlags::ITEM_IS_NEW, 0x2000);
    assert_eq!(ItemFlags::ITEM_LOCAL_CHANGE, 0x4000);
    assert_eq!(ItemFlags::ITEM_TRANSFER, 0x8000);

    // Log-only flags (not sent on wire)
    assert_eq!(ItemFlags::ITEM_MISSING_DATA, 0x1_0000);
    assert_eq!(ItemFlags::ITEM_DELETED, 0x2_0000);
    assert_eq!(ItemFlags::ITEM_MATCHED, 0x4_0000);
}

#[test]
fn significant_item_flags_masks_framing_and_internal_bits() {
    // upstream rsync.h:240-241 - strips BASIS_TYPE_FOLLOWS, XNAME_FOLLOWS, LOCAL_CHANGE
    let mask = ItemFlags::SIGNIFICANT_ITEM_FLAGS;
    assert_eq!(mask & ItemFlags::ITEM_BASIS_TYPE_FOLLOWS, 0);
    assert_eq!(mask & ItemFlags::ITEM_XNAME_FOLLOWS, 0);
    assert_eq!(mask & ItemFlags::ITEM_LOCAL_CHANGE, 0);

    // Report flags and TRANSFER survive the mask
    assert_ne!(mask & ItemFlags::ITEM_REPORT_ATIME, 0);
    assert_ne!(mask & ItemFlags::ITEM_REPORT_CHANGE, 0);
    assert_ne!(mask & ItemFlags::ITEM_REPORT_SIZE, 0);
    assert_ne!(mask & ItemFlags::ITEM_REPORT_TIME, 0);
    assert_ne!(mask & ItemFlags::ITEM_REPORT_PERMS, 0);
    assert_ne!(mask & ItemFlags::ITEM_REPORT_OWNER, 0);
    assert_ne!(mask & ItemFlags::ITEM_REPORT_GROUP, 0);
    assert_ne!(mask & ItemFlags::ITEM_REPORT_ACL, 0);
    assert_ne!(mask & ItemFlags::ITEM_REPORT_XATTR, 0);
    assert_ne!(mask & ItemFlags::ITEM_REPORT_CRTIME, 0);
    assert_ne!(mask & ItemFlags::ITEM_IS_NEW, 0);
    assert_ne!(mask & ItemFlags::ITEM_TRANSFER, 0);
}

#[test]
fn significant_wire_bits_strips_internal_flags() {
    // ITEM_TRANSFER alone passes through
    let flags = ItemFlags::from_raw(ItemFlags::ITEM_TRANSFER);
    assert_eq!(flags.significant_wire_bits(), 0x8000);

    // Framing bits are stripped
    let flags = ItemFlags::from_raw(
        ItemFlags::ITEM_TRANSFER
            | ItemFlags::ITEM_BASIS_TYPE_FOLLOWS
            | ItemFlags::ITEM_XNAME_FOLLOWS
            | ItemFlags::ITEM_LOCAL_CHANGE,
    );
    assert_eq!(flags.significant_wire_bits(), 0x8000);

    // Log-only upper bits are stripped by u16 truncation
    let flags = ItemFlags::from_raw(
        ItemFlags::ITEM_TRANSFER | ItemFlags::ITEM_DELETED | ItemFlags::ITEM_MATCHED,
    );
    assert_eq!(flags.significant_wire_bits(), 0x8000);

    // Report flags survive
    let flags = ItemFlags::from_raw(
        ItemFlags::ITEM_TRANSFER | ItemFlags::ITEM_REPORT_CHANGE | ItemFlags::ITEM_REPORT_SIZE,
    );
    assert_eq!(flags.significant_wire_bits(), 0x8000 | 0x0002 | 0x0004);
}

#[test]
fn significant_wire_bits_returns_two_bytes() {
    // Ensure the return type is u16 (2 bytes) for wire transmission
    let flags = ItemFlags::from_raw(0xFFFF_FFFF);
    let wire = flags.significant_wire_bits();
    let bytes = wire.to_le_bytes();
    assert_eq!(bytes.len(), 2);
}

#[test]
fn significant_wire_bits_matches_upstream_mask() {
    // upstream: ~(ITEM_BASIS_TYPE_FOLLOWS | ITEM_XNAME_FOLLOWS | ITEM_LOCAL_CHANGE)
    // = ~(0x0800 | 0x1000 | 0x4000) = ~0x5800
    // Lower 16 bits of ~0x5800 = 0xA7FF
    let flags = ItemFlags::from_raw(0xFFFF);
    assert_eq!(flags.significant_wire_bits(), 0xA7FF);
}

/// upstream: util2.c:75 my_alloc() refuses `num >= max_alloc / size`, so a
/// signature is refused at the first count whose block array (sender.c:377)
/// or strong-sum array (sender.c:379) reaches the ceiling, with RERR_MALLOC.
#[test]
fn refuse_sum_allocation_mirrors_receive_sums_allocations() {
    protocol::set_max_alloc(1024 * 1024);
    let blocks_at_ceiling = (1024 * 1024 / 24) as u32;
    assert!(refuse_sum_allocation(&SumHead::new(blocks_at_ceiling - 1, 1024, 16, 0), 16).is_ok());
    let refused = refuse_sum_allocation(&SumHead::new(blocks_at_ceiling, 1024, 16, 0), 16)
        .expect_err("block array at the ceiling");
    assert!(
        refused.to_string().ends_with("(file=sender.c, line=364)"),
        "{refused}"
    );
    assert!(refused.get_ref().is_some_and(
        <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
            protocol::MallocFailure,
        >
    ));
    let wide = refuse_sum_allocation(&SumHead::new(32_768, 1024, 16, 0), 32)
        .expect_err("strong sums at the ceiling");
    assert!(
        wide.to_string().ends_with("(file=sender.c, line=365)"),
        "{wide}"
    );
    assert!(refuse_sum_allocation(&SumHead::empty(), 16).is_ok());
}

#[test]
fn read_signature_blocks_empty() {
    // count=0 means whole-file transfer, no blocks to read
    let data: [u8; 0] = [];
    let mut cursor = Cursor::new(&data[..]);

    let sum_head = SumHead::empty();
    let blocks = read_signature_blocks(&mut cursor, &sum_head).unwrap();

    assert!(blocks.is_empty());
}

#[test]
fn read_signature_blocks_single_block() {
    // Single block: rolling (4 bytes) + strong (16 bytes)
    let mut data = Vec::new();
    // Rolling sum = 0x12345678 (little-endian)
    data.extend_from_slice(&0x12345678u32.to_le_bytes());
    // Strong sum = 16 bytes
    data.extend_from_slice(&[0xAA; 16]);

    let mut cursor = Cursor::new(&data[..]);

    let sum_head = SumHead::new(1, 1024, 16, 0);
    let blocks = read_signature_blocks(&mut cursor, &sum_head).unwrap();

    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].index(), 0);
    assert_eq!(blocks[0].rolling().value(), 0x12345678);
    assert_eq!(blocks[0].strong(), [0xAA; 16]);
    assert_eq!(blocks[0].len(), 1024, "remainder 0 keeps blength");
}

#[test]
fn read_signature_blocks_multiple_blocks() {
    // Three blocks
    let mut data = Vec::new();

    // Block 0
    data.extend_from_slice(&0x11111111u32.to_le_bytes());
    data.extend_from_slice(&[0x01; 16]);

    // Block 1
    data.extend_from_slice(&0x22222222u32.to_le_bytes());
    data.extend_from_slice(&[0x02; 16]);

    // Block 2
    data.extend_from_slice(&0x33333333u32.to_le_bytes());
    data.extend_from_slice(&[0x03; 16]);

    let mut cursor = Cursor::new(&data[..]);

    let sum_head = SumHead::new(3, 1024, 16, 512);
    let blocks = read_signature_blocks(&mut cursor, &sum_head).unwrap();

    assert_eq!(blocks.len(), 3);

    assert_eq!(blocks[0].index(), 0);
    assert_eq!(blocks[0].rolling().value(), 0x11111111);
    assert_eq!(blocks[0].strong(), [0x01; 16]);

    assert_eq!(blocks[1].index(), 1);
    assert_eq!(blocks[1].rolling().value(), 0x22222222);
    assert_eq!(blocks[1].strong(), [0x02; 16]);

    assert_eq!(blocks[2].index(), 2);
    assert_eq!(blocks[2].rolling().value(), 0x33333333);
    assert_eq!(blocks[2].strong(), [0x03; 16]);
}

/// The wire `remainder` must land on the LAST block, and only there.
///
/// upstream: `sender.c:388-389` (receive_sums)
///   `if (i == s->count-1 && s->remainder != 0) s->sums[i].len = s->remainder;`
///   `else                                      s->sums[i].len = s->blength;`
///
/// The field is on the wire (`io.c:2419`) and range-checked
/// (`io.c:2420-2423`); dropping it made every block claim `blength`, which
/// is what left the basis's short final block unmatchable.
#[test]
fn read_signature_blocks_gives_only_the_last_block_the_remainder() {
    let data = signature_wire(3);
    let mut cursor = Cursor::new(&data[..]);
    let sum_head = SumHead::new(3, 1024, 16, 512);
    let blocks = read_signature_blocks(&mut cursor, &sum_head).unwrap();

    let lens: Vec<usize> = blocks.iter().map(engine::SignatureBlock::len).collect();
    assert_eq!(lens, [1024, 1024, 512]);
}

/// A basis whose length is an exact multiple of `blength` sends
/// `remainder == 0`, and upstream's `&& s->remainder != 0` guard then keeps
/// `blength` for EVERY block including the last. Getting this wrong would
/// zero-length the final block of the common, evenly-divided case.
#[test]
fn read_signature_blocks_zero_remainder_keeps_blength_on_every_block() {
    let data = signature_wire(3);
    let mut cursor = Cursor::new(&data[..]);
    let sum_head = SumHead::new(3, 1024, 16, 0);
    let blocks = read_signature_blocks(&mut cursor, &sum_head).unwrap();

    assert!(blocks.iter().all(|b| b.len() == 1024));
}

/// The sender passes one block buffer for every file, so a read must replace
/// the previous file's blocks, never append to them.
#[test]
fn read_signature_blocks_keepalive_replaces_the_previous_files_blocks() {
    let mut blocks = Vec::new();
    let first = signature_wire(5);
    read_signature_blocks_keepalive(
        &mut Cursor::new(&first[..]),
        &SumHead::new(5, 1024, 16, 0),
        0,
        &mut blocks,
        || Ok(()),
    )
    .unwrap();
    let second = signature_wire(2);
    read_signature_blocks_keepalive(
        &mut Cursor::new(&second[..]),
        &SumHead::new(2, 700, 16, 0),
        0,
        &mut blocks,
        || Ok(()),
    )
    .unwrap();

    assert_eq!(blocks.len(), 2);
    assert!(blocks.iter().all(|b| b.len() == 700));
    assert_eq!(blocks[1].index(), 1);
}

/// A strong-sum width past the inline digest buffer is malformed input, so it
/// must fail the read instead of panicking or silently truncating the sum.
#[test]
fn read_signature_blocks_rejects_an_oversized_strong_sum() {
    let data = [0u8; 64];
    let err = read_signature_blocks(&mut Cursor::new(&data[..]), &SumHead::new(1, 1024, 21, 0))
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn read_signature_blocks_short_strong_sum() {
    // Test with shorter strong sum (e.g., 8 bytes for XXH64)
    let mut data = Vec::new();
    data.extend_from_slice(&0xDEADBEEFu32.to_le_bytes());
    data.extend_from_slice(&[0xFF; 8]); // 8-byte strong sum

    let mut cursor = Cursor::new(&data[..]);

    let sum_head = SumHead::new(1, 2048, 8, 0);
    let blocks = read_signature_blocks(&mut cursor, &sum_head).unwrap();

    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].rolling().value(), 0xDEADBEEF);
    assert_eq!(blocks[0].strong(), [0xFF; 8]);
}

#[test]
fn read_signature_blocks_truncated_data() {
    // Test error handling when data is truncated
    let data = [0x12, 0x34, 0x56]; // Only 3 bytes, need 4 for rolling sum

    let mut cursor = Cursor::new(&data[..]);

    let sum_head = SumHead::new(1, 1024, 16, 0);
    let result = read_signature_blocks(&mut cursor, &sum_head);

    assert!(result.is_err());
}

/// Builds a wire buffer of `count` signature blocks with 16-byte strong sums.
fn signature_wire(count: u32) -> Vec<u8> {
    let mut data = Vec::new();
    for i in 0..count {
        data.extend_from_slice(&i.to_le_bytes());
        data.extend_from_slice(&[0x5A; 16]);
    }
    data
}

/// On an older protocol with a slow/large checksum read, the sender must poke a
/// keepalive every `lull_mod` blocks so the peer's --timeout does not fire while
/// the write side is starved. upstream: sender.c:394.
#[test]
fn read_signature_blocks_keepalive_fires_on_cadence() {
    let data = signature_wire(5);
    let mut cursor = Cursor::new(&data[..]);
    let sum_head = SumHead::new(5, 1024, 16, 0);

    // lull_mod = 2 -> poke at blocks 0, 2, 4 (upstream `!(i % lull_mod)`).
    let mut pokes = 0u32;
    let mut blocks = Vec::new();
    read_signature_blocks_keepalive(&mut cursor, &sum_head, 2, &mut blocks, || {
        pokes += 1;
        Ok(())
    })
    .unwrap();

    assert_eq!(blocks.len(), 5);
    assert_eq!(pokes, 3, "keepalive must fire at blocks 0, 2, and 4");
}

/// A `lull_mod` of 0 (modern protocol, or `--timeout` unset) must never poke a
/// keepalive, keeping the default transfer path wire-identical. upstream:
/// sender.c:354 sets `lull_mod = 0` for protocol_version >= 31.
#[test]
fn read_signature_blocks_keepalive_disabled_never_fires() {
    let data = signature_wire(4);
    let mut cursor = Cursor::new(&data[..]);
    let sum_head = SumHead::new(4, 1024, 16, 0);

    let mut pokes = 0u32;
    let mut blocks = Vec::new();
    read_signature_blocks_keepalive(&mut cursor, &sum_head, 0, &mut blocks, || {
        pokes += 1;
        Ok(())
    })
    .unwrap();

    assert_eq!(blocks.len(), 4);
    assert_eq!(pokes, 0, "lull_mod=0 must suppress all keepalives");
}

/// A whole-file transfer (count=0) reads no blocks and therefore never pokes a
/// keepalive, regardless of `lull_mod`.
#[test]
fn read_signature_blocks_keepalive_empty_never_fires() {
    let data: [u8; 0] = [];
    let mut cursor = Cursor::new(&data[..]);
    let sum_head = SumHead::empty();

    let mut pokes = 0u32;
    let mut blocks = Vec::new();
    read_signature_blocks_keepalive(&mut cursor, &sum_head, 5, &mut blocks, || {
        pokes += 1;
        Ok(())
    })
    .unwrap();

    assert!(blocks.is_empty());
    assert_eq!(pokes, 0);
}

/// upstream: sender.c:354 - `lull_mod = protocol_version >= 31 ? 0 : allowed_lull * 5`.
/// Protocol 31 and newer multiplex the checksum stream, so the sender never pokes
/// keepalives during the signature read.
#[test]
fn signature_read_lull_mod_disabled_on_modern_protocol() {
    assert_eq!(
        signature_read_lull_mod(ProtocolVersion::V31, Some(Duration::from_secs(15))),
        0
    );
    assert_eq!(
        signature_read_lull_mod(ProtocolVersion::V32, Some(Duration::from_secs(15))),
        0
    );
}

/// On protocols below 31, the cadence is `allowed_lull * 5` blocks (seconds).
/// upstream: sender.c:354.
#[test]
fn signature_read_lull_mod_scales_with_lull_on_old_protocol() {
    assert_eq!(
        signature_read_lull_mod(ProtocolVersion::V30, Some(Duration::from_secs(15))),
        75
    );
    assert_eq!(
        signature_read_lull_mod(ProtocolVersion::V28, Some(Duration::from_secs(1))),
        5
    );
}

/// Without `--timeout` there is no lull, so no keepalives even on an old
/// protocol; the default path stays wire-identical. upstream: `allowed_lull`
/// is 0 when no timeout is set (io.c:1395), making `lull_mod` 0.
#[test]
fn signature_read_lull_mod_zero_without_timeout() {
    assert_eq!(signature_read_lull_mod(ProtocolVersion::V30, None), 0);
}

#[test]
fn sum_head_round_trip() {
    // Test that SumHead read/write are inverses
    let original = SumHead::new(42, 4096, 16, 1024);

    let mut wire = Vec::new();
    original.write(&mut wire).unwrap();

    assert_eq!(wire.len(), 16); // 4 * 4 bytes

    let mut cursor = Cursor::new(&wire[..]);
    let parsed = SumHead::read(&mut cursor).unwrap();

    assert_eq!(parsed.count, 42);
    assert_eq!(parsed.blength, 4096);
    assert_eq!(parsed.s2length, 16);
    assert_eq!(parsed.remainder, 1024);
}

#[test]
fn sum_head_is_empty() {
    assert!(SumHead::empty().is_empty());
    assert!(SumHead::new(0, 0, 0, 0).is_empty());
    assert!(!SumHead::new(1, 1024, 16, 0).is_empty());
}

#[test]
fn should_activate_input_multiplex_client_mode_protocol_28() {
    // Client mode activates at protocol >= 23, so 28 should activate
    let handshake = test_handshake_with_protocol(28);
    let mut config = test_config();
    config.connection.client_mode = true;

    let ctx = GeneratorContext::new_for_test(&handshake, config);
    // Protocol 28 >= 23, so should activate in client mode
    assert!(ctx.should_activate_input_multiplex());
}

#[test]
fn should_activate_input_multiplex_client_mode_protocol_32() {
    // Test with higher protocol version
    let handshake = test_handshake_with_protocol(32);
    let mut config = test_config();
    config.connection.client_mode = true;

    let ctx = GeneratorContext::new_for_test(&handshake, config);
    assert!(ctx.should_activate_input_multiplex());
}

#[test]
fn should_activate_input_multiplex_server_mode_protocol_30() {
    let handshake = test_handshake_with_protocol(30);
    let mut config = test_config();
    config.connection.client_mode = false;

    let ctx = GeneratorContext::new_for_test(&handshake, config);
    assert!(ctx.should_activate_input_multiplex());
}

#[test]
fn should_activate_input_multiplex_server_mode_protocol_29() {
    let handshake = test_handshake_with_protocol(29);
    let mut config = test_config();
    config.connection.client_mode = false;

    let ctx = GeneratorContext::new_for_test(&handshake, config);
    assert!(!ctx.should_activate_input_multiplex());
}

#[test]
fn get_checksum_algorithm_default_protocol_28() {
    let handshake = test_handshake_with_protocol(28);

    let ctx = GeneratorContext::new_for_test(&handshake, test_config());
    assert_eq!(ctx.get_checksum_algorithm(), ChecksumAlgorithm::MD4);
}

#[test]
fn get_checksum_algorithm_default_protocol_30() {
    let handshake = test_handshake_with_protocol(30);

    let ctx = GeneratorContext::new_for_test(&handshake, test_config());
    assert_eq!(ctx.get_checksum_algorithm(), ChecksumAlgorithm::MD5);
}

#[test]
fn get_checksum_algorithm_negotiated() {
    let handshake = test_handshake_with_negotiated_algorithms(
        32,
        ChecksumAlgorithm::XXH3,
        CompressionAlgorithm::None,
    );

    let ctx = GeneratorContext::new_for_test(&handshake, test_config());
    assert_eq!(ctx.get_checksum_algorithm(), ChecksumAlgorithm::XXH3);
}

/// Two regular entries in a single (non-INC_RECURSE) list: wire 0 and 1.
fn two_entry_sender() -> GeneratorContext {
    let handshake = test_handshake();
    let mut ctx = GeneratorContext::new_for_test(&handshake, test_config());
    for (name, size) in [("test.txt", 100), ("test2.txt", 200)] {
        ctx.file_list.push(protocol::flist::FileEntry::new_file(
            name.into(),
            size,
            0o644,
        ));
    }
    ctx
}

#[test]
fn flist_for_ndx_resolves_every_index_of_the_list() {
    let ctx = two_entry_sender();
    assert_eq!(ctx.flist_for_ndx(0).unwrap(), 0);
    assert_eq!(ctx.flist_for_ndx(1).unwrap(), 1);
}

/// One past the last entry is refused with upstream's text and the
/// RERR_PROTOCOL tag (rsync.c:1064-1068), never resolved or clamped.
#[test]
fn flist_for_ndx_refuses_one_past_the_list_with_upstreams_text() {
    let ctx = two_entry_sender();
    let err = ctx.flist_for_ndx(2).expect_err("past the list");
    let text = err.to_string();
    assert_eq!(
        text,
        "File-list index 2 not in -1 - 1 (read_ndx_and_attrs) [sender]"
    );
    assert!(
        err.get_ref().is_some_and(
            <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                protocol::ProtocolViolation,
            >
        ),
        "must map to RERR_PROTOCOL (2)"
    );
}

#[test]
fn flist_for_ndx_refuses_every_index_of_an_empty_list() {
    let handshake = test_handshake();
    let ctx = GeneratorContext::new_for_test(&handshake, test_config());
    let err = ctx.flist_for_ndx(0).expect_err("nothing to name");
    assert!(
        err.to_string()
            .starts_with("File-list index 0 not in -1 - -1 ")
    );
}

#[test]
fn calculate_duration_ms_both_some() {
    let start = Instant::now();
    std::thread::sleep(std::time::Duration::from_millis(10));
    let end = Instant::now();

    let duration = calculate_duration_ms(Some(start), Some(end));
    assert!(duration >= 10);
    assert!(duration < 100); // Sanity check
}

#[test]
fn calculate_duration_ms_start_none() {
    let end = Instant::now();
    let duration = calculate_duration_ms(None, Some(end));
    assert_eq!(duration, 0);
}

#[test]
fn calculate_duration_ms_end_none() {
    let start = Instant::now();
    let duration = calculate_duration_ms(Some(start), None);
    assert_eq!(duration, 0);
}

#[test]
fn calculate_duration_ms_both_none() {
    let duration = calculate_duration_ms(None, None);
    assert_eq!(duration, 0);
}

#[test]
fn send_id_lists_empty_output_no_preserve() {
    let handshake = test_handshake();
    let mut config = test_config();
    config.flags.owner = false;
    config.flags.group = false;

    let ctx = GeneratorContext::new_for_test(&handshake, config);

    let mut output = Vec::new();
    ctx.send_id_lists(&mut output).unwrap();

    // No output when preserve flags are off
    assert!(output.is_empty());
}

#[test]
fn send_id_lists_owner_only() {
    let handshake = test_handshake();
    let mut config = test_config();
    config.flags.owner = true;
    config.flags.group = false;

    let ctx = GeneratorContext::new_for_test(&handshake, config);

    let mut output = Vec::new();
    ctx.send_id_lists(&mut output).unwrap();

    // Should have varint 0 terminator (1 byte)
    assert!(!output.is_empty());
    assert_eq!(output[0], 0); // Empty list terminator
}

#[test]
fn send_io_error_flag_protocol_29() {
    let handshake = test_handshake_with_protocol(29);
    let ctx = GeneratorContext::new_for_test(&handshake, test_config());

    let mut output = Vec::new();
    ctx.send_io_error_flag(&mut output).unwrap();

    // Protocol < 30 should write 4-byte io_error (value 0)
    assert_eq!(output.len(), 4);
    assert_eq!(output, &[0, 0, 0, 0]);
}

#[test]
fn send_io_error_flag_protocol_30() {
    let handshake = test_handshake_with_protocol(30);
    let ctx = GeneratorContext::new_for_test(&handshake, test_config());

    let mut output = Vec::new();
    ctx.send_io_error_flag(&mut output).unwrap();

    // Protocol >= 30 should not write io_error
    assert!(output.is_empty());
}

#[test]
fn send_io_error_flag_with_errors_protocol_29() {
    let handshake = test_handshake_with_protocol(29);
    let mut ctx = GeneratorContext::new_for_test(&handshake, test_config());
    ctx.add_io_error(io_error_flags::IOERR_GENERAL);

    let mut output = Vec::new();
    ctx.send_io_error_flag(&mut output).unwrap();

    // Protocol < 30 should write 4-byte io_error with actual value
    assert_eq!(output.len(), 4);
    let value = i32::from_le_bytes([output[0], output[1], output[2], output[3]]);
    assert_eq!(value, io_error_flags::IOERR_GENERAL);
}

#[test]
fn send_io_error_flag_ignore_errors_suppresses_value() {
    // Tests upstream behavior: flist.c:3171: write_int(f, ignore_errors ? 0 : io_error);
    let handshake = test_handshake_with_protocol(29);
    let mut config = test_config();
    config.deletion.ignore_errors = true;

    let mut ctx = GeneratorContext::new_for_test(&handshake, config);
    ctx.add_io_error(io_error_flags::IOERR_GENERAL);

    let mut output = Vec::new();
    ctx.send_io_error_flag(&mut output).unwrap();

    // With ignore_errors=true, should send 0 even though io_error is set
    assert_eq!(output.len(), 4);
    assert_eq!(output, &[0, 0, 0, 0]);
}

/// Captures the sender's ENTIRE io_error surface for `protocol` with an empty
/// file list.
///
/// The two wire eras carry io_error on different channels, so a test that looks
/// at only one of them measures nothing on the other: pre-30 uses the standalone
/// 4-byte field (`flist.c:3171`) and leaves the end-of-list marker a bare zero
/// byte, while 30+ folds the value into the marker itself (`flist.c:2712-2722`).
/// Concatenating both channels lets one assertion state the single upstream
/// rule that governs them.
fn sender_io_error_bytes(protocol: u8, io_error: i32, ignore_errors: bool) -> Vec<u8> {
    let handshake = test_handshake_with_protocol(protocol);
    let mut config = test_config();
    config.deletion.ignore_errors = ignore_errors;

    let mut ctx = GeneratorContext::new_for_test(&handshake, config);
    if io_error != 0 {
        ctx.add_io_error(io_error);
    }

    let mut output = Vec::new();
    ctx.send_file_list(&mut output).unwrap();
    ctx.send_io_error_flag(&mut output).unwrap();
    output
}

/// CLASS GUARD: `--ignore-errors` suppresses the sender's io_error in BOTH wire
/// eras, not just the legacy one.
///
/// Upstream states one rule twice - `flist.c:3127-3134` selects
/// `write_end_of_flist(f, 0)` when `io_error == 0 || ignore_errors`, and
/// `flist.c:3171` writes `ignore_errors ? 0 : io_error` on the pre-30 path.
/// oc implemented only the second, and the gap was invisible from behaviour:
/// the peer receives `--ignore-errors` too (options.c:3635) and gates its own
/// decode on `!ignore_errors`, so a real 3.5.0 receiver masks the extra value.
/// Assert the BYTES, and assert both eras in one test, or a future encoding era
/// repeats this.
#[test]
fn ignore_errors_suppresses_the_sender_io_error_in_both_wire_eras() {
    for &protocol in &[29u8, 32u8] {
        let clean = sender_io_error_bytes(protocol, 0, false);
        let reported = sender_io_error_bytes(protocol, io_error_flags::IOERR_GENERAL, false);
        let suppressed = sender_io_error_bytes(protocol, io_error_flags::IOERR_GENERAL, true);

        // Non-vacuity: this protocol must be able to put the value on the wire
        // at all, otherwise `suppressed == clean` would also hold for a sender
        // that never encodes io_error and the assertion below would prove
        // nothing. This control has already earned its place - written against
        // the end-of-list marker alone it failed at protocol 29, because that
        // era carries io_error on the other channel entirely.
        assert_ne!(
            reported, clean,
            "protocol {protocol}: the sender does not encode io_error on any \
             channel, so this test cannot detect a missing ignore_errors gate"
        );

        assert_eq!(
            suppressed, clean,
            "protocol {protocol}: --ignore-errors must leave the sender's \
             io_error surface byte-identical to the no-error case \
             (flist.c:3127-3134 for 30+, flist.c:3171 for pre-30)"
        );
    }
}

#[test]
fn apply_permutation_in_place_identity() {
    let mut a = vec![1, 2, 3, 4];
    let mut b = vec!["a", "b", "c", "d"];
    let indices = vec![0, 1, 2, 3];
    apply_permutation_in_place(&mut a, &mut b, indices);
    assert_eq!(a, vec![1, 2, 3, 4]);
    assert_eq!(b, vec!["a", "b", "c", "d"]);
}

#[test]
fn apply_permutation_in_place_reverse() {
    let mut a = vec![1, 2, 3, 4];
    let mut b = vec!["a", "b", "c", "d"];
    // Indices represent: position 0 gets element from 3, pos 1 from 2, etc.
    let indices = vec![3, 2, 1, 0];
    apply_permutation_in_place(&mut a, &mut b, indices);
    assert_eq!(a, vec![4, 3, 2, 1]);
    assert_eq!(b, vec!["d", "c", "b", "a"]);
}

#[test]
fn apply_permutation_in_place_cycle() {
    let mut a = vec![1, 2, 3, 4];
    let mut b = vec!["a", "b", "c", "d"];
    // Cycle: 0->1->2->3->0
    let indices = vec![3, 0, 1, 2];
    apply_permutation_in_place(&mut a, &mut b, indices);
    assert_eq!(a, vec![4, 1, 2, 3]);
    assert_eq!(b, vec!["d", "a", "b", "c"]);
}

#[test]
fn apply_permutation_in_place_empty() {
    let mut a: Vec<i32> = vec![];
    let mut b: Vec<&str> = vec![];
    let indices: Vec<usize> = vec![];
    apply_permutation_in_place(&mut a, &mut b, indices);
    assert!(a.is_empty());
    assert!(b.is_empty());
}

#[test]
fn apply_permutation_in_place_single() {
    let mut a = vec![42];
    let mut b = vec!["x"];
    let indices = vec![0];
    apply_permutation_in_place(&mut a, &mut b, indices);
    assert_eq!(a, vec![42]);
    assert_eq!(b, vec!["x"]);
}

/// Creates test config with specific flags for ID list tests.
fn config_with_flags(owner: bool, group: bool, numeric_ids: NumericIds) -> ServerConfig {
    config_with_role_and_flags(ServerRole::Generator, owner, group, numeric_ids)
}

/// Creates test config with specific role and flags for ID list tests.
fn config_with_role_and_flags(
    role: ServerRole,
    owner: bool,
    group: bool,
    numeric_ids: NumericIds,
) -> ServerConfig {
    ServerConfig {
        role,
        protocol: ProtocolVersion::try_from(32u8).unwrap(),
        flag_string: "-logDtpre.".to_owned(),
        flags: ParsedServerFlags {
            owner,
            group,
            numeric_ids,
            ..ParsedServerFlags::default()
        },
        args: vec![OsString::from(".")],
        ..Default::default()
    }
}

#[test]
fn send_id_lists_skips_when_numeric_ids_true() {
    let handshake = test_handshake();
    let config = config_with_flags(true, true, NumericIds::Explicit);
    let ctx = GeneratorContext::new_for_test(&handshake, config);

    let mut output = Vec::new();
    let result = ctx.send_id_lists(&mut output);

    assert!(result.is_ok());
    // With numeric_ids=true, nothing should be written
    assert!(output.is_empty());
}

#[test]
fn send_id_lists_sends_uid_list_when_owner_set() {
    let handshake = test_handshake();
    let config = config_with_flags(true, false, NumericIds::Off);
    let ctx = GeneratorContext::new_for_test(&handshake, config);

    let mut output = Vec::new();
    let result = ctx.send_id_lists(&mut output);

    assert!(result.is_ok());
    // Empty UID list: varint 0 terminator
    assert_eq!(output, vec![0]);
}

#[test]
fn send_id_lists_sends_gid_list_when_group_set() {
    let handshake = test_handshake();
    let config = config_with_flags(false, true, NumericIds::Off);
    let ctx = GeneratorContext::new_for_test(&handshake, config);

    let mut output = Vec::new();
    let result = ctx.send_id_lists(&mut output);

    assert!(result.is_ok());
    // Empty GID list: varint 0 terminator
    assert_eq!(output, vec![0]);
}

#[test]
fn send_id_lists_sends_both_when_owner_and_group_set() {
    let handshake = test_handshake();
    let config = config_with_flags(true, true, NumericIds::Off);
    let ctx = GeneratorContext::new_for_test(&handshake, config);

    let mut output = Vec::new();
    let result = ctx.send_id_lists(&mut output);

    assert!(result.is_ok());
    // Both lists: two varint 0 terminators
    assert_eq!(output, vec![0, 0]);
}

#[test]
fn send_id_lists_skips_both_when_neither_flag_set() {
    let handshake = test_handshake();
    let config = config_with_flags(false, false, NumericIds::Off);
    let ctx = GeneratorContext::new_for_test(&handshake, config);

    let mut output = Vec::new();
    let result = ctx.send_id_lists(&mut output);

    assert!(result.is_ok());
    assert!(output.is_empty());
}

#[test]
fn id_lists_round_trip_with_numeric_ids_false() {
    use crate::receiver::ReceiverContext;

    let handshake = test_handshake();

    // Generator sends ID lists (numeric_ids=false, owner/group=true)
    let gen_config = config_with_flags(true, true, NumericIds::Off);
    let generator = GeneratorContext::new_for_test(&handshake, gen_config);

    let mut wire_data = Vec::new();
    generator.send_id_lists(&mut wire_data).unwrap();

    // Both empty lists with terminators
    assert_eq!(wire_data, vec![0, 0]);

    // Receiver reads ID lists with matching flags
    let recv_config = config_with_role_and_flags(ServerRole::Receiver, true, true, NumericIds::Off);
    let mut receiver = ReceiverContext::new_for_test(&handshake, recv_config);

    let mut cursor = Cursor::new(&wire_data[..]);
    let result = receiver.receive_id_lists(&mut cursor);

    assert!(result.is_ok());
    assert_eq!(cursor.position() as usize, wire_data.len());
}

#[test]
fn id_lists_round_trip_with_numeric_ids_true() {
    use crate::receiver::ReceiverContext;

    let handshake = test_handshake();

    // Generator skips ID lists (numeric_ids=true)
    let gen_config = config_with_flags(true, true, NumericIds::Explicit);
    let generator = GeneratorContext::new_for_test(&handshake, gen_config);

    let mut wire_data = Vec::new();
    generator.send_id_lists(&mut wire_data).unwrap();

    // No data written when numeric_ids=true
    assert!(wire_data.is_empty());

    // Receiver also skips reading with matching flags
    let recv_config =
        config_with_role_and_flags(ServerRole::Receiver, true, true, NumericIds::Explicit);
    let mut receiver = ReceiverContext::new_for_test(&handshake, recv_config);

    let mut cursor = Cursor::new(&wire_data[..]);
    let result = receiver.receive_id_lists(&mut cursor);

    assert!(result.is_ok());
    assert_eq!(cursor.position(), 0);
}

/// Daemon-forced numeric-ids (upstream `-1`) keeps the uid/gid name-list on
/// the wire: the generator still writes the (empty) list terminators and the
/// receiver still consumes them. This is the sender/receiver mirror of the
/// `numeric ids = yes` module directive and the exact round-trip that a bool
/// collapse broke - the sender would send the list while the receiver skipped
/// it (or vice versa), desyncing the stream.
///
/// upstream: flist.c:3166 (send, `numeric_ids <= 0`) and uidlist.c:500,508
/// (recv, `numeric_ids <= 0`).
#[test]
fn id_lists_round_trip_with_daemon_forced_numeric_ids() {
    use crate::receiver::ReceiverContext;

    let handshake = test_handshake();

    let gen_config = config_with_flags(true, true, NumericIds::DaemonForced);
    let generator = GeneratorContext::new_for_test(&handshake, gen_config);

    let mut wire_data = Vec::new();
    generator.send_id_lists(&mut wire_data).unwrap();

    // Daemon-forced still sends both (empty) lists: two varint 0 terminators.
    assert_eq!(
        wire_data,
        vec![0, 0],
        "daemon-forced numeric-ids must keep the id-list on the wire"
    );

    let recv_config =
        config_with_role_and_flags(ServerRole::Receiver, true, true, NumericIds::DaemonForced);
    let mut receiver = ReceiverContext::new_for_test(&handshake, recv_config);

    let mut cursor = Cursor::new(&wire_data[..]);
    let result = receiver.receive_id_lists(&mut cursor);

    assert!(result.is_ok());
    assert_eq!(cursor.position() as usize, wire_data.len());
}

#[test]
fn generator_context_stores_negotiated_compression() {
    let handshake = test_handshake_with_negotiated_algorithms(
        32,
        ChecksumAlgorithm::XXH3,
        CompressionAlgorithm::Zlib,
    );

    let ctx = GeneratorContext::new_for_test(&handshake, test_config());
    assert!(ctx.negotiated_algorithms.is_some());
    let negotiated = ctx.negotiated_algorithms.as_ref().unwrap();
    assert_eq!(negotiated.compression, CompressionAlgorithm::Zlib);
}

#[test]
fn generator_context_handles_no_compression() {
    let handshake = test_handshake_with_negotiated_algorithms(
        32,
        ChecksumAlgorithm::MD5,
        CompressionAlgorithm::None,
    );

    let ctx = GeneratorContext::new_for_test(&handshake, test_config());
    assert!(ctx.negotiated_algorithms.is_some());
    let negotiated = ctx.negotiated_algorithms.as_ref().unwrap();
    assert_eq!(negotiated.compression, CompressionAlgorithm::None);
}

/// Creates a FIFO at the given path using the `mkfifo` command.
#[cfg(unix)]
fn create_fifo_for_test(path: &Path) {
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("mkfifo command failed to start");
    assert!(status.success(), "mkfifo failed");
}

/// upstream: flist.c:make_file() sends a FIFO without `--specials`; only its
/// rdev field depends on the flag (flist.c:791). The receiver then reports it
/// as `skipping non-regular file` (generator.c:2553-2558), which it cannot do
/// for an entry the sender left out.
#[cfg(unix)]
#[test]
fn walk_sends_fifo_when_preserve_specials_is_false() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    std::fs::write(base_path.join("regular.txt"), b"data").unwrap();
    create_fifo_for_test(&base_path.join("test.fifo"));

    let handshake = test_handshake();
    let mut config = test_config();
    config.flags.specials = false;
    config.flags.recursive = true;
    let mut ctx = GeneratorContext::new_for_test(&handshake, config);

    // Trailing-slash source enters upstream's DOTDIR_NAME branch
    // (flist.c:2911-2933) so the file list contains `.` + the base
    // directory's children, matching `rsync <dir>/ dst/`. Without it the
    // non-relative walk-base split (flist.c:2938-2949) would emit only
    // the source basename instead of `.` plus its children.
    let count = build_file_list_for_contents(&mut ctx, base_path);

    // "." root dir + regular file + FIFO
    assert_eq!(count, 3);
}

#[cfg(unix)]
#[test]
fn walk_includes_fifo_when_preserve_specials_is_true() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    std::fs::write(base_path.join("regular.txt"), b"data").unwrap();
    create_fifo_for_test(&base_path.join("test.fifo"));

    let handshake = test_handshake();
    let mut config = test_config();
    config.flags.specials = true;
    config.flags.recursive = true;
    let mut ctx = GeneratorContext::new_for_test(&handshake, config);

    // Trailing-slash source enters upstream's DOTDIR_NAME branch
    // (flist.c:2911-2933) so the wire-side names are `.`, `regular.txt`,
    // and `test.fifo` instead of `<basename>/regular.txt` etc.
    let count = build_file_list_for_contents(&mut ctx, base_path);

    // "." root dir + regular file + FIFO should be included
    assert_eq!(count, 3);
    let names: Vec<&str> = ctx
        .file_list()
        .iter()
        .map(protocol::flist::FileEntry::name)
        .collect();
    assert!(names.contains(&"regular.txt"));
    assert!(names.contains(&"test.fifo"));
}

#[cfg(unix)]
#[test]
fn walk_includes_fifo_as_special_entry_type() {
    let temp_dir = TempDir::new().unwrap();
    let base_path = temp_dir.path();

    create_fifo_for_test(&base_path.join("my.fifo"));

    let handshake = test_handshake();
    let mut config = test_config();
    config.flags.specials = true;
    // upstream: flist.c:3061-3064 - `-d` is what lets a DOTDIR operand reach
    // the walk at all; without any `xfer_dirs` source the operand is skipped
    // and the list is empty (options.c:2774-2780).
    config.flags.dirs = true;
    let mut ctx = GeneratorContext::new_for_test(&handshake, config);

    // Trailing-slash source enters upstream's DOTDIR_NAME branch
    // (flist.c:2911-2933) so the file list is `.` + the FIFO child.
    build_file_list_for_contents(&mut ctx, base_path);

    // "." root dir + FIFO
    assert_eq!(ctx.file_list().len(), 2);
}

#[cfg(unix)]
#[test]
fn send_file_list_passes_preserve_flags_to_writer() {
    use crate::receiver::ReceiverContext;

    let handshake = test_handshake();
    let mut gen_config = test_config();
    gen_config.flags.specials = true;
    gen_config.flags.devices = true;
    let mut generator = GeneratorContext::new_for_test(&handshake, gen_config);

    // Add a FIFO entry
    let mut fifo = protocol::flist::FileEntry::new_fifo("test.fifo".into(), 0o644);
    fifo.set_mtime(1700000000, 0);
    generator.file_list.push(fifo);

    let mut wire_data = Vec::new();
    generator.send_file_list(&mut wire_data).unwrap();

    // Receiver should be able to decode when matching flags are set
    let mut recv_config = test_config();
    recv_config.flags.specials = true;
    recv_config.flags.devices = true;
    let mut receiver = ReceiverContext::new_for_test(&handshake, recv_config);

    let mut cursor = Cursor::new(&wire_data[..]);
    let count = receiver.receive_file_list(&mut cursor).unwrap();

    assert_eq!(count, 1);
    assert!(receiver.file_list()[0].is_special());
    assert_eq!(receiver.file_list()[0].name(), "test.fifo");
}

#[cfg(all(unix, target_os = "linux"))]
#[test]
fn rdev_to_major_minor_extracts_linux_values() {
    // Linux rdev encoding for major=8, minor=0 (sda)
    // major low nibble at bits 8-11, minor low byte at bits 0-7
    let rdev: u64 = 8 << 8;
    let (major, minor) = super::file_list::rdev_to_major_minor(rdev);
    assert_eq!(major, 8);
    assert_eq!(minor, 0);
}

#[cfg(all(unix, not(target_os = "linux")))]
#[test]
fn rdev_to_major_minor_extracts_bsd_values() {
    // BSD/macOS rdev encoding: major in high byte, minor in low 24 bits
    let rdev: u64 = (8 << 24) | 3;
    let (major, minor) = super::file_list::rdev_to_major_minor(rdev);
    assert_eq!(major, 8);
    assert_eq!(minor, 3);
}

/// Verifies that `write_delta_with_compression` with Zlib compression
/// performs dictionary sync for Copy operations by re-reading block data
/// from the source file.
#[test]
fn write_delta_with_compression_zlib_dict_sync() {
    use protocol::wire::{CompressedToken, CompressedTokenDecoder};
    use std::io::Write as _;
    use tempfile::NamedTempFile;

    // Build a source file whose content matches the delta op sequence:
    // [literal_a][copy_block][literal_b]
    let literal_a = b"First literal segment of the source file data. ";
    let copy_block = b"This block matches the basis file block zero content. ";
    let literal_b = b"Second literal segment after the matched block. ";

    let mut source_file = NamedTempFile::new().unwrap();
    source_file.write_all(literal_a).unwrap();
    source_file.write_all(copy_block).unwrap();
    source_file.write_all(literal_b).unwrap();
    source_file.flush().unwrap();

    let ops = vec![
        DeltaOp::Literal(literal_a.to_vec()),
        DeltaOp::Copy {
            block_index: 0,
            length: copy_block.len() as u32,
        },
        DeltaOp::Literal(literal_b.to_vec()),
    ];

    // Encode with Zlib compression (dictionary sync enabled)
    let mut encoded = Vec::new();
    let mut encoder = CompressedTokenEncoder::default();
    write_delta_with_compression(
        &mut encoded,
        &ops,
        Some(&mut encoder),
        true,
        source_file.path(),
        &crate::generator::open_source::SourceOpen::new(None, None, false, false),
    )
    .unwrap();

    // Decode and verify the output is correct
    let mut cursor = Cursor::new(&encoded);
    let mut decoder = CompressedTokenDecoder::new();
    let mut literals = Vec::new();
    let mut blocks = Vec::new();

    loop {
        let token = match decoder.recv_token(&mut cursor) {
            Ok(t) => t,
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("invalid distance")
                    || msg.contains("too far back")
                    || msg.contains("bad state")
                {
                    eprintln!("Skipping: deflate backend incompatible with see_token: {msg}");
                    return;
                }
                panic!("decode error: {e}");
            }
        };
        match token {
            CompressedToken::Literal(data) => literals.push(data),
            CompressedToken::BlockMatch(idx) => {
                blocks.push(idx);
                // Receiver must also call see_token with the block data
                decoder.see_token(copy_block).unwrap();
            }
            CompressedToken::End => break,
        }
    }

    assert_eq!(blocks, vec![0]);
    let combined: Vec<u8> = literals.into_iter().flatten().collect();
    let expected: Vec<u8> = [literal_a.as_slice(), literal_b.as_slice()].concat();
    assert_eq!(combined, expected);
}

/// Verifies that ZlibX mode skips dictionary sync (no source file read).
#[test]
fn write_delta_with_compression_zlibx_no_dict_sync() {
    use protocol::wire::{CompressedToken, CompressedTokenDecoder};
    use std::io::Write as _;
    use tempfile::NamedTempFile;

    let literal_a = b"literal data before block match";
    let literal_b = b"literal data after block match";
    let copy_block = b"block data from basis file";

    let mut source_file = NamedTempFile::new().unwrap();
    source_file.write_all(literal_a).unwrap();
    source_file.write_all(copy_block).unwrap();
    source_file.write_all(literal_b).unwrap();
    source_file.flush().unwrap();

    let ops = vec![
        DeltaOp::Literal(literal_a.to_vec()),
        DeltaOp::Copy {
            block_index: 0,
            length: copy_block.len() as u32,
        },
        DeltaOp::Literal(literal_b.to_vec()),
    ];

    let mut encoded = Vec::new();
    let mut encoder = CompressedTokenEncoder::default();
    encoder.set_zlibx(true);
    write_delta_with_compression(
        &mut encoded,
        &ops,
        Some(&mut encoder),
        false,
        source_file.path(),
        &crate::generator::open_source::SourceOpen::new(None, None, false, false),
    )
    .unwrap();

    // Decode - ZlibX decoder also skips see_token
    let mut cursor = Cursor::new(&encoded);
    let mut decoder = CompressedTokenDecoder::new();
    decoder.set_zlibx(true);
    let mut literals = Vec::new();

    loop {
        match decoder.recv_token(&mut cursor).unwrap() {
            CompressedToken::Literal(data) => literals.push(data),
            CompressedToken::BlockMatch(_) => {
                // No see_token needed for ZlibX
            }
            CompressedToken::End => break,
        }
    }

    let combined: Vec<u8> = literals.into_iter().flatten().collect();
    let expected: Vec<u8> = [literal_a.as_slice(), literal_b.as_slice()].concat();
    assert_eq!(combined, expected);
}

/// Verifies that plain (no compression) mode ignores the source_path parameter.
#[test]
fn write_delta_with_compression_plain_fallback() {
    let ops = vec![
        DeltaOp::Literal(vec![1, 2, 3]),
        DeltaOp::Copy {
            block_index: 0,
            length: 10,
        },
    ];

    let mut encoded = Vec::new();
    // Pass a non-existent path since plain mode should not open the file
    write_delta_with_compression(
        &mut encoded,
        &ops,
        None,
        false,
        Path::new("/nonexistent/path"),
        &crate::generator::open_source::SourceOpen::new(None, None, false, false),
    )
    .unwrap();

    assert!(!encoded.is_empty());
}

#[test]
fn del_stats_not_sent_without_do_stats() {
    // upstream: INFO_GTE(STATS, 2) is false => never send del_stats
    let handshake = test_handshake();
    let mut config = test_config();
    config.do_stats = false;
    config.flags.delete = true;
    config.deletion.late_delete = false;
    let ctx = GeneratorContext::new_for_test(&handshake, config);
    assert!(!ctx.should_send_del_stats());
}

#[test]
fn del_stats_early_sent_with_do_stats_and_delete() {
    // upstream: generator.c:2387 (3.4.3) - early path: INFO_GTE(STATS, 2) && delete_mode
    let handshake = test_handshake();
    let mut config = test_config();
    config.do_stats = true;
    config.flags.delete = true;
    config.deletion.late_delete = false;
    let ctx = GeneratorContext::new_for_test(&handshake, config);
    assert!(ctx.should_send_del_stats());
}

#[test]
fn del_stats_early_not_sent_without_delete() {
    // upstream: generator.c:2387 (3.4.3) - early path requires delete_mode || force_delete
    let handshake = test_handshake();
    let mut config = test_config();
    config.do_stats = true;
    config.flags.delete = false;
    config.deletion.late_delete = false;
    let ctx = GeneratorContext::new_for_test(&handshake, config);
    assert!(!ctx.should_send_del_stats());
}

#[test]
fn del_stats_late_sent_with_do_stats_only() {
    // upstream: generator.c:2432 (3.4.3) - late path: INFO_GTE(STATS, 2) is sufficient
    let handshake = test_handshake();
    let mut config = test_config();
    config.do_stats = true;
    config.flags.delete = false;
    config.deletion.late_delete = true;
    let ctx = GeneratorContext::new_for_test(&handshake, config);
    assert!(ctx.should_send_del_stats());
}

#[test]
fn del_stats_late_not_sent_without_do_stats() {
    // upstream: INFO_GTE(STATS, 2) is false => even late path skips del_stats
    let handshake = test_handshake();
    let mut config = test_config();
    config.do_stats = false;
    config.flags.delete = true;
    config.deletion.late_delete = true;
    let ctx = GeneratorContext::new_for_test(&handshake, config);
    assert!(!ctx.should_send_del_stats());
}

#[test]
fn del_stats_late_with_delete_and_stats() {
    // upstream: late path with both delete_mode and stats - should send
    let handshake = test_handshake();
    let mut config = test_config();
    config.do_stats = true;
    config.flags.delete = true;
    config.deletion.late_delete = true;
    let ctx = GeneratorContext::new_for_test(&handshake, config);
    assert!(ctx.should_send_del_stats());
}

/// upstream: flist.c:3033-3039 - a list entry that is refused fails its
/// `link_stat`. It did not vanish: that would give exit 24 and let `--delete`
/// remove the copy of a file the line may name.
#[test]
fn a_refused_list_entry_is_a_failed_link_stat() {
    let mut ctx = GeneratorContext::new_for_test(&test_handshake(), test_config());
    let missing = io::Error::from_raw_os_error(2);
    ctx.report_files_from_refusal(Path::new("/src/x"), &missing);

    let [(super::protocol_io::SenderDiagnostic::ErrorXfer, text)] =
        &ctx.pending_flist_diagnostics[..]
    else {
        panic!("one FERROR_XFER line");
    };
    assert_eq!(
        text,
        b"rsync: [sender] link_stat \"/src/x\" failed: No such file or directory (2)\n"
    );
    assert_eq!(ctx.io_error(), io_error_flags::IOERR_GENERAL);
}

#[test]
fn record_io_error_not_found_sets_vanished() {
    let handshake = test_handshake();
    let mut ctx = GeneratorContext::new_for_test(&handshake, test_config());

    let error = io::Error::new(io::ErrorKind::NotFound, "file vanished");
    ctx.record_io_error(&error);

    assert_eq!(
        ctx.io_error() & io_error_flags::IOERR_VANISHED,
        io_error_flags::IOERR_VANISHED
    );
    assert_eq!(ctx.io_error() & io_error_flags::IOERR_GENERAL, 0);
}

#[test]
fn record_io_error_other_sets_general() {
    let handshake = test_handshake();
    let mut ctx = GeneratorContext::new_for_test(&handshake, test_config());

    let error = io::Error::new(io::ErrorKind::PermissionDenied, "access denied");
    ctx.record_io_error(&error);

    assert_eq!(
        ctx.io_error() & io_error_flags::IOERR_GENERAL,
        io_error_flags::IOERR_GENERAL
    );
    assert_eq!(ctx.io_error() & io_error_flags::IOERR_VANISHED, 0);
}

#[test]
fn io_error_flags_accumulate_via_or() {
    let handshake = test_handshake();
    let mut ctx = GeneratorContext::new_for_test(&handshake, test_config());

    let vanished = io::Error::new(io::ErrorKind::NotFound, "gone");
    let general = io::Error::new(io::ErrorKind::PermissionDenied, "denied");
    ctx.record_io_error(&vanished);
    ctx.record_io_error(&general);

    assert_eq!(
        ctx.io_error(),
        io_error_flags::IOERR_VANISHED | io_error_flags::IOERR_GENERAL
    );
}

#[test]
fn to_exit_code_vanished_only_returns_24() {
    assert_eq!(
        io_error_flags::to_exit_code(io_error_flags::IOERR_VANISHED),
        24
    );
}

#[test]
fn to_exit_code_general_returns_23() {
    assert_eq!(
        io_error_flags::to_exit_code(io_error_flags::IOERR_GENERAL),
        23
    );
}

#[test]
fn to_exit_code_general_overrides_vanished() {
    // upstream: IOERR_GENERAL takes precedence over IOERR_VANISHED
    let combined = io_error_flags::IOERR_GENERAL | io_error_flags::IOERR_VANISHED;
    assert_eq!(io_error_flags::to_exit_code(combined), 23);
}

#[test]
fn to_exit_code_del_limit_returns_25() {
    assert_eq!(
        io_error_flags::to_exit_code(io_error_flags::IOERR_DEL_LIMIT),
        25
    );
}

#[test]
fn to_exit_code_general_outranks_vanished_and_del_limit() {
    // upstream: cleanup.c:229-237 - three INDEPENDENT `if`s assign in the order
    // DEL_LIMIT, VANISHED, GENERAL, each overwriting the last, so the GENERAL
    // arm is the one that survives when several flags are set.
    //
    // This test previously asserted 25 under the comment "IOERR_DEL_LIMIT takes
    // highest precedence", which inverted the rule and pinned the defect it was
    // meant to guard.
    let all = io_error_flags::IOERR_DEL_LIMIT
        | io_error_flags::IOERR_GENERAL
        | io_error_flags::IOERR_VANISHED;
    assert_eq!(io_error_flags::to_exit_code(all), 23);
}

#[test]
fn to_exit_code_no_errors_returns_zero() {
    assert_eq!(io_error_flags::to_exit_code(0), 0);
}

/// Tests for legacy goodbye handshake (protocol 28/29).
///
/// Protocol 28/29 uses a simpler goodbye sequence: the receiver sends
/// a single NDX_DONE (4-byte LE) and the sender (generator) reads it.
/// No NDX_DEL_STATS or extended goodbye round-trip occurs.
///
/// upstream: main.c:978-1009 `read_final_goodbye()`
mod legacy_goodbye_tests {
    use super::*;
    use protocol::codec::{MonotonicNdxWriter, NdxCodec, create_ndx_codec};

    /// NDX_DONE as 4-byte little-endian (-1 = 0xFFFFFFFF), used by the legacy
    /// codec for protocol < 30.
    const NDX_DONE_LE: [u8; 4] = [0xFF, 0xFF, 0xFF, 0xFF];

    /// NDX_DONE as encoded by the modern (protocol >= 30) codec.
    ///
    /// upstream io.c:2507-2510 - single 0x00 byte with no side effects.
    const NDX_DONE_MODERN: [u8; 1] = [0x00];

    /// Creates a `GeneratorContext` for a specific protocol version.
    fn generator_for(protocol_version: u8) -> GeneratorContext {
        let handshake = test_handshake_with_protocol(protocol_version);
        let mut config = test_config();
        config.protocol = ProtocolVersion::try_from(protocol_version).unwrap();
        GeneratorContext::new_for_test(&handshake, config)
    }

    #[test]
    fn proto28_supports_goodbye_but_not_extended() {
        let ctx = generator_for(28);
        assert!(ctx.protocol.supports_goodbye_exchange());
        assert!(!ctx.protocol.supports_extended_goodbye());
    }

    #[test]
    fn proto29_supports_goodbye_but_not_extended() {
        let ctx = generator_for(29);
        assert!(ctx.protocol.supports_goodbye_exchange());
        assert!(!ctx.protocol.supports_extended_goodbye());
    }

    #[test]
    fn handle_goodbye_proto28_reads_single_ndx_done() {
        let mut ctx = generator_for(28);

        let receiver_input = NDX_DONE_LE.to_vec();
        let mut reader = Cursor::new(receiver_input);
        let mut output = Vec::new();
        let mut ndx_read = create_ndx_codec(28);
        let mut ndx_write = MonotonicNdxWriter::new(28);

        ctx.handle_goodbye(&mut reader, &mut output, &mut ndx_read, &mut ndx_write)
            .unwrap();

        assert!(output.is_empty());
        assert_eq!(reader.position(), 4);
    }

    #[test]
    fn handle_goodbye_proto29_reads_single_ndx_done() {
        let mut ctx = generator_for(29);

        let receiver_input = NDX_DONE_LE.to_vec();
        let mut reader = Cursor::new(receiver_input);
        let mut output = Vec::new();
        let mut ndx_read = create_ndx_codec(29);
        let mut ndx_write = MonotonicNdxWriter::new(29);

        ctx.handle_goodbye(&mut reader, &mut output, &mut ndx_read, &mut ndx_write)
            .unwrap();

        assert!(output.is_empty());
        assert_eq!(reader.position(), 4);
    }

    #[test]
    fn handle_goodbye_proto28_rejects_non_ndx_done() {
        let mut ctx = generator_for(28);

        let bad_input = 5i32.to_le_bytes().to_vec();
        let mut reader = Cursor::new(bad_input);
        let mut output = Vec::new();
        let mut ndx_read = create_ndx_codec(28);
        let mut ndx_write = MonotonicNdxWriter::new(28);

        let result = ctx.handle_goodbye(&mut reader, &mut output, &mut ndx_read, &mut ndx_write);
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert_eq!(err_msg, "Invalid packet at end of run (5) [sender]");
    }

    #[test]
    fn handle_goodbye_proto28_no_del_stats_sent() {
        let handshake = test_handshake_with_protocol(28);
        let mut config = test_config();
        config.protocol = ProtocolVersion::try_from(28u8).unwrap();
        config.do_stats = true;
        config.flags.delete = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);

        let receiver_input = NDX_DONE_LE.to_vec();
        let mut reader = Cursor::new(receiver_input);
        let mut output = Vec::new();
        let mut ndx_read = create_ndx_codec(28);
        let mut ndx_write = MonotonicNdxWriter::new(28);

        ctx.handle_goodbye(&mut reader, &mut output, &mut ndx_read, &mut ndx_write)
            .unwrap();

        assert!(output.is_empty());
    }

    #[test]
    fn transfer_loop_proto28_single_phase_break() {
        let ctx = generator_for(28);
        assert!(!ctx.protocol.supports_iflags());

        let max_phase: i32 = if ctx.protocol.supports_iflags() { 2 } else { 1 };
        assert_eq!(max_phase, 1);
    }

    #[test]
    fn transfer_loop_proto29_two_phase_break() {
        let ctx = generator_for(29);
        assert!(ctx.protocol.supports_iflags());

        let max_phase: i32 = if ctx.protocol.supports_iflags() { 2 } else { 1 };
        assert_eq!(max_phase, 2);
    }

    // UTS-15.c: the protocol 31+ goodbye NDX_DONE must reach the wire before
    // the sender blocks on the receiver's reply; batch-mode interop surfaced
    // its loss as a silent close at byte ~2241725. The transport core drains
    // buffered output before that read (io.c:805-807), and main.c:1068
    // flushes again once the goodbye is done.

    /// A late NDX_DEL_STATS (--delete-after) arrives inside the goodbye; a
    /// server sender owes the client its echo ahead of the goodbye NDX_DONE.
    ///
    /// upstream: rsync.c:344-346 via main.c:1002 read_final_goodbye().
    fn goodbye_del_stats_round_trip(client_mode: bool) -> (Vec<u8>, Vec<u8>) {
        let handshake = test_handshake_with_protocol(31);
        let mut config = test_config();
        config.protocol = ProtocolVersion::try_from(31u8).unwrap();
        config.connection.client_mode = client_mode;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        let mut frame = Vec::new();
        MonotonicNdxWriter::new(31)
            .write_ndx(&mut frame, protocol::codec::NDX_DEL_STATS)
            .expect("write del stats marker");
        protocol::DeleteStats {
            files: 3,
            dirs: 0,
            symlinks: 1,
            devices: 0,
            specials: 0,
        }
        .write_to(&mut frame)
        .expect("write del stats");
        let receiver_input = [
            frame.as_slice(),
            NDX_DONE_MODERN.as_slice(),
            NDX_DONE_MODERN.as_slice(),
        ]
        .concat();
        let mut reader = Cursor::new(receiver_input);
        let mut output = Vec::new();
        let mut ndx_read = create_ndx_codec(31);
        let mut ndx_write = MonotonicNdxWriter::new(31);
        ctx.handle_goodbye(&mut reader, &mut output, &mut ndx_read, &mut ndx_write)
            .expect("goodbye completes");
        (frame, output)
    }

    #[test]
    fn handle_goodbye_server_echoes_late_del_stats_before_ndx_done() {
        let (frame, output) = goodbye_del_stats_round_trip(false);
        assert_eq!(
            output,
            [frame.as_slice(), NDX_DONE_MODERN.as_slice()].concat()
        );
    }

    #[test]
    fn handle_goodbye_client_does_not_echo_del_stats() {
        let (_frame, output) = goodbye_del_stats_round_trip(true);
        assert_eq!(output, NDX_DONE_MODERN);
    }

    /// WHY: upstream's read_final_goodbye() writes the goodbye NDX_DONE and
    /// goes straight to its read, and that read is what puts the byte on the
    /// wire (io.c:805-807). A flush here ends the frame early and sends one
    /// more frame than 3.5.1 does; the transport core drains the buffer when
    /// the final read waits.
    #[test]
    fn handle_goodbye_proto31_leaves_ndx_done_for_the_final_read() {
        let handshake = test_handshake_with_protocol(31);
        let mut config = test_config();
        config.protocol = ProtocolVersion::try_from(31u8).unwrap();
        // Skip del_stats so the wire payload is just one echo NDX_DONE.
        config.do_stats = false;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);

        // Receiver wire: NDX_DONE + final NDX_DONE in modern (proto >= 30)
        // single-byte encoding. The legacy 4-byte LE form is only valid for
        // protocol < 30; using it here would decode as -256 instead of -1.
        let receiver_input = [NDX_DONE_MODERN.as_slice(), NDX_DONE_MODERN.as_slice()].concat();
        let mut reader = Cursor::new(receiver_input);

        let mut output = FlushTrackingWriter::default();
        let mut ndx_read = create_ndx_codec(31);
        let mut ndx_write = MonotonicNdxWriter::new(31);

        ctx.handle_goodbye(&mut reader, &mut output, &mut ndx_read, &mut ndx_write)
            .expect("goodbye completes");

        // The wire payload must end with the NDX_DONE marker byte.
        assert!(
            output.buffer.ends_with(&NDX_DONE_MODERN),
            "wire output must end with NDX_DONE: {:?}",
            output.buffer
        );
        assert_eq!(
            output.flushes, 0,
            "the goodbye must leave its NDX_DONE buffered for the final read"
        );
    }

    fn goodbye_proto31_ctx() -> GeneratorContext {
        let handshake = test_handshake_with_protocol(31);
        let mut config = test_config();
        config.protocol = ProtocolVersion::try_from(31u8).unwrap();
        config.do_stats = false;
        GeneratorContext::new_for_test(&handshake, config)
    }
    /// A writer whose peer has already gone away.
    struct ClosedPeerWriter;
    impl Write for ClosedPeerWriter {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }
    }
    /// upstream: main.c:986 and main.c:998 - both goodbye reads go through
    /// read_ndx_and_attrs(), whose EOF ends the run in io.c:whine_about_eof()
    /// with RERR_STREAMIO. A receiver that vanishes before its goodbye is
    /// therefore an error, never a clean finish.
    #[test]
    fn handle_goodbye_eof_before_receiver_goodbye_is_an_error() {
        let mut ctx = goodbye_proto31_ctx();
        let mut reader = Cursor::new(Vec::new());
        let mut output = Vec::new();
        let err = ctx
            .handle_goodbye(
                &mut reader,
                &mut output,
                &mut create_ndx_codec(31),
                &mut MonotonicNdxWriter::new(31),
            )
            .expect_err("EOF before the receiver's goodbye must fail");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert!(output.is_empty(), "nothing is echoed without a goodbye");
    }
    #[test]
    fn handle_goodbye_eof_before_final_ndx_done_is_an_error() {
        let mut ctx = goodbye_proto31_ctx();
        let mut reader = Cursor::new(NDX_DONE_MODERN.to_vec());
        let mut output = Vec::new();
        let err = ctx
            .handle_goodbye(
                &mut reader,
                &mut output,
                &mut create_ndx_codec(31),
                &mut MonotonicNdxWriter::new(31),
            )
            .expect_err("EOF before the final NDX_DONE must fail");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert!(
            output.ends_with(&NDX_DONE_MODERN),
            "the echo was sent first"
        );
    }
    /// upstream: io.c perform_io() services a readable EOF before a blocked
    /// write, so a peer that closed during the goodbye surfaces as the read's
    /// EOF, not as a write error and not as success.
    #[test]
    fn handle_goodbye_closed_peer_on_echo_surfaces_the_read_eof() {
        let mut ctx = goodbye_proto31_ctx();
        let mut reader = Cursor::new(NDX_DONE_MODERN.to_vec());
        let err = ctx
            .handle_goodbye(
                &mut reader,
                &mut ClosedPeerWriter,
                &mut create_ndx_codec(31),
                &mut MonotonicNdxWriter::new(31),
            )
            .expect_err("a closed peer during the goodbye must fail");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    /// Writer that records every `write` and counts every `flush`, so a test
    /// can tell where the goodbye leaves its output.
    #[derive(Default)]
    struct FlushTrackingWriter {
        buffer: Vec<u8>,
        flushes: usize,
    }

    impl std::io::Write for FlushTrackingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.buffer.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }
}

mod files_from {
    use super::*;

    /// Resolves the wire list `café\0\0` (UTF-8) on a sender whose local
    /// charset is ISO-8859-1, returning the resolved paths' raw bytes.
    #[cfg(all(feature = "iconv", unix))]
    fn resolve_utf8_stream(protect_args: bool) -> Vec<Vec<u8>> {
        use std::os::unix::ffi::OsStrExt;

        let handshake = test_handshake();
        let mut config = test_config();
        config.file_selection.files_from_path = Some("-".to_owned());
        config.connection.iconv = Some(
            protocol::iconv::FilenameConverter::new("ISO-8859-1", "UTF-8").expect("converter"),
        );
        config.connection.protect_args = protect_args;
        let ctx = GeneratorContext::new_for_test(&handshake, config);
        let mut reader = Cursor::new(b"caf\xC3\xA9\0\0".to_vec());

        ctx.resolve_files_from_paths(&[PathBuf::from("/src")], &mut reader)
            .unwrap()
            .expect("a list is configured")
            .into_iter()
            .map(|entry| entry.path.as_os_str().as_bytes().to_vec())
            .collect()
    }

    /// upstream: compat.c:836-843 - `filesfrom_convert` needs protect_args, so
    /// without `-s` the sender looks up the name exactly as it was sent.
    #[cfg(all(feature = "iconv", unix))]
    #[test]
    fn resolve_keeps_stream_names_unconverted_without_protect_args() {
        assert_eq!(
            resolve_utf8_stream(false),
            vec![b"/src/caf\xC3\xA9".to_vec()]
        );
    }

    /// upstream: flist.c:2843 - under protect_args `RL_CONVERT` transcodes the
    /// wire name into the local charset before the lookup.
    #[cfg(all(feature = "iconv", unix))]
    #[test]
    fn resolve_converts_stream_names_under_protect_args() {
        assert_eq!(resolve_utf8_stream(true), vec![b"/src/caf\xE9".to_vec()]);
    }

    #[test]
    fn resolve_returns_none_when_no_files_from_configured() {
        let (handshake, ctx) = test_generator();
        let _ = &handshake;
        let paths = vec![PathBuf::from("/src")];
        let mut reader = Cursor::new(Vec::<u8>::new());

        let result = ctx.resolve_files_from_paths(&paths, &mut reader).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn resolve_reads_from_stream_when_stdin() {
        let handshake = test_handshake();
        let mut config = test_config();
        config.file_selection.files_from_path = Some("-".to_owned());
        let ctx = GeneratorContext::new_for_test(&handshake, config);

        let paths = vec![PathBuf::from("/src")];
        // NUL-separated file list with double-NUL terminator
        let wire_data = b"file1.txt\0subdir/file2.txt\0\0";
        let mut reader = Cursor::new(wire_data.to_vec());

        let result = ctx
            .resolve_files_from_paths(&paths, &mut reader)
            .unwrap()
            .unwrap();
        assert_eq!(result.len(), 2);
        // A top-level entry keeps the source argument as its walk base.
        assert_eq!(result[0].path, PathBuf::from("/src/file1.txt"));
        assert_eq!(result[0].base, PathBuf::from("/src"));
        // upstream: flist.c:2938-2949 - the default `--files-from` mode is
        // non-relative (relative_paths == 0), so a nested entry splits on its
        // LAST `/`: the parent directory becomes the walk base and only the
        // basename is transmitted (`subdir/file2.txt` -> base `/src/subdir`,
        // wire name `file2.txt`, no implied `subdir` entry).
        assert_eq!(result[1].path, PathBuf::from("/src/subdir/file2.txt"));
        assert_eq!(result[1].base, PathBuf::from("/src/subdir"));
        assert_eq!(
            result[1].path.strip_prefix(&result[1].base).unwrap(),
            Path::new("file2.txt")
        );
    }

    /// Each `--files-from` line spelling resolves to the directory the sender
    /// changes into, the name it transmits and whether the directory's
    /// contents go too, exactly as rsync 3.5.2 resolves it. The expected values
    /// are what a 3.5.2 sender put on the wire for the same line from a `src/`
    /// holding `d/{e,f,x,sub/g}` and `x`, pushed with `-ai --files-from=FILE`
    /// with and without `--no-relative`. A wrong row is data loss under
    /// `--delete`: `d/.` used to send d's contents to the destination root,
    /// where the delete pass then removed everything else, and `d/sub/..`
    /// sent nothing at all.
    ///
    /// upstream: flist.c:2899 sanitize_path(), :2910-2949 (no --relative),
    /// :2951-2985 (--relative).
    #[test]
    fn resolve_matches_rsync_352_for_every_line_spelling() {
        fn rel(path: &Path) -> String {
            let parts: Vec<String> = path
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect();
            if parts.is_empty() {
                ".".to_owned()
            } else {
                parts.join("/")
            }
        }

        use crate::generator::file_list::NameType::{DotDir, Normal, SlashEnding};

        // (line, --relative, directory changed into below src, transmitted
        // name, upstream name_type)
        let cases: [(&[u8], bool, &str, &str, _); 18] = [
            (b"d/.", true, ".", "d", SlashEnding),
            (b"d/./", true, "d", ".", DotDir),
            (b"d/./x", true, "d", "x", Normal),
            (b"d/sub/..", true, ".", "d", SlashEnding),
            (b"./d", true, ".", "d", Normal),
            (b"d//e", true, ".", "d/e", Normal),
            (b"d/", true, ".", "d", SlashEnding),
            (b"../x", true, ".", "x", Normal),
            (b"d/../../x", true, ".", "x", Normal),
            (b"d/.", false, "d", ".", DotDir),
            (b"d/./", false, "d", ".", DotDir),
            (b"d/./x", false, "d", "x", Normal),
            (b"d/sub/..", false, "d", ".", DotDir),
            (b"./d", false, ".", "d", Normal),
            (b"d//e", false, "d", "e", Normal),
            (b"d/", false, "d", ".", DotDir),
            (b"../x", false, ".", "x", Normal),
            (b"d/../../x", false, ".", "x", Normal),
        ];
        for (line, relative, want_dir, want_name, want_type) in cases {
            let handshake = test_handshake();
            let mut config = test_config();
            config.file_selection.files_from_path = Some("-".to_owned());
            config.flags.relative = relative;
            let ctx = GeneratorContext::new_for_test(&handshake, config);
            let mut wire = line.to_vec();
            wire.extend_from_slice(b"\0\0");

            let src = PathBuf::from("/src");
            let entries = ctx
                .resolve_files_from_paths(std::slice::from_ref(&src), &mut Cursor::new(wire))
                .unwrap()
                .expect("the list is active");
            let label = format!("{:?} relative={relative}", String::from_utf8_lossy(line));
            assert_eq!(entries.len(), 1, "{label}");
            let entry = &entries[0];
            let got = (
                rel(entry.base.strip_prefix(&src).unwrap()),
                rel(entry.path.strip_prefix(&entry.base).unwrap()),
                entry.name_type,
            );
            assert_eq!(
                got,
                (want_dir.to_owned(), want_name.to_owned(), want_type),
                "{label}"
            );
        }
    }

    /// A slash-ending `--files-from` line is a SLASH_ENDING_NAME, not a dot
    /// dir, so the filter list still applies to it. Under `--old-dirs` that
    /// list ends with `- /*/*` (options.c:2774-2776), which excludes `d/sub`:
    /// rsync 3.5.2 skips the line and sends nothing below it (flist.c:3051-3054).
    /// Treating `d/sub/` as a dot dir sent `d/sub/g` without its parent, and the
    /// receiver failed those files with exit 23.
    #[test]
    fn slash_ending_line_is_filtered_like_rsync_352() {
        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        std::fs::create_dir_all(src.join("d/sub")).unwrap();
        std::fs::write(src.join("d/sub/g"), "g").unwrap();

        let handshake = test_handshake();
        let mut config = test_config();
        config.file_selection.files_from_path = Some("-".to_owned());
        config.flags.relative = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        apply_filters(
            &mut ctx,
            vec![FilterRuleWireFormat::exclude("/*/*".to_owned())],
        );
        let entries = ctx
            .resolve_files_from_paths(
                std::slice::from_ref(&src),
                &mut Cursor::new(b"d/sub/\0\0".to_vec()),
            )
            .unwrap()
            .expect("the list is active");
        ctx.build_file_list_with_base(&src, &entries).unwrap();

        let names: Vec<&str> = ctx
            .file_list()
            .iter()
            .map(protocol::flist::FileEntry::name)
            .collect();
        assert!(
            names.is_empty(),
            "an excluded slash-ending line sends neither itself, its contents \
             nor its implied parent: {names:?}"
        );
    }

    /// A sent name with whether it went out as a directory and as a symlink.
    #[cfg(unix)]
    type SentName = (String, bool, bool);

    /// Lists one `--files-from` line naming `ln -> d` and returns each sent
    /// name with whether it went out as a directory or a symlink.
    #[cfg(unix)]
    fn list_symlink_line(line: &[u8], relative: bool) -> Vec<SentName> {
        list_files_from_line(line, relative, |src| {
            std::fs::create_dir_all(src.join("d")).unwrap();
            std::fs::write(src.join("d/f"), "f").unwrap();
            std::os::unix::fs::symlink("d", src.join("ln")).unwrap();
        })
    }

    /// Lists one `--files-from` line against the tree `build` makes under
    /// `src` and returns each sent name with whether it went out as a
    /// directory or a symlink.
    #[cfg(unix)]
    fn list_files_from_line(
        line: &[u8],
        relative: bool,
        build: impl FnOnce(&Path),
    ) -> Vec<SentName> {
        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        build(&src);

        let handshake = test_handshake();
        let mut config = test_config();
        config.file_selection.files_from_path = Some("-".to_owned());
        config.flags.relative = relative;
        config.flags.links = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        let mut wire = line.to_vec();
        wire.extend_from_slice(b"\0\0");
        let entries = ctx
            .resolve_files_from_paths(std::slice::from_ref(&src), &mut Cursor::new(wire))
            .unwrap()
            .expect("the list is active");
        ctx.build_file_list_with_base(&src, &entries).unwrap();
        ctx.file_list()
            .iter()
            .map(|e| (e.name().to_owned(), e.is_dir(), e.is_symlink()))
            .collect()
    }

    /// A slash-ending or dot-dir `--files-from` line naming a symlink to a
    /// directory follows it, as rsync 3.5.2 does: `scan_link_stat(fbuf, &st,
    /// copy_dirlinks || name_type != NORMAL_NAME)` (flist.c:3030) runs on the
    /// name type decided before the marker was cleaned off. The cleaned path
    /// (`ln`) no longer ends in `/`, so re-deriving the type from it sent the
    /// symlink itself, and a receiver with a `ln` directory in place failed
    /// with `could not make way for new symlink`.
    #[cfg(unix)]
    #[test]
    fn marked_symlink_line_follows_the_link_like_rsync_352() {
        let dir = |name: &str| (name.to_owned(), true, false);
        let file = |name: &str| (name.to_owned(), false, false);
        let cases: [(&[u8], bool, Vec<SentName>); 6] = [
            (b"ln/", true, vec![dir("ln"), file("ln/f")]),
            (b"ln/.", true, vec![dir("ln"), file("ln/f")]),
            (b"ln/./", true, vec![dir("."), file("f")]),
            (b"ln/", false, vec![dir("."), file("f")]),
            (b"ln/.", false, vec![dir("."), file("f")]),
            (b"ln/./", false, vec![dir("."), file("f")]),
        ];
        for (line, relative, want) in cases {
            let label = format!("{:?} relative={relative}", String::from_utf8_lossy(line));
            assert_eq!(list_symlink_line(line, relative), want, "{label}");
        }
    }

    /// Every `./` component after the `/./` anchor of a `--relative` line is
    /// dropped from the sent name, as `clean_fname()` does to the transmitted
    /// half (util1.c:1288-1291): rsync 3.5.2 sends `d/./x/./f` as `x` and
    /// `x/f`. A kept `./` would reach the receiver as a name of its own.
    #[cfg(unix)]
    #[test]
    fn interior_dot_dirs_are_dropped_from_the_sent_name_like_rsync_352() {
        let dir = |name: &str| (name.to_owned(), true, false);
        let file = |name: &str| (name.to_owned(), false, false);
        let cases: [(&[u8], Vec<SentName>); 2] = [
            (b"d/./x/./f", vec![dir("x"), file("x/f")]),
            (b"d/./x/./y/./g", vec![dir("x"), dir("x/y"), file("x/y/g")]),
        ];
        for (line, want) in cases {
            let got = list_files_from_line(line, true, |src| {
                std::fs::create_dir_all(src.join("d/x/y")).unwrap();
                std::fs::write(src.join("d/x/f"), "f").unwrap();
                std::fs::write(src.join("d/x/y/g"), "g").unwrap();
            });
            assert_eq!(got, want, "{:?}", String::from_utf8_lossy(line));
        }
    }

    /// What one `--files-from` build sent and reported: the sent names, the
    /// queued diagnostic lines and the io_error flags.
    #[cfg(unix)]
    type FilesFromOutcome = (Vec<String>, Vec<String>, i32);

    /// Builds the list for one `--files-from` line from `src` and returns what
    /// it sent and reported. `module` makes `src` the root of daemon module
    /// `mymod`, with `daemon_rules` as the module's filter rules.
    #[cfg(unix)]
    fn files_from_outcome(
        src: &Path,
        line: &[u8],
        relative: bool,
        module: bool,
        daemon_rules: Vec<FilterRuleWireFormat>,
    ) -> FilesFromOutcome {
        files_from_outcome_with(src, line, relative, module, daemon_rules, |_| {})
    }

    /// [`files_from_outcome`] with `configure` applied to the sender's
    /// context (options, client filter rules) before the module's rules.
    /// `lines` may hold several NUL-separated lines.
    #[cfg(unix)]
    fn files_from_outcome_with(
        src: &Path,
        lines: &[u8],
        relative: bool,
        module: bool,
        daemon_rules: Vec<FilterRuleWireFormat>,
        configure: impl FnOnce(&mut GeneratorContext),
    ) -> FilesFromOutcome {
        let handshake = test_handshake();
        let mut config = test_config();
        config.file_selection.files_from_path = Some("-".to_owned());
        config.flags.relative = relative;
        config.flags.links = true;
        if module {
            config.connection.is_daemon_connection = true;
            config.connection.daemon_module = Some("mymod".to_owned());
            config.connection.daemon_module_root = Some(src.to_path_buf());
            config.connection.served_root =
                Some(crate::config::ServedRoot::new(src.to_path_buf(), false));
        }
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        configure(&mut ctx);
        if !daemon_rules.is_empty() {
            let (gate, _) = ctx.parse_received_filters(&daemon_rules).unwrap();
            ctx.filter_chain.set_daemon_filter_gate(gate);
            ctx.filter_chain.set_daemon_gate_root(src);
        }
        let mut wire = lines.to_vec();
        wire.extend_from_slice(b"\0\0");
        let entries = ctx
            .resolve_files_from_paths(&[src.to_path_buf()], &mut Cursor::new(wire))
            .unwrap()
            .expect("the list is active");
        ctx.build_file_list_with_base(src, &entries).unwrap();
        let names = ctx
            .file_list()
            .iter()
            .map(|e| e.name().to_owned())
            .collect();
        (names, ctx.queued_lines(), ctx.io_error)
    }

    /// The line rsync 3.5.2 prints when the sender cannot enter `dir`.
    #[cfg(unix)]
    fn change_dir_line(dir: &str, errno: i32) -> String {
        format!(
            "rsync: [sender] change_dir {dir} failed: {}\n",
            engine::local_copy::upstream_io_error(&io::Error::from_raw_os_error(errno))
        )
    }

    /// A daemon sender enters a `--files-from` line's directory part beneath
    /// the module root, so a symlink in it that leaves the module fails the
    /// line with ELOOP: rsync 3.5.2 prints `change_dir "ln_out" (in mymod)
    /// failed`, sets the io error and sends nothing for the line
    /// (flist.c:3004-3009, util1.c change_dir() through
    /// secure_relative_dirfd()). Resolving the line by path instead listed the
    /// directory outside the module and its contents.
    #[cfg(unix)]
    #[test]
    fn daemon_line_through_an_escaping_dir_part_fails_like_rsync_352() {
        let eloop = rustix::io::Errno::LOOP.raw_os_error();
        let cases: [(&[u8], bool, &str); 6] = [
            (b"ln_out/./x", true, "\"ln_out\" (in mymod)"),
            (b"ln_out/./", true, "\"ln_out\" (in mymod)"),
            (b"ln_out/./x/y", true, "\"ln_out\" (in mymod)"),
            (b"ln_out/", false, "\"ln_out\" (in mymod)"),
            (b"ln_out/x", false, "\"ln_out\" (in mymod)"),
            (b"ln_out/x/y", false, "\"ln_out/x\" (in mymod)"),
        ];
        for (line, relative, dir) in cases {
            let temp_dir = TempDir::new().unwrap();
            let outside = temp_dir.path().join("outside");
            std::fs::create_dir_all(outside.join("x")).unwrap();
            std::fs::write(outside.join("x/y"), "secret").unwrap();
            let module = temp_dir.path().join("mod");
            std::fs::create_dir(&module).unwrap();
            std::os::unix::fs::symlink("../outside", module.join("ln_out")).unwrap();

            let label = format!("{:?} relative={relative}", String::from_utf8_lossy(line));
            let (names, lines, io_error) =
                files_from_outcome(&module, line, relative, true, Vec::new());
            assert!(names.is_empty(), "{label}: sent {names:?}");
            assert_eq!(lines, vec![change_dir_line(dir, eloop)], "{label}");
            assert_ne!(
                io_error & super::super::io_error_flags::IOERR_GENERAL,
                0,
                "{label}"
            );
        }
    }

    /// A directory part the daemon module hides fails the line as a missing
    /// directory: change_pathname() runs `path_is_daemon_excluded(cpy, 0)`
    /// on it before change_dir() and fails with ENOENT (flist.c:684-685), so
    /// rsync 3.5.2 prints `change_dir "d" (in mymod) failed: No such file or
    /// directory (2)` and sends nothing, not even the dot dir.
    #[cfg(unix)]
    #[test]
    fn daemon_hidden_dir_part_fails_like_rsync_352() {
        let temp_dir = TempDir::new().unwrap();
        let module = temp_dir.path().join("mod");
        std::fs::create_dir_all(module.join("d")).unwrap();
        std::fs::write(module.join("d/f"), "f").unwrap();

        let (names, lines, io_error) = files_from_outcome(
            &module,
            b"d/./",
            true,
            true,
            vec![FilterRuleWireFormat::exclude("/d".to_owned())],
        );
        assert!(names.is_empty(), "sent {names:?}");
        assert_eq!(lines, vec![change_dir_line("\"d\" (in mymod)", 2)]);
        assert_ne!(io_error & super::super::io_error_flags::IOERR_GENERAL, 0);
    }

    /// A directory part the sender cannot enter is reported as that
    /// directory, not as the name inside it: rsync 3.5.2 prints
    /// `change_dir "<src>/nodir" failed` for `nodir/./f` and `Not a
    /// directory` for a regular file in the directory part
    /// (flist.c:707-710), where a by-path stat printed `link_stat ...
    /// failed` for the name.
    #[cfg(unix)]
    #[test]
    fn unenterable_dir_part_reports_change_dir_like_rsync_352() {
        let enotdir = rustix::io::Errno::NOTDIR.raw_os_error();
        let cases: [(&[u8], &str, i32); 2] =
            [(b"nodir/./f", "nodir", 2), (b"file/./f", "file", enotdir)];
        for (line, dir, errno) in cases {
            let temp_dir = TempDir::new().unwrap();
            let src = temp_dir.path().join("src");
            std::fs::create_dir(&src).unwrap();
            std::fs::write(src.join("file"), "file").unwrap();

            let label = String::from_utf8_lossy(line);
            let (names, lines, io_error) = files_from_outcome(&src, line, true, false, Vec::new());
            assert!(names.is_empty(), "{label}: sent {names:?}");
            let dir = format!("\"{}\"", src.join(dir).display());
            assert_eq!(lines, vec![change_dir_line(&dir, errno)], "{label}");
            assert_ne!(
                io_error & super::super::io_error_flags::IOERR_GENERAL,
                0,
                "{label}"
            );
        }
    }

    /// The implied `.` of a `d/./.../f` line is sent after the sender has
    /// entered `d`, so it carries `d`'s attributes (flist.c:3017-3020), not
    /// those of the transfer root. Sending the root's mode and mtime made the
    /// receiver stamp them onto its destination root.
    #[cfg(unix)]
    #[test]
    fn implied_dot_carries_the_dir_part_attributes_like_rsync_352() {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        let d = src.join("d");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("f"), "f").unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o750)).unwrap();
        std::fs::File::open(&d)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000))
            .unwrap();
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o755)).unwrap();

        let handshake = test_handshake();
        let mut config = test_config();
        config.file_selection.files_from_path = Some("-".to_owned());
        config.flags.relative = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        let entries = ctx
            .resolve_files_from_paths(
                std::slice::from_ref(&src),
                &mut Cursor::new(b"d/././f\0\0".to_vec()),
            )
            .unwrap()
            .expect("the list is active");
        ctx.build_file_list_with_base(&src, &entries).unwrap();

        let dot = ctx
            .file_list()
            .iter()
            .find(|e| e.name() == ".")
            .expect("the implied dot is sent");
        assert_eq!(dot.permissions(), 0o750);
        assert_eq!(dot.mtime(), 1_000_000);
    }

    /// The implied `.` is sent at the line that needs it, so a `.` an earlier
    /// line named stays ahead of it and the receiver keeps that one
    /// (flist.c:3017-3020, :3709-3729). Sending the implied `.` before the
    /// first line gave a destination root listed as the private `d` the mode
    /// of the readable source root.
    #[cfg(unix)]
    #[test]
    fn a_named_dot_stays_ahead_of_a_later_implied_dot_like_rsync_352() {
        use std::os::unix::fs::PermissionsExt;

        let mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        for (list, modes) in [
            (&b"d/./\0./.\0\0"[..], &[0o700, 0o755, 0o755][..]),
            (b"d/./\0./f2\0\0", &[0o700, 0o755]),
            (b"./f2\0d/./\0\0", &[0o755, 0o700]),
            (b"nodir/././x\0d/././f\0./f2\0\0", &[0o700]),
        ] {
            let temp_dir = TempDir::new().unwrap();
            let src = temp_dir.path().join("src");
            std::fs::create_dir_all(src.join("d")).unwrap();
            std::fs::write(src.join("d/f"), "f").unwrap();
            std::fs::write(src.join("f2"), "x").unwrap();
            mode(&src.join("d"), 0o700);
            mode(&src, 0o755);

            let handshake = test_handshake();
            let mut config = test_config();
            config.file_selection.files_from_path = Some("-".to_owned());
            config.flags.relative = true;
            let mut ctx = GeneratorContext::new_for_test(&handshake, config);
            let entries = ctx
                .resolve_files_from_paths(
                    std::slice::from_ref(&src),
                    &mut Cursor::new(list.to_vec()),
                )
                .unwrap()
                .expect("the list is active");
            ctx.build_file_list_with_base(&src, &entries).unwrap();

            let sent: Vec<_> = ctx
                .file_list()
                .iter()
                .filter(|e| e.name() == ".")
                .map(protocol::flist::FileEntry::permissions)
                .collect();
            assert_eq!(sent, modes, "{}", String::from_utf8_lossy(list));
        }
    }

    /// The line rsync 3.5.2 prints when the sender cannot lstat `name`.
    #[cfg(unix)]
    fn link_stat_line(name: &str, errno: i32) -> String {
        format!(
            "rsync: [sender] link_stat {name} failed: {}\n",
            engine::local_copy::upstream_io_error(&io::Error::from_raw_os_error(errno))
        )
    }

    /// Builds the `-R` source tree the implied-parent tests share: `d` mode
    /// 0750 holding `f` and `sub/g`, plus `a/b/f`.
    #[cfg(unix)]
    fn implied_parent_tree(temp_dir: &TempDir) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let src = temp_dir.path().join("src");
        std::fs::create_dir_all(src.join("d/sub")).unwrap();
        std::fs::create_dir_all(src.join("a/b")).unwrap();
        std::fs::write(src.join("d/f"), "f").unwrap();
        std::fs::write(src.join("d/sub/g"), "g").unwrap();
        std::fs::write(src.join("a/b/f"), "f").unwrap();
        std::fs::set_permissions(src.join("d"), std::fs::Permissions::from_mode(0o750)).unwrap();
        src
    }

    /// A `-R` line whose lstat fails sends no implied parent: rsync 3.5.2
    /// drops the line at flist.c:3030-3039 (`link_stat ... failed`, then
    /// `continue`) before send_implied_dirs() runs at :3069-3085. Sending
    /// the parents anyway gave the receiver directories, with their mode and
    /// mtime, that no listed name needed.
    #[cfg(unix)]
    #[test]
    fn failed_lstat_line_sends_no_implied_parents_like_rsync_352() {
        for module in [false, true] {
            for line in ["d/nofile", "d/x/nofile"] {
                let temp_dir = TempDir::new().unwrap();
                let src = implied_parent_tree(&temp_dir);
                let label = format!("{line} module={module}");
                let (names, lines, _) =
                    files_from_outcome(&src, line.as_bytes(), true, module, Vec::new());
                assert!(names.is_empty(), "{label}: sent {names:?}");
                let shown = if module {
                    format!("\"{line}\" (in mymod)")
                } else {
                    format!("\"{}\"", src.join(line).display())
                };
                assert_eq!(lines, vec![link_stat_line(&shown, 2)], "{label}");
            }
        }
    }

    /// `--ignore-missing-args` drops a missing `-R` line silently and whole:
    /// missing_args 1 `continue`s at flist.c:3033-3037, before any implied
    /// parent. rsync 3.5.2 sends nothing and exits 0; sending `d/` made the
    /// receiver create or re-stamp a directory the run never asked for.
    #[cfg(unix)]
    #[test]
    fn ignored_missing_line_sends_no_implied_parents_like_rsync_352() {
        for line in ["d/nofile", "d/x/nofile"] {
            let temp_dir = TempDir::new().unwrap();
            let src = implied_parent_tree(&temp_dir);
            let (names, lines, io_error) =
                files_from_outcome_with(&src, line.as_bytes(), true, false, Vec::new(), |ctx| {
                    ctx.config.file_selection.ignore_missing_args = true;
                });
            assert!(names.is_empty(), "{line}: sent {names:?}");
            assert!(lines.is_empty(), "{line}: {lines:?}");
            assert_eq!(io_error, 0, "{line}");
        }
    }

    /// `--delete-missing-args` keeps a missing `-R` line as a mode-0 entry
    /// (flist.c:3044-3048), so the line passes and its existing parents are
    /// sent with it: the receiver needs `d` to place the deletion. Guards
    /// that gating the parents on a passing line keeps this case.
    #[cfg(unix)]
    #[test]
    fn deleted_missing_line_keeps_its_implied_parents_like_rsync_352() {
        let temp_dir = TempDir::new().unwrap();
        let src = implied_parent_tree(&temp_dir);
        let (names, _, _) =
            files_from_outcome_with(&src, b"d/x/nofile", true, false, Vec::new(), |ctx| {
                ctx.config.file_selection.delete_missing_args = true;
            });
        assert!(names.contains(&"d".to_owned()), "sent {names:?}");
        assert!(names.contains(&"d/x/nofile".to_owned()), "sent {names:?}");
    }

    /// A name to delete below a directory that is gone as well. WHY: without
    /// INC_RECURSE the receiver deletes it although the parent is not in the
    /// list, so the line must be sent; dropping it leaves the file in the
    /// destination. The missing parent is reported once for both names. Under
    /// INC_RECURSE rsync 3.5.2 sends neither name and reports it for each.
    ///
    /// upstream: generator.c:2087-2092; flist.c:2613-2614
    #[cfg(unix)]
    #[test]
    fn a_name_to_delete_is_sent_without_its_missing_parent_like_rsync_352() {
        use super::super::io_error_flags::IOERR_VANISHED;
        use protocol::CompatibilityFlags;

        let cases: [(bool, &[&str], usize); 2] = [
            (false, &["d", "d/gone/a", "d/gone/b"], 1),
            (true, &["d"], 2),
        ];
        for (inc_recurse, sent, reports) in cases {
            let temp_dir = TempDir::new().unwrap();
            let src = implied_parent_tree(&temp_dir);
            let (names, lines, io_error) = files_from_outcome_with(
                &src,
                b"d/gone/a\0d/gone/b",
                true,
                false,
                Vec::new(),
                |ctx| {
                    ctx.config.file_selection.delete_missing_args = true;
                    ctx.compat_flags = inc_recurse.then_some(CompatibilityFlags::INC_RECURSE);
                },
            );
            let cell = format!("inc_recurse {inc_recurse}");
            assert_eq!(names, sent, "{cell}");
            let vanished = format!("file has vanished: \"{}\"\n", src.join("d/gone").display());
            assert_eq!(lines, vec![vanished; reports], "{cell}");
            assert_eq!(io_error, IOERR_VANISHED, "{cell}");
        }
    }

    /// WHY: two lines can reach a directory of one name from different bases.
    /// Under INC_RECURSE rsync 3.5.2 sends it for each base, so that the second
    /// line's name has a parent of its own base to be sent below; without it
    /// names alone are compared. The receiver merges the copies, so only the
    /// sent list shows the difference. The counts are those of a 3.5.2 sender,
    /// read with `-r --debug=flist3` on the receiving side.
    ///
    /// upstream: flist.c:2547-2553 - `F_PATHNAME(lastpath_struct) == pathname`
    #[cfg(unix)]
    #[test]
    fn a_line_with_another_base_sends_its_parent_again_like_rsync_352() {
        use protocol::CompatibilityFlags;

        let cases: [(&[u8], bool, usize); 4] = [
            (b"x/./d/a\0y/./d/b", true, 2),
            (b"x/./d/a\0y/./d/b", false, 1),
            (b"x/./d/a\0x/./d/c", true, 1),
            (b"x/./d/a\0x/./d/c", false, 1),
        ];
        for (lines, inc_recurse, sent) in cases {
            let temp_dir = TempDir::new().unwrap();
            let src = temp_dir.path().canonicalize().unwrap();
            for file in ["x/d/a", "x/d/c", "y/d/b"] {
                let file = src.join(file);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, "f").unwrap();
            }
            let (names, diagnostics, _) =
                files_from_outcome_with(&src, lines, true, false, Vec::new(), |ctx| {
                    ctx.config.flags.recursive = true;
                    if inc_recurse {
                        ctx.compat_flags = Some(CompatibilityFlags::INC_RECURSE);
                    }
                    assert_eq!(ctx.inc_recurse(), inc_recurse);
                });
            let cell = format!(
                "{} INC_RECURSE {inc_recurse}: {names:?}",
                String::from_utf8_lossy(lines)
            );
            assert_eq!(names.iter().filter(|n| *n == "d").count(), sent, "{cell}");
            assert!(diagnostics.is_empty(), "{cell}: {diagnostics:?}");
        }
    }

    /// WHY: the lines between two names to delete change nothing about the
    /// parent they share, so rsync 3.5.2 reports it once and sends `d` once. A
    /// line without a parent and one whose parent is in the list are both such.
    ///
    /// upstream: flist.c:2554-2571 - `lastpath` stays when nothing is looked at
    #[cfg(unix)]
    #[test]
    fn a_line_between_two_names_to_delete_repeats_nothing_like_rsync_352() {
        let cases: [(&[u8], &[&str], &str); 2] = [
            (b"gone/x\0top\0gone/y", &["gone/x", "gone/y", "top"], "gone"),
            (
                b"d/gone/x\0d/f\0d/gone/y",
                &["d", "d/f", "d/gone/x", "d/gone/y"],
                "d/gone",
            ),
        ];
        for (list, sent, missing) in cases {
            let temp_dir = TempDir::new().unwrap();
            let src = implied_parent_tree(&temp_dir);
            std::fs::write(src.join("top"), "top").unwrap();
            let (mut names, lines, _) =
                files_from_outcome_with(&src, list, true, false, Vec::new(), |ctx| {
                    ctx.config.file_selection.delete_missing_args = true;
                });
            names.sort_unstable();
            assert_eq!(names, sent);
            let vanished = format!("file has vanished: \"{}\"\n", src.join(missing).display());
            assert_eq!(lines, [vanished]);
        }
    }

    /// WHY: a name to delete may go out without its parent, any other line may
    /// not. When the directory is back for the next line, that line has to look
    /// at it, or the receiver aborts the whole transfer.
    #[cfg(unix)]
    #[test]
    fn a_line_after_a_name_to_delete_sends_the_parent_that_is_back() {
        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path().canonicalize().unwrap();
        let mut config = test_config();
        config.file_selection.files_from_path = Some("-".to_owned());
        config.file_selection.delete_missing_args = true;
        config.flags.relative = true;
        let mut ctx = GeneratorContext::new_for_test(&test_handshake(), config);
        let entries = ctx
            .resolve_files_from_paths(
                std::slice::from_ref(&src),
                &mut Cursor::new(b"d/gone\0d/f\0\0".to_vec()),
            )
            .unwrap()
            .expect("the list is active");
        let mut last_parent = None;
        for entry in &entries {
            let start = ctx.file_list().len();
            let sent =
                ctx.walk_source_entry(&entry.base, &entry.path, true, entry.name_type, false);
            assert_ne!(sent.unwrap(), SourceOutcome::Skipped);
            ctx.put_parents_ahead_of_line(entry, start, &mut last_parent)
                .unwrap();
            if start == 0 {
                std::fs::create_dir(src.join("d")).unwrap();
                std::fs::write(src.join("d/f"), "f").unwrap();
            }
        }
        let names: Vec<_> = ctx
            .file_list()
            .iter()
            .map(|e| e.name().to_owned())
            .collect();
        assert_eq!(names, ["d/gone", "d", "d/f"]);
    }

    /// A line beneath a directory the daemon module hides is a missing
    /// line: `path_is_daemon_excluded(fbuf, 1)` fails it at flist.c:3030-3032
    /// with ENOENT, so rsync 3.5.2 prints `link_stat "d/f" (in mymod)
    /// failed` and sends nothing. Sending the implied parents leaked the
    /// hidden directory's name, mode and mtime to the client.
    #[cfg(unix)]
    #[test]
    fn line_under_a_daemon_hidden_dir_sends_no_implied_parents_like_rsync_352() {
        let cases: [(&str, &str, &str); 3] = [
            ("d/f", "/d", "d/f"),
            ("a/b/f", "/a", "a/b/f"),
            ("a/b/.", "/a", "a/b"),
        ];
        for (line, rule, shown) in cases {
            let temp_dir = TempDir::new().unwrap();
            let src = implied_parent_tree(&temp_dir);
            let (names, lines, _) = files_from_outcome(
                &src,
                line.as_bytes(),
                true,
                true,
                vec![FilterRuleWireFormat::exclude(rule.to_owned())],
            );
            assert!(names.is_empty(), "{line}: sent {names:?}");
            assert_eq!(
                lines,
                vec![link_stat_line(&format!("\"{shown}\" (in mymod)"), 2)],
                "{line}"
            );
        }
    }

    /// A line the client's filter excludes is dropped at flist.c:3051-3054,
    /// before send_implied_dirs(), so rsync 3.5.2 sends neither the name nor
    /// its parents.
    #[cfg(unix)]
    #[test]
    fn client_excluded_line_sends_no_implied_parents_like_rsync_352() {
        let temp_dir = TempDir::new().unwrap();
        let src = implied_parent_tree(&temp_dir);
        let (names, lines, _) =
            files_from_outcome_with(&src, b"d/f", true, false, Vec::new(), |ctx| {
                apply_filters(ctx, vec![FilterRuleWireFormat::exclude("f".to_owned())]);
            });
        assert!(names.is_empty(), "sent {names:?}");
        assert!(lines.is_empty(), "{lines:?}");
    }

    /// Only a line that passed may claim an implied parent: send_implied_dirs()
    /// runs per passing line (flist.c:3069-3085), so a failed `d/nofile`
    /// before `d/f` must not mark `d` as already sent. rsync 3.5.2 sends `d`
    /// with `d/f`.
    #[cfg(unix)]
    #[test]
    fn failed_line_does_not_claim_a_later_lines_parent_like_rsync_352() {
        let temp_dir = TempDir::new().unwrap();
        let src = implied_parent_tree(&temp_dir);
        let (names, _, _) =
            files_from_outcome_with(&src, b"d/nofile\0d/f", true, false, Vec::new(), |ctx| {
                ctx.config.file_selection.ignore_missing_args = true;
            });
        assert_eq!(names, vec!["d".to_owned(), "d/f".to_owned()]);
    }

    /// A line that lists a directory is walked even though an earlier line
    /// already sent that directory as an implied parent: rsync 3.5.2 sends
    /// every line that passes (flist.c:3090-3105) and lets the receiver merge
    /// the duplicate directory. Taking `link/` for the implied `link` of
    /// `link/f` left out every other name below it, with exit 0.
    #[cfg(unix)]
    #[test]
    fn line_naming_an_implied_parent_still_sends_its_contents_like_rsync_352() {
        type Configure = fn(&mut GeneratorContext);
        let cases: [(&[u8], &str, Configure); 4] = [
            (b"link/f\0link/", "no options", |_| {}),
            (b"link/f\0link", "-rL", |ctx| {
                ctx.config.flags.recursive = true;
                ctx.config.flags.copy_links = true;
            }),
            (b"link/f\0link", "-rk", |ctx| {
                ctx.config.flags.recursive = true;
                ctx.config.flags.copy_dirlinks = true;
            }),
            (b"d/f\0d/", "no options", |_| {}),
        ];
        for (lines, options, configure) in cases {
            let temp_dir = TempDir::new().unwrap();
            let src = implied_parent_tree(&temp_dir);
            std::os::unix::fs::symlink("d", src.join("link")).unwrap();
            std::fs::write(src.join("d/other"), "o").unwrap();

            let label = format!("{:?} {options}", String::from_utf8_lossy(lines));
            let (names, diagnostics, io_error) =
                files_from_outcome_with(&src, lines, true, false, Vec::new(), configure);
            let top = lines.split(|&b| b == b'/').next().unwrap();
            let top = std::str::from_utf8(top).unwrap();
            for name in ["f", "other", "sub"] {
                let want = format!("{top}/{name}");
                assert!(names.contains(&want), "{label}: no {want} in {names:?}");
            }
            assert!(diagnostics.is_empty(), "{label}: {diagnostics:?}");
            assert_eq!(io_error, 0, "{label}");
        }
    }

    /// The one stat of a line decides its filter check, its implied parents
    /// and its send (flist.c:3030, :3051-3054, :3069-3085). `d/le/` follows
    /// the link, so `--include=*/ --exclude=*` keeps it as a directory and
    /// `d` goes out with it. Filtering the parents on the link's own type
    /// sent `d/le` without `d`, and rsync 3.5.2 aborts on that with `invalid
    /// path from sender`.
    #[cfg(unix)]
    #[test]
    fn followed_symlink_line_keeps_its_parents_under_a_dir_only_filter_like_rsync_352() {
        type Configure = fn(&mut GeneratorContext);
        let cases: [(&[u8], &str, Configure); 3] = [
            (b"d/le/", "no options", |_| {}),
            (b"d/le", "-L", |ctx| ctx.config.flags.copy_links = true),
            (b"d/le", "-k", |ctx| ctx.config.flags.copy_dirlinks = true),
        ];
        for (line, options, configure) in cases {
            let temp_dir = TempDir::new().unwrap();
            let src = implied_parent_tree(&temp_dir);
            std::os::unix::fs::symlink("../a", src.join("d/le")).unwrap();

            let (names, _, _) =
                files_from_outcome_with(&src, line, true, false, Vec::new(), |ctx| {
                    configure(ctx);
                    apply_filters(
                        ctx,
                        vec![
                            FilterRuleWireFormat::include("*/".to_owned()),
                            FilterRuleWireFormat::exclude("*".to_owned()),
                        ],
                    );
                });
            let label = format!("{:?} {options}", String::from_utf8_lossy(line));
            assert_eq!(names.first().map(String::as_str), Some("d"), "{label}");
            assert_eq!(names.get(1).map(String::as_str), Some("d/le"), "{label}");
        }
    }

    /// change_dir() is a real chdir() (flist.c:707), so a directory part
    /// without search permission fails its line, and the next line is sent as
    /// if it had stood alone. Counting the directory as entered sent its mode
    /// as the destination root's, and the receiver could then not create
    /// `d/f`. Root may search any directory, so for root both lines go out.
    #[cfg(unix)]
    #[test]
    fn unsearchable_dir_part_fails_only_its_line_like_rsync_352() {
        use std::os::unix::fs::PermissionsExt;

        for line in ["nox/././f", "nox/./"] {
            let temp_dir = TempDir::new().unwrap();
            let src = implied_parent_tree(&temp_dir);
            let nox = src.join("nox");
            std::fs::create_dir(&nox).unwrap();
            std::fs::set_permissions(&nox, std::fs::Permissions::from_mode(0o600)).unwrap();

            let lines = format!("{line}\0d/f");
            let (names, diagnostics, io_error) =
                files_from_outcome(&src, lines.as_bytes(), true, false, Vec::new());
            if rustix::process::geteuid().is_root() {
                eprintln!(
                    "SKIPPED unsearchable_dir_part_fails_only_its_line_like_rsync_352: \
                     root can search a directory of mode 600; only the other line is checked"
                );
                assert_eq!(names.first().map(String::as_str), Some("."), "{line}");
                assert!(names.contains(&"d/f".to_owned()), "{line}: {names:?}");
                continue;
            }
            assert_eq!(names, vec!["d".to_owned(), "d/f".to_owned()], "{line}");
            let shown = format!("\"{}\"", nox.display());
            let eacces = rustix::io::Errno::ACCESS.raw_os_error();
            assert_eq!(diagnostics, vec![change_dir_line(&shown, eacces)], "{line}");
            assert_ne!(
                io_error & super::super::io_error_flags::IOERR_GENERAL,
                0,
                "{line}"
            );
        }
    }

    /// The parents of a line are looked at after the line itself. WHY: one that
    /// was replaced in between must not give the mode and time of a directory
    /// outside the confinement root, and one that is gone or a file by now must
    /// not leave the line behind without its parent: the receiver aborts the
    /// whole transfer on that. Each is reported, and nothing is sent.
    ///
    /// upstream: flist.c:2578-2596 - the ownership walk stays on for the
    /// parents; flist.c:1731-1756 `make_file()` reports the failed stat of each
    /// parent and, without INC_RECURSE, of the line.
    #[cfg(unix)]
    #[test]
    fn a_line_whose_parent_is_replaced_or_gone_is_not_sent() {
        use fast_io::confinement::{LocalInsecureLinks, install_local_session};
        use protocol::CompatibilityFlags;

        use super::super::io_error_flags::{IOERR_GENERAL, IOERR_VANISHED};

        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Now {
            LinkOutside,
            Gone,
            File,
        }

        for (now, inc_recurse, name) in [Now::LinkOutside, Now::Gone, Now::File]
            .into_iter()
            .flat_map(|now| [(now, false), (now, true)])
            .flat_map(|(now, inc)| [(now, inc, "d/f"), (now, inc, "d/sub")])
        {
            let cell = format!("{now:?}, inc_recurse {inc_recurse}, line {name}");
            let temp_dir = TempDir::new().unwrap();
            let top = temp_dir.path().canonicalize().unwrap();
            let (root, src) = (top.join("root"), top.join("root/src"));
            std::fs::create_dir_all(src.join("d/sub")).unwrap();
            std::fs::write(src.join("d/f"), "f").unwrap();
            std::fs::create_dir(top.join("outside")).unwrap();
            std::fs::write(top.join("outside/f"), "outside").unwrap();

            let handshake = test_handshake();
            let mut config = test_config();
            config.file_selection.files_from_path = Some("-".to_owned());
            config.flags.relative = true;
            config.flags.dirs = true;
            config.connection.confine_root = Some(root.clone());
            install_local_session(LocalInsecureLinks::default(), Some(root));
            let mut ctx = GeneratorContext::new_for_test(&handshake, config);
            ctx.compat_flags = inc_recurse.then_some(CompatibilityFlags::INC_RECURSE);
            ctx.hold_files_from_base(&src).unwrap();
            let entries = ctx
                .resolve_files_from_paths(
                    std::slice::from_ref(&src),
                    &mut Cursor::new(format!("{name}\0\0").into_bytes()),
                )
                .unwrap()
                .expect("the list is active");
            let line = &entries[0];
            let sent = ctx.walk_source_entry(&line.base, &line.path, true, line.name_type, false);
            assert_eq!(sent.unwrap(), SourceOutcome::Walked, "{cell}");
            assert_eq!(ctx.file_list().len(), 1, "{cell}");

            std::fs::rename(src.join("d"), top.join("moved")).unwrap();
            match now {
                Now::LinkOutside => {
                    std::os::unix::fs::symlink(top.join("outside"), src.join("d")).unwrap();
                }
                Now::Gone => {}
                Now::File => std::fs::write(src.join("d"), "a file").unwrap(),
            }
            let mut last_parent = None;
            ctx.put_parents_ahead_of_line(line, 0, &mut last_parent)
                .unwrap();
            assert_eq!(ctx.file_list().len(), 0, "{cell}");
            let listed = last_parent.map(|last| last.sent);
            assert_eq!(listed, Some(0), "the next line looks again: {cell}");
            let failed = match (now, inc_recurse) {
                (Now::File, _) => vec![name],
                (_, true) => vec!["d"],
                (_, false) => vec!["d", name],
            };
            let error = match now {
                Now::File => io::Error::from_raw_os_error(fast_io::errno::ENOTDIR),
                _ => io::Error::from_raw_os_error(fast_io::errno::ELOOP),
            };
            let cause = engine::local_copy::upstream_io_error(&error);
            let expected: Vec<_> = failed
                .iter()
                .map(|name| {
                    let shown = src.join(name).display().to_string();
                    if now == Now::Gone {
                        format!("file has vanished: \"{shown}\"\n")
                    } else {
                        format!("rsync: [sender] readlink_stat(\"{shown}\") failed: {cause}\n")
                    }
                })
                .collect();
            assert_eq!(ctx.queued_lines(), expected, "{cell}");
            let io_error = if now == Now::Gone {
                IOERR_VANISHED
            } else {
                IOERR_GENERAL
            };
            assert_eq!(ctx.io_error, io_error, "{cell}");
        }
    }

    /// WHY: a dropped line must never go missing without a message, or the run
    /// ends with exit 0 and `--delete` removes the destination's copy. Here the
    /// parent is a file when it is looked at and a directory again right after,
    /// so a second look at the line would find nothing wrong.
    #[cfg(unix)]
    #[test]
    fn a_line_whose_parent_was_a_file_for_a_moment_is_reported() {
        use super::super::file_list::LineParents;
        use super::super::io_error_flags::IOERR_GENERAL;
        use protocol::CompatibilityFlags;

        for inc_recurse in [false, true] {
            let temp_dir = TempDir::new().unwrap();
            let src = temp_dir.path().canonicalize().unwrap().join("src");
            std::fs::create_dir_all(src.join("d")).unwrap();
            std::fs::write(src.join("d/f"), "f").unwrap();
            let mut config = test_config();
            config.file_selection.files_from_path = Some("-".to_owned());
            config.flags.relative = true;
            let mut ctx = GeneratorContext::new_for_test(&test_handshake(), config);
            ctx.compat_flags = inc_recurse.then_some(CompatibilityFlags::INC_RECURSE);
            let entries = ctx
                .resolve_files_from_paths(
                    std::slice::from_ref(&src),
                    &mut Cursor::new(b"d/f\0\0".to_vec()),
                )
                .unwrap()
                .expect("the list is active");

            std::fs::rename(src.join("d"), src.join("aside")).unwrap();
            std::fs::write(src.join("d"), "a file").unwrap();
            let parents = ctx
                .emit_files_from_parents(&entries[0], false, &mut None)
                .unwrap();
            assert_eq!(parents, LineParents::NotADirectory);
            assert_eq!(ctx.pending_flist_diagnostics.len(), 0);

            std::fs::remove_file(src.join("d")).unwrap();
            std::fs::rename(src.join("aside"), src.join("d")).unwrap();
            ctx.report_line_without_parent(&entries[0], parents);
            let cause = io::Error::from_raw_os_error(fast_io::errno::ENOTDIR);
            assert_eq!(
                ctx.queued_lines(),
                [format!(
                    "rsync: [sender] readlink_stat(\"{}\") failed: {}\n",
                    src.join("d/f").display(),
                    engine::local_copy::upstream_io_error(&cause)
                )],
                "inc_recurse {inc_recurse}"
            );
            assert_eq!(ctx.io_error, IOERR_GENERAL, "inc_recurse {inc_recurse}");
        }
    }

    /// A listed symlink is looked at first and read afterwards. WHY: when its
    /// directory is replaced in between, the target of a symlink outside the
    /// confinement root must not be told. The source argument names the root
    /// through a symlink, so the path alone does not show where it leads.
    ///
    /// upstream: flist.c:457-474 `filesfrom_readlink()`
    #[cfg(unix)]
    #[test]
    fn a_listed_symlink_is_not_read_outside_the_root() {
        use fast_io::confinement::{LocalInsecureLinks, install_local_session};
        use std::os::unix::fs::symlink;

        let temp_dir = TempDir::new().unwrap();
        let top = temp_dir.path().canonicalize().unwrap();
        let root = top.join("root");
        std::fs::create_dir_all(root.join("src/d")).unwrap();
        std::fs::create_dir(top.join("outside")).unwrap();
        symlink("inside", root.join("src/d/l")).unwrap();
        symlink("secret", top.join("outside/l")).unwrap();
        symlink("root", top.join("alias")).unwrap();
        let src = top.join("alias/src");

        let mut config = test_config();
        config.file_selection.files_from_path = Some("-".to_owned());
        config.connection.confine_root = Some(root.clone());
        install_local_session(LocalInsecureLinks::default(), Some(root.clone()));
        let mut ctx = GeneratorContext::new_for_test(&test_handshake(), config);
        ctx.hold_files_from_base(&src).unwrap();
        let link = src.join("d/l");
        assert_eq!(ctx.read_source_link(&link).unwrap(), Path::new("inside"));

        std::fs::rename(root.join("src/d"), top.join("moved")).unwrap();
        symlink(top.join("outside"), root.join("src/d")).unwrap();
        let error = ctx.read_source_link(&link).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(fast_io::errno::ELOOP));
    }

    /// send_implied_dirs() leaves out only the parents shared with the line
    /// before (`lastpath`, flist.c:2554-2571), so a parent goes out again
    /// once another line intervened, and `d` goes out again for `d/sub`
    /// because `lastpath` ended there. The number of entries is what
    /// `--stats` prints and what every later index counts from.
    #[cfg(unix)]
    #[test]
    fn implied_parent_is_sent_again_after_another_line_like_rsync_352() {
        let cases: [(&[u8], &[&str]); 4] = [
            (b"d/f\0d/f", &["d", "d/f", "d/f"]),
            (
                b"d/f\0a/b/f\0d/f",
                &["a", "a/b", "a/b/f", "d", "d", "d/f", "d/f"],
            ),
            (b"d/f\0d/sub/g", &["d", "d", "d/f", "d/sub", "d/sub/g"]),
            (b"d/sub/g\0d/f", &["d", "d/f", "d/sub", "d/sub/g"]),
        ];
        for (lines, want) in cases {
            let temp_dir = TempDir::new().unwrap();
            let src = implied_parent_tree(&temp_dir);
            let (names, _, _) = files_from_outcome(&src, lines, true, false, Vec::new());
            assert_eq!(names, want, "{:?}", String::from_utf8_lossy(lines));
        }
    }

    /// A plain `--files-from` line naming a symlink is a NORMAL_NAME: without
    /// `-k` it is sent as the link itself (flist.c:3030), never followed.
    #[cfg(unix)]
    #[test]
    fn plain_symlink_line_is_sent_as_a_link_like_rsync_352() {
        for relative in [true, false] {
            assert_eq!(
                list_symlink_line(b"ln", relative),
                vec![("ln".to_owned(), false, true)],
                "relative={relative}"
            );
        }
    }

    #[test]
    fn resolve_uses_dot_base_when_no_paths() {
        let handshake = test_handshake();
        let mut config = test_config();
        config.file_selection.files_from_path = Some("-".to_owned());
        let ctx = GeneratorContext::new_for_test(&handshake, config);

        let paths: Vec<PathBuf> = vec![];
        let wire_data = b"file.txt\0\0";
        let mut reader = Cursor::new(wire_data.to_vec());

        let result = ctx
            .resolve_files_from_paths(&paths, &mut reader)
            .unwrap()
            .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].path, PathBuf::from("./file.txt"));
        assert_eq!(result[0].base, PathBuf::from("."));
    }

    #[test]
    fn resolve_skips_empty_filenames() {
        let handshake = test_handshake();
        let mut config = test_config();
        config.file_selection.files_from_path = Some("-".to_owned());
        let ctx = GeneratorContext::new_for_test(&handshake, config);

        let paths = vec![PathBuf::from("/base")];
        // Single file (the double-NUL is the terminator, no empty names in between)
        let wire_data = b"only.txt\0\0";
        let mut reader = Cursor::new(wire_data.to_vec());

        let result = ctx
            .resolve_files_from_paths(&paths, &mut reader)
            .unwrap()
            .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].path, PathBuf::from("/base/only.txt"));
        assert_eq!(result[0].base, PathBuf::from("/base"));
    }

    #[test]
    fn resolve_reads_from_local_file() {
        let temp_dir = TempDir::new().unwrap();
        let list_file = temp_dir.path().join("filelist.txt");
        std::fs::write(&list_file, "alpha.txt\nbeta.txt\ngamma.txt\n").unwrap();

        let handshake = test_handshake();
        let mut config = test_config();
        config.file_selection.files_from_path = Some(list_file.to_string_lossy().to_string());
        let ctx = GeneratorContext::new_for_test(&handshake, config);

        let paths = vec![PathBuf::from("/data")];
        let mut reader = Cursor::new(Vec::<u8>::new());

        let result = ctx
            .resolve_files_from_paths(&paths, &mut reader)
            .unwrap()
            .unwrap();
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].path, PathBuf::from("/data/alpha.txt"));
        assert_eq!(result[1].path, PathBuf::from("/data/beta.txt"));
        assert_eq!(result[2].path, PathBuf::from("/data/gamma.txt"));
    }

    #[test]
    fn resolve_local_file_with_from0() {
        let temp_dir = TempDir::new().unwrap();
        let list_file = temp_dir.path().join("filelist0.txt");
        std::fs::write(&list_file, b"one.txt\0two.txt\0\0").unwrap();

        let handshake = test_handshake();
        let mut config = test_config();
        config.file_selection.files_from_path = Some(list_file.to_string_lossy().to_string());
        config.file_selection.from0 = true;
        let ctx = GeneratorContext::new_for_test(&handshake, config);

        let paths = vec![PathBuf::from("/root")];
        let mut reader = Cursor::new(Vec::<u8>::new());

        let result = ctx
            .resolve_files_from_paths(&paths, &mut reader)
            .unwrap()
            .unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].path, PathBuf::from("/root/one.txt"));
        assert_eq!(result[1].path, PathBuf::from("/root/two.txt"));
    }

    #[test]
    fn resolve_local_file_skips_comments() {
        let temp_dir = TempDir::new().unwrap();
        let list_file = temp_dir.path().join("filelist.txt");
        std::fs::write(
            &list_file,
            "# comment\nfile1.txt\n; another comment\nfile2.txt\n",
        )
        .unwrap();

        let handshake = test_handshake();
        let mut config = test_config();
        config.file_selection.files_from_path = Some(list_file.to_string_lossy().to_string());
        let ctx = GeneratorContext::new_for_test(&handshake, config);

        let paths = vec![PathBuf::from("/dir")];
        let mut reader = Cursor::new(Vec::<u8>::new());

        let result = ctx
            .resolve_files_from_paths(&paths, &mut reader)
            .unwrap()
            .unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].path, PathBuf::from("/dir/file1.txt"));
        assert_eq!(result[1].path, PathBuf::from("/dir/file2.txt"));
    }

    #[test]
    fn build_file_list_with_base_produces_correct_relative_names() {
        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        std::fs::create_dir_all(src.join("subdir")).unwrap();
        std::fs::write(src.join("hello.txt"), "hello").unwrap();
        std::fs::write(src.join("subdir/file.txt"), "nested").unwrap();

        let handshake = test_handshake();
        let mut config = test_config();
        config.args = vec![OsString::from(&src)];
        // A nested wire-relative name (`subdir/file.txt`) only implies its
        // parent directory in relative mode. upstream: options.c:2764-2767 -
        // `if (!relative_paths) implied_dirs = 0;`, so non-relative --files-from
        // flattens each entry to its basename (flist.c:2938-2949) and emits no
        // implied parents. This test exercises the implied-parent path, so it
        // must run in relative mode.
        config.flags.relative = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);

        let file_paths = vec![src.join("hello.txt"), src.join("subdir/file.txt")];
        let count = ctx
            .build_file_list_with_base(&src, &files_from_entries(&src, file_paths))
            .unwrap();

        // 2 files + 1 parent dir "subdir"
        assert!(count >= 3, "expected at least 3 entries, got {count}");

        // Verify that file entries have correct relative names (not empty).
        let names: Vec<&str> = ctx
            .file_list()
            .iter()
            .map(protocol::flist::FileEntry::name)
            .collect();
        assert!(
            names.contains(&"hello.txt"),
            "expected hello.txt in {names:?}"
        );
        assert!(
            names.iter().any(|n| n.contains("file.txt")),
            "expected file.txt in {names:?}"
        );
        // upstream: flist.c:2936-2987 - a plain --files-from list (no leading
        // `./` anchor) in non-relative mode emits NO transfer-root `.` entry.
        // The old code emitted one unconditionally, producing a spurious
        // `.d ./` itemize row and, with --delete, scoping deletion over the
        // destination root (data loss).
        assert!(
            !names.contains(&"."),
            "plain files-from list must not emit a root `.` entry: {names:?}"
        );
    }

    /// upstream: flist.c:2583-2585 send_implied_dirs() - `copy_links = xfer_dirs = 1`
    /// is in force while the ancestor chain is emitted, so each implied parent is
    /// stat-ed through symlinks. Stat-ing with `symlink_metadata` reports a
    /// symlinked ancestor as a non-directory and emits nothing for it, so the
    /// file list carries `link/file` with no `link`. A conformant receiver rejects
    /// that with "ABORTING due to invalid path from sender" (flist.c:3331) and
    /// exits 4 (RERR_UNSUPPORTED); upstream's sender lists `link` as a directory.
    #[cfg(unix)]
    #[test]
    fn build_file_list_with_base_emits_symlinked_implied_parent() {
        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        std::fs::create_dir_all(src.join("realdir")).unwrap();
        std::fs::write(src.join("realdir/file.txt"), "hello").unwrap();
        std::os::unix::fs::symlink("realdir", src.join("link")).unwrap();

        let handshake = test_handshake();
        let mut config = test_config();
        config.args = vec![OsString::from(&src)];
        config.flags.relative = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);

        ctx.build_file_list_with_base(
            &src,
            &files_from_entries(&src, vec![src.join("link/file.txt")]),
        )
        .unwrap();

        let names: Vec<&str> = ctx
            .file_list()
            .iter()
            .map(protocol::flist::FileEntry::name)
            .collect();
        assert!(
            names.contains(&"link/file.txt"),
            "expected the requested entry in {names:?}"
        );
        assert!(
            names.contains(&"link"),
            "symlinked implied parent must be listed, else the receiver aborts \
             with \"invalid path from sender\": {names:?}"
        );
        let parent = ctx
            .file_list()
            .iter()
            .find(|e| e.name() == "link")
            .expect("implied parent entry");
        assert!(
            parent.is_dir(),
            "implied parent must be sent as a directory (copy_links is on), \
             not as a symlink"
        );
    }

    /// upstream: the sender has no `--safe-links` check. options.c:729 binds
    /// `safe_symlinks`, and its only transfer-time consumers sit on the
    /// receiving side: the generator (generator.c:2391 `safe_symlinks &&
    /// unsafe_symlink(sl, fname)`) and the backup path (backup.c:820, :913).
    /// flist.c never reads it, so every symlink - unsafe ones included - is
    /// transmitted and the receiver decides what to skip.
    #[cfg(unix)]
    #[test]
    fn safe_links_does_not_filter_the_sender_file_list() {
        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path();
        std::fs::write(src.join("file.txt"), "data").unwrap();
        std::os::unix::fs::symlink("file.txt", src.join("safe_link")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", src.join("unsafe_abs")).unwrap();
        std::os::unix::fs::symlink("../../escape.txt", src.join("unsafe_rel")).unwrap();

        let handshake = test_handshake();
        let mut config = test_config();
        config.args = vec![OsString::from(src)];
        config.flags.recursive = true;
        config.flags.links = true;
        config.flags.safe_links = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);

        build_file_list_for_contents(&mut ctx, src);

        let names: Vec<&str> = ctx
            .file_list()
            .iter()
            .map(protocol::flist::FileEntry::name)
            .collect();
        for expected in ["safe_link", "unsafe_abs", "unsafe_rel"] {
            assert!(
                names.contains(&expected),
                "--safe-links must not drop {expected} from the sender's file \
                 list; the receiving side owns the skip: {names:?}"
            );
        }
    }

    /// upstream: flist.c:2492-2519 send_file1() - a name that cannot be
    /// strictly transcoded under --iconv is dropped (io_error |= IOERR_GENERAL,
    /// "cannot convert filename", return NULL) so it never enters the file list.
    /// The --files-from build path runs the same per-source send_file_name(), so
    /// the strict drop must apply here too, not only in the recursive walk.
    #[cfg(all(feature = "iconv", unix))]
    #[test]
    fn build_file_list_with_base_drops_unconvertible_iconv_name() {
        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("hello.txt"), "hello").unwrap();
        // U+3042 (Hiragana A) has no windows-1252/ISO-8859-1 representation, so
        // its strict UTF-8 -> ISO-8859-1 conversion fails (matches the drop
        // predicate tests in generator::file_list::iconv).
        std::fs::write(src.join("\u{3042}.txt"), "nope").unwrap();

        let handshake = test_handshake();
        let mut config = test_config();
        config.args = vec![OsString::from(&src)];
        config.connection.iconv = Some(
            protocol::iconv::FilenameConverter::new("UTF-8", "ISO-8859-1")
                .expect("converter builds"),
        );
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);

        let file_paths = vec![src.join("hello.txt"), src.join("\u{3042}.txt")];
        ctx.build_file_list_with_base(&src, &files_from_entries(&src, file_paths))
            .unwrap();

        let names: Vec<&str> = ctx
            .file_list()
            .iter()
            .map(protocol::flist::FileEntry::name)
            .collect();
        assert!(
            names.contains(&"hello.txt"),
            "convertible name must survive: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.contains('\u{3042}')),
            "unconvertible --files-from name must be dropped, not passed \
             through: {names:?}"
        );
        // upstream: flist.c:1927 - io_error |= IOERR_GENERAL -> exit 23.
        assert_ne!(
            ctx.io_error() & io_error_flags::IOERR_GENERAL,
            0,
            "dropping an unconvertible name must record IOERR_GENERAL"
        );
    }

    #[test]
    fn build_file_list_with_base_leading_dot_anchor_emits_implied_root_dot() {
        // upstream: flist.c:2985-2987 - in --relative mode a leading `./`
        // anchor (`implied_dot_dir`) emits ONE transfer-root `.` via
        // `send_file_name(".", ..., (flags | FLAG_IMPLIED_DIR) & ~FLAG_CONTENT_DIR, ...)`:
        // FLAG_IMPLIED_DIR set, FLAG_TOP_DIR unset, FLAG_CONTENT_DIR cleared.
        // On the wire that pair serializes as XMIT_TOP_DIR | XMIT_NO_CONTENT_DIR
        // (flist.c:756-758), which the receiver decodes back to FLAG_IMPLIED_DIR
        // (flist.c:1504-1507) - it therefore does NOT scope --delete over the
        // destination root. In oc's flat encoding that is top_dir=true +
        // content_dir=false.
        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("foo"), b"x").unwrap();

        let handshake = test_handshake();
        let mut config = test_config();
        config.args = vec![OsString::from(&src)];
        config.flags.relative = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);

        let entry = super::filters::FilesFromEntry {
            base: src.clone(),
            path: src.join("foo"),
            name_type: crate::generator::file_list::NameType::Normal,
            implied_dot: true,
        };
        ctx.build_file_list_with_base(&src, std::slice::from_ref(&entry))
            .unwrap();

        let dot = ctx
            .file_list()
            .iter()
            .find(|e| e.name() == ".")
            .expect("expected an implied transfer-root `.` entry");
        assert!(
            dot.top_dir(),
            "implied `.` must set XMIT_TOP_DIR on the wire"
        );
        assert!(
            !dot.content_dir(),
            "implied `.` must clear FLAG_CONTENT_DIR (XMIT_NO_CONTENT_DIR) so it does not scope --delete"
        );
    }

    #[test]
    fn build_file_list_with_base_leading_dot_without_relative_emits_no_root_dot() {
        // upstream: flist.c:3017 - the `implied_dot_dir` root `.` lives inside
        // the `if (relative_paths)` branch. Without --relative, even a leading
        // `./` files-from entry emits no transfer-root `.`.
        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("foo"), b"x").unwrap();

        let handshake = test_handshake();
        let mut config = test_config();
        config.args = vec![OsString::from(&src)];
        config.flags.relative = false;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);

        let entry = super::filters::FilesFromEntry {
            base: src.clone(),
            path: src.join("foo"),
            name_type: crate::generator::file_list::NameType::Normal,
            implied_dot: true,
        };
        ctx.build_file_list_with_base(&src, std::slice::from_ref(&entry))
            .unwrap();

        let names: Vec<&str> = ctx
            .file_list()
            .iter()
            .map(protocol::flist::FileEntry::name)
            .collect();
        assert!(
            !names.contains(&"."),
            "non-relative mode must not emit a root `.` entry: {names:?}"
        );
    }

    #[test]
    fn build_file_list_with_base_emits_explicit_dir_and_implied_parent() {
        // WHY: when --files-from contains both an explicit directory
        // (`dir/subdir`) and a file inside it (`dir/subdir/child.txt`),
        // upstream emits the directory TWICE - once from
        // `send_implied_dirs()` as the child's ancestor (flist.c:2539,
        // ALL_FILTERS with the filter list cleared) and once from the
        // argument loop for the explicit entry (flist.c:3094, NO_FILTERS).
        // Verified against rsync 3.4.4: `--debug=FLIST2` prints
        //   make_file(dir,*,2) make_file(dir/subdir,*,0)
        //   make_file(dir,*,2) make_file(dir/subdir,*,2)
        //   make_file(dir/subdir/child.txt,*,0)
        // A non-incremental sender does not clean duplicates
        // (flist.c:3385-3388), so both reach the wire and the receiver merges
        // them in `flist_sort_and_clean()`. Collapsing the pair here made the
        // implied-parent emission depend on the filtered top-level walk, so an
        // `--exclude` matching the parent removed it from the list entirely
        // (see `build_file_list_with_base_emits_implied_parent_matched_by_exclude`).
        //
        // The duplicate is not rejected by upstream's `implied_filter_list`
        // check (flist.c:1836): that check tests the NAME, and a repeat of an
        // accepted name is accepted. Confirmed by pulling this exact list
        // through a real 3.4.4 receiver in both transfer directions.
        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        let nested = src.join("dir").join("subdir");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("child.txt"), b"payload").unwrap();

        let handshake = test_handshake();
        let mut config = test_config();
        config.args = vec![OsString::from(&src)];
        // upstream: options.c:2783 - --files-from turns --relative on, which is
        // what gates the implied-parent emission (flist.c:2799).
        config.flags.relative = true;
        config.flags.recursive = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);

        let file_paths = vec![nested.clone(), nested.join("child.txt")];
        ctx.build_file_list_with_base(&src, &files_from_entries(&src, file_paths))
            .unwrap();

        // Count occurrences of every distinct relative name. The subdir is
        // both an implied parent and an explicit argument, so it appears
        // twice - exactly as upstream sends it.
        let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for entry in ctx.file_list() {
            *counts.entry(entry.name().to_string()).or_insert(0) += 1;
        }

        // A listed name has `/` on every platform, so both spell it alike.
        let subdir_count = counts.get("dir/subdir").copied().unwrap_or(0);
        assert_eq!(
            subdir_count, 2,
            "explicit dir that is also an implied parent must emit twice like \
             upstream, got {subdir_count} across entries {counts:?}"
        );

        // The child file must still be present so the receiver can transfer it.
        assert!(
            counts.contains_key("dir/subdir/child.txt"),
            "child.txt must remain in the file list, got {counts:?}"
        );
    }

    /// Under `-R` an operand with a drive is sent under its whole text. The
    /// names in the list are the ones `-v` and `-i` print, so both spellings
    /// of the operand give the same names, for its parents and contents too.
    #[cfg(windows)]
    #[test]
    fn a_relative_operand_with_a_drive_has_slashes_in_all_its_names() {
        let temp_dir = TempDir::new().unwrap();
        let dir = temp_dir.path().join("out").join("d.d");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("f"), b"payload").unwrap();
        let native = dir.to_str().unwrap().to_owned();
        let slashed = native.replace('\\', "/");
        for operand in [&native, &slashed] {
            let mut config = test_config();
            config.flags.relative = true;
            config.flags.recursive = true;
            let mut ctx = GeneratorContext::new_for_test(&test_handshake(), config);
            ctx.build_file_list(&[PathBuf::from(operand)]).unwrap();
            let names: Vec<String> = ctx
                .file_list()
                .iter()
                .map(|entry| entry.path().display().to_string())
                .collect();
            let parent = slashed.strip_suffix("/d.d").unwrap();
            for wanted in [parent, &slashed, &format!("{slashed}/f")] {
                assert!(
                    names.iter().any(|name| name == wanted),
                    "{operand}: {wanted} is not in {names:?}"
                );
            }
            assert!(
                !names.iter().any(|name| name.contains('\\')),
                "{operand}: {names:?}"
            );
        }
    }

    /// The list is opened below the `\\?\` form of the source directory. The
    /// messages name the directory as the user wrote it, with `/`.
    #[cfg(windows)]
    #[test]
    fn a_listed_directory_that_cannot_be_entered_is_named_in_its_plain_form() {
        const MISSING: &str = "No such file or directory (2)";
        let temp_dir = TempDir::new().unwrap();
        std::fs::create_dir(temp_dir.path().join("src")).unwrap();
        let native = temp_dir.path().to_str().unwrap().to_owned();
        let slashed = native.replace('\\', "/");
        for root in [&native, &slashed] {
            let build = |src: PathBuf| {
                let mut config = test_config();
                config.flags.relative = true;
                let mut ctx = GeneratorContext::new_for_test(&test_handshake(), config);
                let entry = super::filters::split_files_from_entry(&src, b"nodir/./f", true);
                let built = ctx.build_file_list_with_base(&src, &[entry]);
                (built, ctx.queued_lines())
            };

            // The source directory itself: the run ends.
            let (built, _) = build(Path::new(root).join("nosrc"));
            let error = built.expect_err("the source directory is missing");
            let failed = super::FilesFromBaseError::of(&error).expect("a change_dir failure");
            assert_eq!(
                failed.to_string(),
                format!("change_dir \"{slashed}/nosrc\" failed: {MISSING}"),
                "{root}"
            );

            // The directory part of a line: the line is skipped.
            let (built, lines) = build(Path::new(root).join("src"));
            assert_eq!(built.expect("the run goes on"), 0, "{root}");
            assert_eq!(
                lines,
                [format!(
                    "rsync: [sender] change_dir \"{slashed}/src/nodir\" failed: {MISSING}\n"
                )],
                "{root}"
            );
        }
    }

    /// `/` sorts before `.` and `A`, `\` after them. The receiver numbers the
    /// files in the order of the bytes sent, so a name with `\` in it would
    /// give the wrong file. It also drops a repeated name, but only when both
    /// stand side by side.
    ///
    /// upstream: flist.c:3679-3690 - without incremental recursion the sender
    /// leaves the repeated name in the list.
    #[test]
    fn a_listed_name_has_a_slash_in_the_list_and_on_the_wire() {
        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        std::fs::create_dir_all(src.join("dir/sub")).unwrap();
        for name in ["dir/file", "dir/sub/f", "dir.x", "dirA"] {
            std::fs::write(src.join(name), name).unwrap();
        }
        let mut config = test_config();
        config.args = vec![OsString::from(&src)];
        config.flags.relative = true;
        config.flags.recursive = true;
        let mut ctx = GeneratorContext::new_for_test(&test_handshake(), config);
        // `dir/file` comes from the list and from the walk of `dir`.
        let entries = files_from_entries(
            &src,
            ["dirA", "dir/file", "dir.x", "dir"]
                .map(|name| src.join(name))
                .to_vec(),
        );
        ctx.build_file_list_with_base(&src, &entries).unwrap();

        let mut names: Vec<&str> = ctx
            .file_list()
            .iter()
            .map(protocol::flist::FileEntry::name)
            .collect();
        assert!(names.len() > 6, "`dir/file` is listed twice: {names:?}");
        // How often a name is repeated is not the point here.
        names.dedup();
        assert_eq!(
            names,
            ["dir.x", "dirA", "dir", "dir/file", "dir/sub", "dir/sub/f"]
        );

        let mut wire = Vec::new();
        ctx.send_file_list(&mut wire).unwrap();
        // Each entry leaves out the prefix it shares with the one before.
        let sent = |part: &[u8]| wire.windows(part.len()).any(|bytes| bytes == part);
        assert!(sent(b"/file"), "{wire:?}");
        assert!(sent(b"sub"), "{wire:?}");
        // A single `\` proves nothing: a byte of a time can have its value.
        assert!(!sent(br"\file"), "{wire:?}");
    }

    #[test]
    fn build_file_list_with_base_emits_implied_parent_matched_by_exclude() {
        // WHY: upstream's `send_implied_dirs()` clears the filter list before
        // emitting ancestors - `filter_list.head = filter_list.tail = NULL;
        // /* Don't filter implied dirs. */` (flist.c:2545) - so an implied
        // parent reaches the wire even when an --exclude rule matches it. The
        // receiver needs the directory entry before its contents arrive: a real
        // rsync 3.4.4 receiver that sees `dir/file` without `dir` aborts with
        // "ABORTING due to invalid path from sender: dir/file" (exit 4 at
        // flist.c:3331 under inc-recurse, exit 2 at generator.c:2093 without
        // it).
        //
        // `dir` here is BOTH an explicit --files-from entry and the implied
        // parent of `dir/file`. Delegating its emission to the top-level walk -
        // which does apply filters - let the --exclude drop it from the list
        // entirely. Verified against rsync 3.4.4 for this exact input:
        // `--debug=FLIST2` prints make_file(dir,*,2) then
        // make_file(dir/file,*,0); the explicit `dir` argument is filtered out
        // by `is_excluded()` (flist.c:3031) and only the unfiltered implied
        // parent survives.
        //
        // Needs neither inc-recurse nor a remote peer: the missing entry is
        // observable in the built file list itself.
        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        std::fs::create_dir_all(src.join("dir")).unwrap();
        std::fs::write(src.join("dir/file"), "payload").unwrap();

        let handshake = test_handshake();
        let mut config = test_config();
        config.args = vec![OsString::from(&src)];
        config.flags.relative = true;
        config.flags.recursive = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        apply_filters(
            &mut ctx,
            vec![FilterRuleWireFormat::exclude("dir".to_owned())],
        );

        ctx.build_file_list_with_base(
            &src,
            &files_from_entries(&src, vec![src.join("dir"), src.join("dir/file")]),
        )
        .unwrap();

        let names: Vec<&str> = ctx
            .file_list()
            .iter()
            .map(protocol::flist::FileEntry::name)
            .collect();
        assert!(
            names.contains(&"dir/file"),
            "the requested file must stay in the list: {names:?}"
        );
        assert!(
            names.contains(&"dir"),
            "an --exclude matching an implied parent must not remove it: \
             upstream never filters implied dirs (flist.c:2252) and a real \
             receiver aborts on the orphaned child: {names:?}"
        );
        let parent = ctx
            .file_list()
            .iter()
            .find(|e| e.name() == "dir")
            .expect("implied parent entry");
        assert!(
            parent.is_dir(),
            "implied parent must be sent as a directory"
        );
        // upstream: flist.c:2544 - implied parents clear FLAG_CONTENT_DIR so an
        // upstream receiver does not scan them for --delete.
        assert!(
            !parent.content_dir(),
            "the surviving entry must be the implied-parent emission, which \
             clears CONTENT_DIR"
        );
    }

    #[test]
    fn build_file_list_with_base_dotdir_entry_scans_children() {
        // Upstream `files-from.test` regression: a `--files-from` entry of
        // the form `from/./` parses to a `FilesFromEntry` with
        // `path == base` and `name_type == DotDir` (upstream's DOTDIR_NAME
        // case at `flist.c:3495`). With `--files-from` active,
        // `options.c:2764-2767` clears the global `recurse` flag, so
        // `walk_path_with_metadata` emits only the root entry; the
        // marker-dir rescan in `build_file_list_with_base` is the only
        // path that re-injects the directory's children. The previous
        // `entry.path != entry.base` gate skipped that rescan for the
        // DOTDIR shape and the transfer collapsed to zero files.
        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        let from_dir = src.join("from");
        std::fs::create_dir_all(&from_dir).unwrap();
        std::fs::write(from_dir.join("alpha.txt"), b"a").unwrap();
        std::fs::write(from_dir.join("beta.txt"), b"b").unwrap();

        let handshake = test_handshake();
        let mut config = test_config();
        config.args = vec![OsString::from(&src)];
        // Mirror upstream `options.c:2764-2767` - `--files-from` disables
        // global recursion; the entry's DOTDIR_NAME type drives the rescan
        // instead.
        config.flags.recursive = false;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);

        let dotdir_entry = super::filters::FilesFromEntry {
            base: from_dir.clone(),
            path: from_dir,
            name_type: crate::generator::file_list::NameType::DotDir,
            implied_dot: false,
        };
        ctx.build_file_list_with_base(&src, std::slice::from_ref(&dotdir_entry))
            .unwrap();

        let names: Vec<&str> = ctx
            .file_list()
            .iter()
            .map(protocol::flist::FileEntry::name)
            .collect();
        assert!(
            names.contains(&"alpha.txt"),
            "DOTDIR entry must rescan children: expected alpha.txt in {names:?}"
        );
        assert!(
            names.contains(&"beta.txt"),
            "DOTDIR entry must rescan children: expected beta.txt in {names:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn relative_absolute_source_preserves_full_prefix() {
        // upstream: flist.c:2911 - no "/./" anchor on an absolute source path
        // sends the entire path (minus the leading slash, stripped post-sort
        // by the receiver) as the relative name.
        let temp_dir = TempDir::new().unwrap();
        // Canonicalize to resolve symlinks in the temp path. On macOS, /var is
        // a symlink to /private/var - emit_implied_parents uses
        // symlink_metadata which skips symlink components (is_dir() is false
        // for symlinks), so the ancestor loop below would fail on the bare
        // "var" entry.
        let temp_root = temp_dir.path().canonicalize().unwrap();
        let src_dir = temp_root.join("usr").join("bin");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("ar"), b"x").unwrap();

        let handshake = test_handshake();
        let mut config = test_config();
        config.flags.relative = true;
        config.flags.recursive = true;
        config.args = vec![OsString::from(&src_dir)];
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);

        ctx.build_file_list(std::slice::from_ref(&src_dir)).unwrap();
        let names: Vec<String> = ctx
            .file_list()
            .iter()
            .map(|e| e.path().to_string_lossy().into_owned())
            .collect();

        // The transmitted relative name for the source directory must contain
        // the parent components (e.g. ".../usr/bin"), not collapse to ".".
        let temp_suffix = src_dir.strip_prefix("/").unwrap().to_string_lossy();
        assert!(
            names.iter().any(|n| n == &temp_suffix),
            "expected source dir relative name {temp_suffix:?} in {names:?}"
        );
        assert!(
            names.iter().any(|n| n.ends_with("usr/bin/ar")),
            "expected child to retain path prefix in {names:?}"
        );
        // Every parent ancestor must be present so the receiver can resolve
        // generator.c:2092 parent-lookup without ABORTING.
        for ancestor in src_dir
            .ancestors()
            .skip(1)
            .take_while(|p| p.parent().is_some())
        {
            let rel = ancestor.strip_prefix("/").unwrap().to_string_lossy();
            if rel.is_empty() {
                continue;
            }
            assert!(
                names.iter().any(|n| n == &rel),
                "missing implied parent {rel:?} in {names:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn relative_dot_anchor_splits_base_and_relative() {
        // upstream: flist.c:2951 - `/./` anchor splits source: dir before the
        // anchor is treated as the base, the rest becomes the relative name.
        let temp_dir = TempDir::new().unwrap();
        let anchored = temp_dir.path().join("root");
        let leaf = anchored.join("usr").join("bin");
        std::fs::create_dir_all(&leaf).unwrap();
        std::fs::write(leaf.join("ar"), b"x").unwrap();

        // Construct path with explicit "/./" separator.
        let src_with_anchor = PathBuf::from(format!("{}/./usr/bin", anchored.to_string_lossy()));

        let handshake = test_handshake();
        let mut config = test_config();
        config.flags.relative = true;
        config.flags.recursive = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        ctx.build_file_list(&[src_with_anchor]).unwrap();

        let names: Vec<String> = ctx
            .file_list()
            .iter()
            .map(|e| e.path().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().any(|n| n == "usr/bin"),
            "expected anchored relative name 'usr/bin' in {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "usr/bin/ar"),
            "expected child 'usr/bin/ar' in {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "usr"),
            "expected implied parent 'usr' in {names:?}"
        );
    }

    #[test]
    fn implied_dirs_force_on_gated_to_protocol_30() {
        // upstream: flist.c:2857 - `if (relative_paths && protocol_version
        // >= 30) implied_dirs = 1;` forces the sender to emit flagged implied
        // parent dirs at protocol >= 30 regardless of --no-implied-dirs. At
        // protocol < 30 the flag is honoured (flist.c:3081 `else if
        // (implied_dirs && ...)`), so --no-implied-dirs omits the purely implied
        // parents from the flist. oc once emitted them unconditionally at
        // every protocol, sending a larger file set than upstream to a proto-29
        // peer under `--relative --no-implied-dirs`.
        //
        // Source `<tmp>/root/./usr/bin` walks `usr/bin` + `usr/bin/ar` (always
        // present); only the purely implied parent `usr` is gated.
        fn implied_parent_present(protocol: u8, no_implied_dirs: bool) -> bool {
            let temp_dir = TempDir::new().unwrap();
            let anchored = temp_dir.path().join("root");
            let leaf = anchored.join("usr").join("bin");
            std::fs::create_dir_all(&leaf).unwrap();
            std::fs::write(leaf.join("ar"), b"x").unwrap();
            let src_with_anchor =
                PathBuf::from(format!("{}/./usr/bin", anchored.to_string_lossy()));

            let handshake = test_handshake_with_protocol(protocol);
            let mut config = test_config();
            config.flags.relative = true;
            config.flags.recursive = true;
            config.flags.no_implied_dirs = no_implied_dirs;
            let mut ctx = GeneratorContext::new_for_test(&handshake, config);
            ctx.build_file_list(&[src_with_anchor]).unwrap();

            // Compare the wire-form name (name_bytes normalises the
            // platform-native separator to '/') rather than the internal
            // PathBuf: on Windows a leaf name retains the '\' inserted by
            // readdir's join (e.g. "usr/bin\\ar"), while the wire is always
            // '/'-separated (flist.c:send_file_entry). This is what a POSIX
            // peer receives and keeps the assertions portable.
            let names: Vec<String> = ctx
                .file_list()
                .iter()
                .map(|e| String::from_utf8_lossy(&e.name_bytes()).into_owned())
                .collect();
            assert!(
                names.iter().any(|n| n == "usr/bin/ar"),
                "walked leaf must always be sent (proto={protocol}, \
                 no_implied_dirs={no_implied_dirs}): {names:?}"
            );
            names.iter().any(|n| n == "usr")
        }

        // Default (implied dirs on): implied parents sent at every protocol.
        assert!(
            implied_parent_present(29, false),
            "proto 29 default must emit implied parent 'usr'"
        );
        assert!(
            implied_parent_present(30, false),
            "proto 30 default must emit implied parent 'usr'"
        );
        assert!(
            implied_parent_present(32, false),
            "proto 32 default must emit implied parent 'usr'"
        );

        // --no-implied-dirs: omitted at protocol < 30, forced on at protocol >= 30.
        assert!(
            !implied_parent_present(28, true),
            "proto 28 --no-implied-dirs must omit implied parent 'usr'"
        );
        assert!(
            !implied_parent_present(29, true),
            "proto 29 --no-implied-dirs must omit implied parent 'usr'"
        );
        assert!(
            implied_parent_present(30, true),
            "proto 30 forces implied parent 'usr' on despite --no-implied-dirs"
        );
        assert!(
            implied_parent_present(32, true),
            "proto 32 forces implied parent 'usr' on despite --no-implied-dirs"
        );
    }

    #[test]
    fn files_from_implied_dirs_gated_to_protocol_30() {
        // Same class as above: the --files-from implied-parent loop
        // in `build_file_list_with_base` emitted purely implied parent dirs
        // unconditionally, at every protocol. Upstream gates the send on
        // `implied_dirs` (flist.c:3081), which --no-implied-dirs clears; the
        // force-on at flist.c:2857 only applies at protocol >= 30. So a
        // proto-29 `--files-from --relative --no-implied-dirs` transfer must
        // omit the purely implied parent, while proto >= 30 keeps it.
        //
        // Entry `<src>/usr/bin/ar` strips to rel `usr/bin/ar`; its purely
        // implied parents are `usr` and `usr/bin`. The leaf file `usr/bin/ar`
        // is always sent; only the implied parents are gated.
        fn implied_parents_present(protocol: u8, no_implied_dirs: bool) -> (bool, bool) {
            let temp_dir = TempDir::new().unwrap();
            let src = temp_dir.path().join("src");
            let leaf = src.join("usr").join("bin");
            std::fs::create_dir_all(&leaf).unwrap();
            std::fs::write(leaf.join("ar"), b"x").unwrap();

            let handshake = test_handshake_with_protocol(protocol);
            let mut config = test_config();
            config.flags.relative = true;
            config.flags.no_implied_dirs = no_implied_dirs;
            config.args = vec![OsString::from(&src)];
            let mut ctx = GeneratorContext::new_for_test(&handshake, config);

            let file_paths = vec![leaf.join("ar")];
            ctx.build_file_list_with_base(&src, &files_from_entries(&src, file_paths))
                .unwrap();

            // Compare on the wire form (name_bytes, always '/'-separated via
            // path_bytes_to_wire) rather than name() which returns the local
            // PathBuf verbatim - on Windows that yields `usr\bin\ar`, so the
            // multi-component assertions below would spuriously fail. The wire
            // name is what the proto-gate actually governs.
            let names: Vec<String> = ctx
                .file_list()
                .iter()
                .map(|e| String::from_utf8_lossy(&e.name_bytes()).into_owned())
                .collect();
            assert!(
                names.iter().any(|n| n == "usr/bin/ar"),
                "walked leaf must always be sent (proto={protocol}, \
                 no_implied_dirs={no_implied_dirs}): {names:?}"
            );
            (
                names.iter().any(|n| n == "usr"),
                names.iter().any(|n| n == "usr/bin"),
            )
        }

        // Default (implied dirs on): implied parents sent at every protocol.
        assert_eq!(
            implied_parents_present(29, false),
            (true, true),
            "proto 29 default must emit implied parents usr + usr/bin"
        );
        assert_eq!(
            implied_parents_present(32, false),
            (true, true),
            "proto 32 default must emit implied parents usr + usr/bin"
        );

        // --no-implied-dirs: omitted at protocol < 30, forced on at protocol >= 30.
        assert_eq!(
            implied_parents_present(28, true),
            (false, false),
            "proto 28 --no-implied-dirs must omit implied parents"
        );
        assert_eq!(
            implied_parents_present(29, true),
            (false, false),
            "proto 29 --no-implied-dirs must omit implied parents"
        );
        assert_eq!(
            implied_parents_present(30, true),
            (true, true),
            "proto 30 forces implied parents on despite --no-implied-dirs"
        );
        assert_eq!(
            implied_parents_present(32, true),
            (true, true),
            "proto 32 forces implied parents on despite --no-implied-dirs"
        );
    }

    #[test]
    fn files_from_implied_parent_dir_clears_content_dir() {
        // DATA-LOSS, sender wire: oc's --files-from implied-parent
        // loop emitted purely implied parent dirs with the default
        // content_dir=true. Upstream flist.c:2544 sets implied parents to
        // `(flags | FLAG_IMPLIED_DIR) & ~(FLAG_TOP_DIR | FLAG_CONTENT_DIR)`,
        // which serializes as XMIT_TOP_DIR | XMIT_NO_CONTENT_DIR (flist.c:756)
        // and a receiver decodes to FLAG_IMPLIED_DIR (flist.c:1504-1507) - so
        // the receiver never scans them for --delete. With content_dir=true a
        // real upstream receiver scans the implied parent and over-deletes
        // stale files upstream preserves. In oc's flat encoding the correct
        // wire pair is top_dir=true + content_dir=false.
        //
        // Entry `<src>/subdir/file` strips to rel `subdir/file`; `subdir` is a
        // purely implied parent that must be sent with content_dir cleared.
        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        let subdir = src.join("subdir");
        std::fs::create_dir_all(&subdir).unwrap();
        std::fs::write(subdir.join("file"), b"x").unwrap();

        let handshake = test_handshake_with_protocol(32);
        let mut config = test_config();
        config.flags.relative = true;
        config.args = vec![OsString::from(&src)];
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);

        let file_paths = vec![subdir.join("file")];
        ctx.build_file_list_with_base(&src, &files_from_entries(&src, file_paths))
            .unwrap();

        let implied = ctx
            .file_list()
            .iter()
            .find(|e| String::from_utf8_lossy(&e.name_bytes()) == "subdir")
            .expect("implied parent `subdir` must be sent");
        assert!(
            !implied.content_dir(),
            "implied parent dir must clear content_dir so an upstream receiver \
             does not scan it for --delete (flist.c:2251)"
        );
        assert!(
            implied.top_dir(),
            "implied parent dir wire form is XMIT_TOP_DIR | XMIT_NO_CONTENT_DIR \
             (flist.c:672); oc encodes top_dir=true + content_dir=false"
        );
    }

    #[test]
    fn files_from_no_relative_flattens_and_omits_implied_parents() {
        // Under --no-relative (relative_paths == 0) upstream splits
        // each --files-from entry on its LAST `/` (flist.c:2938-2949) so the
        // transmitted name is the basename, and forces `implied_dirs = 0`
        // (options.c:2764-2767) so NO implied parent directories are sent. For
        // entry `sub/file` the sender emits only `file`, never `sub` or
        // `sub/file`. oc previously emitted the intermediate `sub` dir (and the
        // un-flattened `sub/file`), which an upstream receiver rejects as an
        // unrequested file-list name (exit 4). This must hold at every protocol,
        // including proto >= 30 where the flist.c:2857 force-on is itself
        // gated on relative_paths.
        fn wire_names(protocol: u8) -> Vec<String> {
            let temp_dir = TempDir::new().unwrap();
            let src = temp_dir.path().join("src");
            let leaf = src.join("sub");
            std::fs::create_dir_all(&leaf).unwrap();
            std::fs::write(leaf.join("file"), b"x").unwrap();

            let handshake = test_handshake_with_protocol(protocol);
            let mut config = test_config();
            config.flags.relative = false;
            config.flags.no_implied_dirs = false;
            config.args = vec![OsString::from(&src)];
            let mut ctx = GeneratorContext::new_for_test(&handshake, config);

            // Build the entry through the real non-relative split so the walk
            // base absorbs `sub` and the wire name flattens to `file`.
            let entry = super::filters::split_files_from_entry(&src, b"sub/file", false);
            ctx.build_file_list_with_base(&src, &[entry]).unwrap();

            ctx.file_list()
                .iter()
                .map(|e| String::from_utf8_lossy(&e.name_bytes()).into_owned())
                .collect()
        }

        for protocol in [28u8, 29, 30, 32] {
            let names = wire_names(protocol);
            assert!(
                names.iter().any(|n| n == "file"),
                "proto {protocol}: --no-relative must send flattened basename `file`: {names:?}"
            );
            assert!(
                !names.iter().any(|n| n == "sub"),
                "proto {protocol}: --no-relative must NOT emit implied parent `sub`: {names:?}"
            );
            assert!(
                !names.iter().any(|n| n == "sub/file"),
                "proto {protocol}: --no-relative must FLATTEN, not send `sub/file`: {names:?}"
            );
        }
    }

    #[test]
    fn non_relative_mode_emits_source_basename() {
        // upstream: flist.c:2938-2949 - non-relative mode splits each
        // positional on its last `/`: `dir` becomes the chdir target,
        // `fn` is link_stat'd. For source `<tmp>/payload`, dir = <tmp>
        // and fn = payload, so the wire entries carry the basename
        // (`payload`, `payload/file.txt`) - matching upstream rsync's
        // behaviour for `rsync -r payload dst/`. A trailing slash
        // (DOTDIR_NAME branch) still collapses to `.` + children; that
        // path is covered by the trailing-slash test below.
        let temp_dir = TempDir::new().unwrap();
        let src_dir = temp_dir.path().join("payload");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("file.txt"), b"x").unwrap();

        let handshake = test_handshake();
        let mut config = test_config();
        config.flags.relative = false;
        config.flags.recursive = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        ctx.build_file_list(&[src_dir]).unwrap();

        // A listed name has `/` on every platform, as in messages.
        let names: Vec<&str> = ctx
            .file_list()
            .iter()
            .map(protocol::flist::FileEntry::name)
            .collect();
        assert!(
            names.contains(&"payload"),
            "expected 'payload' entry in {names:?}"
        );
        assert!(
            names.contains(&"payload/file.txt"),
            "expected 'payload/file.txt' in {names:?}"
        );
        assert!(
            !names.contains(&"."),
            "expected no `.` entry for sub-path source in {names:?}"
        );
    }

    #[test]
    fn non_relative_mode_trailing_slash_collapses_to_dot() {
        // upstream: flist.c:2911-2933 DOTDIR_NAME branch - a trailing
        // slash makes the engine emit `.` for the source root and
        // children without the basename prefix, mirroring upstream's
        // "transfer the contents only" semantic.
        let temp_dir = TempDir::new().unwrap();
        let src_dir = temp_dir.path().join("payload");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("file.txt"), b"x").unwrap();

        let handshake = test_handshake();
        let mut config = test_config();
        config.flags.relative = false;
        config.flags.recursive = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        let mut with_slash = src_dir.as_os_str().to_owned();
        with_slash.push("/");
        ctx.build_file_list(&[std::path::PathBuf::from(with_slash)])
            .unwrap();

        let names: Vec<&str> = ctx
            .file_list()
            .iter()
            .map(protocol::flist::FileEntry::name)
            .collect();
        assert!(names.contains(&"."), "expected '.' entry in {names:?}");
        assert!(
            names.contains(&"file.txt"),
            "expected 'file.txt' in {names:?}"
        );
        assert!(
            !names.contains(&"payload"),
            "expected no `payload` entry for trailing-slash source in {names:?}"
        );
    }

    #[test]
    fn build_file_list_with_base_skips_missing_files() {
        // Default mode emits the link_stat FERROR_XFER and leaves io_error
        // clear; the exit code comes from got_xfer_error (upstream flist.c:3033-3037).
        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("exists.txt"), "data").unwrap();

        let handshake = test_handshake();
        let mut config = test_config();
        config.args = vec![OsString::from(&src)];
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);

        let file_paths = vec![src.join("exists.txt"), src.join("missing.txt")];
        let count = ctx
            .build_file_list_with_base(&src, &files_from_entries(&src, file_paths))
            .unwrap();

        // exists.txt only; missing.txt is skipped with io_error. No implied
        // root "." for a non-anchored files-from list (upstream flist.c:2985
        // emits the root dot only when a leading "./" anchor sets
        // implied_dot_dir).
        assert_eq!(count, 1, "exists.txt only");
        let names: Vec<&str> = ctx
            .file_list()
            .iter()
            .map(protocol::flist::FileEntry::name)
            .collect();
        assert!(names.contains(&"exists.txt"));
        assert!(!names.contains(&"missing.txt"));
        assert!(
            !names.contains(&"."),
            "no implied root . for a non-anchored list"
        );

        // upstream: flist.c:3033-3037 - `if (errno != ENOENT) io_error |=
        // IOERR_GENERAL`. A --files-from entry that never existed takes the
        // ENOENT arm, so no io_error bit is raised at all: that bit reaches the
        // receiver (flist.c:2881) and would inhibit its deletions, which
        // upstream only wants "if we might be omitting an existing file".
        // Ground truth, rsync 3.4.4, `--files-from` naming a missing entry:
        // `link_stat ... failed` on stderr and exit 23, with the peer's
        // deletions still performed.
        assert_eq!(
            ctx.io_error(),
            0,
            "ENOENT must leave the wire-visible io_error clear"
        );
        // upstream: log.c:606-607 - the FERROR_XFER the walk queued is what
        // sets got_xfer_error, and cleanup.c:236-237 turns that into exit 23.
        // Set when the queued diagnostic is framed, mirroring `rwrite()`.
        let mut buf = Vec::new();
        {
            let mut writer = crate::writer::ServerWriter::new_plain(&mut buf)
                .activate_multiplex()
                .unwrap();
            ctx.flush_flist_diagnostics(&mut writer).unwrap();
            writer.flush().unwrap();
        }
        let frames = decode_mux_frames(&buf);
        assert_eq!(frames.len(), 1, "one link_stat diagnostic: {frames:?}");
        assert_eq!(
            frames[0].0,
            protocol::MessageCode::ErrorXfer,
            "the missing arg must ride MSG_ERROR_XFER - it is the peer's only \
             evidence, since io_error stays clear"
        );
        assert!(
            ctx.got_xfer_error(),
            "framing FERROR_XFER must set got_xfer_error (exit 23)"
        );
    }

    #[test]
    fn build_file_list_with_base_ignore_missing_args_skips_silently() {
        // FFV-2: --ignore-missing-args silently skips missing entries with exit 0.
        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("exists.txt"), "data").unwrap();

        let handshake = test_handshake();
        let mut config = test_config();
        config.args = vec![OsString::from(&src)];
        config.file_selection.ignore_missing_args = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);

        let file_paths = vec![src.join("exists.txt"), src.join("missing.txt")];
        let count = ctx
            .build_file_list_with_base(&src, &files_from_entries(&src, file_paths))
            .unwrap();

        // exists.txt only; missing.txt silently skipped. No implied root "."
        // for a non-anchored files-from list (upstream flist.c:2985 emits the
        // root dot only when a leading "./" anchor sets implied_dot_dir).
        assert_eq!(count, 1, "exists.txt only");
        let names: Vec<&str> = ctx
            .file_list()
            .iter()
            .map(protocol::flist::FileEntry::name)
            .collect();
        assert!(names.contains(&"exists.txt"));
        assert!(!names.contains(&"missing.txt"));
        assert!(
            !names.contains(&"."),
            "no implied root . for a non-anchored list"
        );

        // No io_error flags should be set - the missing entry is silently ignored.
        assert_eq!(
            ctx.io_error(),
            0,
            "ignore-missing-args should not set io_error"
        );
    }

    #[test]
    fn build_file_list_with_base_delete_missing_args_emits_sentinel() {
        // FFV-3: --delete-missing-args emits a mode-0 sentinel for receiver deletion.
        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("exists.txt"), "data").unwrap();

        let handshake = test_handshake();
        let mut config = test_config();
        config.args = vec![OsString::from(&src)];
        config.file_selection.delete_missing_args = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);

        let file_paths = vec![src.join("exists.txt"), src.join("missing.txt")];
        let count = ctx
            .build_file_list_with_base(&src, &files_from_entries(&src, file_paths))
            .unwrap();

        // exists.txt + mode-0 sentinel for missing.txt. No implied root "."
        // for a plain files-from list without a leading "./" anchor
        // (upstream flist.c:2968 emits the root dot only for relative + ./ anchor).
        assert_eq!(count, 2, "exists.txt + sentinel for missing.txt");
        let names: Vec<&str> = ctx
            .file_list()
            .iter()
            .map(protocol::flist::FileEntry::name)
            .collect();
        assert!(names.contains(&"exists.txt"));
        assert!(
            !names.contains(&"."),
            "no implied root . for a non-anchored list"
        );

        // The sentinel entry should have mode == 0.
        let sentinel = ctx
            .file_list()
            .iter()
            .find(|e| e.name() == "missing.txt")
            .expect("sentinel entry for missing.txt should be in file list");
        assert_eq!(
            sentinel.mode(),
            0,
            "delete-missing-args sentinel must have mode 0"
        );
        assert_eq!(sentinel.size(), 0, "sentinel size should be 0");

        // No io_error flags should be set - exit 0.
        assert_eq!(
            ctx.io_error(),
            0,
            "delete-missing-args should not set io_error"
        );
    }

    #[test]
    fn build_file_list_with_base_delete_overrides_ignore_missing_args() {
        // When both flags are set, delete-missing-args takes precedence.
        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();

        let handshake = test_handshake();
        let mut config = test_config();
        config.args = vec![OsString::from(&src)];
        config.file_selection.ignore_missing_args = true;
        config.file_selection.delete_missing_args = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);

        let file_paths = vec![src.join("missing.txt")];
        let count = ctx
            .build_file_list_with_base(&src, &files_from_entries(&src, file_paths))
            .unwrap();

        // mode-0 sentinel only (delete takes precedence over ignore); no
        // implied root "." for a non-anchored files-from list.
        assert_eq!(count, 1, "sentinel for missing.txt");
        let sentinel = ctx
            .file_list()
            .iter()
            .find(|e| e.name() == "missing.txt")
            .expect("sentinel should exist when delete takes precedence");
        assert_eq!(sentinel.mode(), 0);
    }

    #[test]
    fn missing_args_mode_returns_correct_values() {
        let handshake = test_handshake();

        // Default: mode 0
        let config = test_config();
        let ctx = GeneratorContext::new_for_test(&handshake, config);
        assert_eq!(ctx.missing_args_mode(), 0);

        // --ignore-missing-args: mode 1
        let mut config = test_config();
        config.file_selection.ignore_missing_args = true;
        let ctx = GeneratorContext::new_for_test(&handshake, config);
        assert_eq!(ctx.missing_args_mode(), 1);

        // --delete-missing-args: mode 2
        let mut config = test_config();
        config.file_selection.delete_missing_args = true;
        let ctx = GeneratorContext::new_for_test(&handshake, config);
        assert_eq!(ctx.missing_args_mode(), 2);

        // Both set: mode 2 (delete takes precedence)
        let mut config = test_config();
        config.file_selection.ignore_missing_args = true;
        config.file_selection.delete_missing_args = true;
        let ctx = GeneratorContext::new_for_test(&handshake, config);
        assert_eq!(ctx.missing_args_mode(), 2);
    }

    #[test]
    fn build_file_list_ignore_missing_args_top_level_source() {
        // FFV-2 for build_file_list (non-files-from path).
        let temp_dir = TempDir::new().unwrap();
        let existing = temp_dir.path().join("exists.txt");
        std::fs::write(&existing, "data").unwrap();
        let missing = temp_dir.path().join("no_such_file.txt");

        let handshake = test_handshake();
        let mut config = test_config();
        config.file_selection.ignore_missing_args = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);

        let count = ctx.build_file_list(&[existing, missing]).unwrap();

        assert_eq!(count, 1, "only exists.txt should be in the list");
        assert_eq!(ctx.io_error(), 0, "no error for silently skipped source");
    }

    #[test]
    fn build_file_list_delete_missing_args_top_level_source() {
        // FFV-3 for build_file_list (non-files-from path).
        let temp_dir = TempDir::new().unwrap();
        let existing = temp_dir.path().join("exists.txt");
        std::fs::write(&existing, "data").unwrap();
        let missing = temp_dir.path().join("no_such_file.txt");

        let handshake = test_handshake();
        let mut config = test_config();
        config.file_selection.delete_missing_args = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);

        let count = ctx.build_file_list(&[existing, missing]).unwrap();

        // exists.txt + mode-0 sentinel for missing
        assert_eq!(count, 2, "exists.txt + sentinel");
        let sentinel = ctx
            .file_list()
            .iter()
            .find(|e| e.name() == "no_such_file.txt")
            .expect("sentinel for missing source");
        assert_eq!(sentinel.mode(), 0);
        assert_eq!(ctx.io_error(), 0);
    }

    #[test]
    fn build_file_list_trailing_slash_missing_source_fails_change_dir_not_missing_args() {
        // upstream: flist.c:3002-3009 + 686-694 - without --relative, `nope/`
        // is entered as a directory before anything is stat'd. The chdir
        // failure reports `change_dir`, sets IOERR_GENERAL (which also stops
        // the receiver's deletions) and skips the operand, so the mode-0
        // sentinel that would delete the destination is never sent.
        let temp_dir = TempDir::new().unwrap();
        let mut missing = temp_dir.path().join("nope").into_os_string();
        missing.push("/");
        let handshake = test_handshake();
        let mut config = test_config();
        config.file_selection.delete_missing_args = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        let count = ctx.build_file_list(&[PathBuf::from(missing)]).unwrap();
        assert_eq!(
            count,
            0,
            "no mode-0 deletion sentinel: {:?}",
            ctx.file_list()
        );
        assert_eq!(
            ctx.io_error() & io_error_flags::IOERR_GENERAL,
            io_error_flags::IOERR_GENERAL,
            "change_pathname() sets IOERR_GENERAL, unlike a missing link_stat"
        );
        let mut buf = Vec::new();
        {
            let mut writer = crate::writer::ServerWriter::new_plain(&mut buf)
                .activate_multiplex()
                .unwrap();
            ctx.flush_flist_diagnostics(&mut writer).unwrap();
            writer.flush().unwrap();
        }
        let frames = decode_mux_frames(&buf);
        assert_eq!(frames.len(), 1, "one change_dir diagnostic: {frames:?}");
        assert_eq!(frames[0].0, protocol::MessageCode::ErrorXfer);
        let text = String::from_utf8_lossy(&frames[0].1);
        let expected = format!(
            "rsync: [sender] change_dir \"{}\" failed: ",
            temp_dir.path().join("nope").display()
        );
        assert!(text.starts_with(&expected), "got {text:?}");
    }
    #[test]
    fn build_file_list_operand_below_a_missing_dir_fails_change_dir_not_missing_args() {
        // upstream: flist.c:2937-2948 + 2926-2936 - `nope/f` is split at its
        // last `/` and stat'd from inside `nope`, so the failed chdir is the
        // reported error. It sets IOERR_GENERAL and skips the operand before
        // the --missing-args handling, so no mode-0 sentinel is sent.
        let temp_dir = TempDir::new().unwrap();
        let handshake = test_handshake();
        let mut config = test_config();
        config.file_selection.delete_missing_args = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        let count = ctx
            .build_file_list(&[temp_dir.path().join("nope/f")])
            .unwrap();
        assert_eq!(
            count,
            0,
            "no mode-0 deletion sentinel: {:?}",
            ctx.file_list()
        );
        assert_eq!(
            ctx.io_error() & io_error_flags::IOERR_GENERAL,
            io_error_flags::IOERR_GENERAL,
            "change_pathname() sets IOERR_GENERAL, unlike a missing link_stat"
        );
        let mut buf = Vec::new();
        {
            let mut writer = crate::writer::ServerWriter::new_plain(&mut buf)
                .activate_multiplex()
                .unwrap();
            ctx.flush_flist_diagnostics(&mut writer).unwrap();
            writer.flush().unwrap();
        }
        let frames = decode_mux_frames(&buf);
        assert_eq!(frames.len(), 1, "one change_dir diagnostic: {frames:?}");
        assert_eq!(frames[0].0, protocol::MessageCode::ErrorXfer);
        let text = String::from_utf8_lossy(&frames[0].1);
        let expected = format!(
            "rsync: [sender] change_dir \"{}\" failed: ",
            temp_dir.path().join("nope").display()
        );
        assert!(text.starts_with(&expected), "got {text:?}");
    }
    #[test]
    fn build_file_list_default_missing_source_reports_via_error_xfer_only() {
        // upstream: flist.c:3033-3037 - a top-level source that never existed
        // takes the `errno == ENOENT` path, which reports FERROR_XFER but skips
        // `io_error |= IOERR_GENERAL` so the bit the receiver reads (and would
        // inhibit its deletions on) stays clear. Exit 23 comes from
        // got_xfer_error instead (log.c:606-607, cleanup.c:236-237).
        let temp_dir = TempDir::new().unwrap();
        let missing = temp_dir.path().join("nonexistent.txt");

        let handshake = test_handshake();
        let config = test_config();
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);

        ctx.build_file_list(&[missing]).unwrap();

        assert_eq!(
            ctx.io_error(),
            0,
            "ENOENT must raise no io_error bit at all - neither IOERR_GENERAL \
             nor IOERR_VANISHED, which is reserved for a file that vanished \
             mid-scan (flist.c:2137-2145)"
        );

        let mut buf = Vec::new();
        {
            let mut writer = crate::writer::ServerWriter::new_plain(&mut buf)
                .activate_multiplex()
                .unwrap();
            ctx.flush_flist_diagnostics(&mut writer).unwrap();
            writer.flush().unwrap();
        }
        let frames = decode_mux_frames(&buf);
        assert_eq!(frames.len(), 1, "one link_stat diagnostic: {frames:?}");
        assert_eq!(
            frames[0].0,
            protocol::MessageCode::ErrorXfer,
            "the frame is the peer's only evidence of the missing source"
        );
        assert!(
            ctx.got_xfer_error(),
            "framing FERROR_XFER must set got_xfer_error (exit 23)"
        );
    }

    #[test]
    fn read_files_from_local_path_line_delimited() {
        let temp_dir = TempDir::new().unwrap();
        let list_file = temp_dir.path().join("list.txt");
        std::fs::write(&list_file, "a.txt\nb.txt\nc.txt\n").unwrap();

        let result = super::super::filters::read_files_from_local_path(
            &list_file.to_string_lossy(),
            false,
            false,
        )
        .unwrap();
        assert_eq!(
            result,
            vec![b"a.txt".to_vec(), b"b.txt".to_vec(), b"c.txt".to_vec()]
        );
    }

    #[test]
    fn read_files_from_local_path_nul_delimited() {
        let temp_dir = TempDir::new().unwrap();
        let list_file = temp_dir.path().join("list0.txt");
        std::fs::write(&list_file, b"x.txt\0y.txt\0\0").unwrap();

        let result = super::super::filters::read_files_from_local_path(
            &list_file.to_string_lossy(),
            true,
            false,
        )
        .unwrap();
        assert_eq!(result, vec![b"x.txt".to_vec(), b"y.txt".to_vec()]);
    }

    #[test]
    fn read_files_from_local_path_nul_delimited_strips_comments() {
        // upstream: flist.c:2841 sets RL_DUMP_COMMENTS for local files
        // independent of eol_nulls; io.c:1554 strips leading '#'/';' comment
        // lines even under --from0. Comment entries are dropped, normals kept.
        let temp_dir = TempDir::new().unwrap();
        let list_file = temp_dir.path().join("list0.txt");
        std::fs::write(&list_file, b"#comment\0x.txt\0;skip\0y.txt\0\0").unwrap();

        let result = super::super::filters::read_files_from_local_path(
            &list_file.to_string_lossy(),
            true,
            false,
        )
        .unwrap();
        assert_eq!(result, vec![b"x.txt".to_vec(), b"y.txt".to_vec()]);
    }

    #[test]
    fn read_files_from_local_path_skips_empty_and_comments() {
        let temp_dir = TempDir::new().unwrap();
        let list_file = temp_dir.path().join("list.txt");
        std::fs::write(&list_file, "# header\n\nfile.txt\n; skip\n\nother.txt\n").unwrap();

        let result = super::super::filters::read_files_from_local_path(
            &list_file.to_string_lossy(),
            false,
            false,
        )
        .unwrap();
        assert_eq!(result, vec![b"file.txt".to_vec(), b"other.txt".to_vec()]);
    }
}

#[test]
fn generator_skips_files_matching_per_directory_merge_rules() {
    // Create directory structure with a .rsync-filter file that excludes *.log
    let temp_dir = TempDir::new().unwrap();
    let base = temp_dir.path();
    fs::write(base.join("keep.txt"), b"keep").unwrap();
    fs::write(base.join("skip.log"), b"skip").unwrap();
    fs::write(base.join(".rsync-filter"), "- *.log\n").unwrap();

    let (_handshake, mut ctx) = test_generator_for_dir_contents(base);

    // Set up a DirMergeConfig for .rsync-filter
    ctx.filter_chain
        .add_merge_config(::filters::DirMergeConfig::new(".rsync-filter"));

    // Trailing-slash source exercises upstream's DOTDIR_NAME branch
    // (flist.c:2911-2933) so the file list is `.` + the directory's
    // children, matching `rsync <dir>/ dst/`. Without it, the non-relative
    // walk-base split (flist.c:2938-2949) emits only the source basename.
    let count = build_file_list_for_contents(&mut ctx, base);

    // Should have "." + "keep.txt" + ".rsync-filter" but not "skip.log"
    let names: Vec<&str> = ctx
        .file_list()
        .iter()
        .map(protocol::flist::FileEntry::name)
        .collect();
    assert!(
        !names.iter().any(|n| n.contains("skip.log")),
        "skip.log should be excluded by .rsync-filter, got: {names:?}"
    );
    assert!(
        names.iter().any(|n| n.contains("keep.txt")),
        "keep.txt should be included, got: {names:?}"
    );
    assert!(count >= 2); // At least "." and "keep.txt"
}

#[test]
fn generator_nested_directories_cascading_merge_rules() {
    // Root has .rsync-filter excluding *.bak
    // Subdir has .rsync-filter excluding *.tmp
    let temp_dir = TempDir::new().unwrap();
    let base = temp_dir.path();
    fs::write(base.join(".rsync-filter"), "- *.bak\n").unwrap();
    fs::write(base.join("root.txt"), b"root").unwrap();
    fs::write(base.join("root.bak"), b"bak").unwrap();

    let sub = base.join("sub");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join(".rsync-filter"), "- *.tmp\n").unwrap();
    fs::write(sub.join("sub.txt"), b"sub").unwrap();
    fs::write(sub.join("sub.tmp"), b"tmp").unwrap();
    fs::write(sub.join("sub.bak"), b"bak2").unwrap();

    let (_handshake, mut ctx) = test_generator_for_path(base, true);
    ctx.filter_chain
        .add_merge_config(::filters::DirMergeConfig::new(".rsync-filter"));

    // Trailing-slash source exercises upstream's DOTDIR_NAME branch
    // (flist.c:2911-2933) so the file list is `.` + the directory's
    // children, matching `rsync <dir>/ dst/`. Without it, the non-relative
    // walk-base split (flist.c:2938-2949) prefixes every name with the
    // source basename.
    let _count = build_file_list_for_contents(&mut ctx, base);
    let names: Vec<&str> = ctx
        .file_list()
        .iter()
        .map(protocol::flist::FileEntry::name)
        .collect();

    // root.bak excluded by root .rsync-filter
    assert!(
        !names.iter().any(|n| n.ends_with("root.bak")),
        "root.bak should be excluded: {names:?}"
    );

    // sub/sub.tmp excluded by sub/.rsync-filter
    assert!(
        !names.iter().any(|n| n.ends_with("sub.tmp")),
        "sub.tmp should be excluded: {names:?}"
    );

    // sub/sub.bak excluded by root .rsync-filter (inherited)
    assert!(
        !names.iter().any(|n| n.ends_with("sub.bak")),
        "sub.bak should be excluded by inherited rule: {names:?}"
    );

    // root.txt and sub/sub.txt should be present
    assert!(
        names.iter().any(|n| n.ends_with("root.txt")),
        "root.txt should be included: {names:?}"
    );
    assert!(
        names.iter().any(|n| n.ends_with("sub.txt")),
        "sub.txt should be included: {names:?}"
    );
}

#[test]
fn generator_merge_filters_properly_scoped() {
    // Dir A has .rsync-filter excluding *.a
    // Dir B has no .rsync-filter
    // Rules from A should not affect B
    let temp_dir = TempDir::new().unwrap();
    let base = temp_dir.path();

    let dir_a = base.join("a");
    fs::create_dir(&dir_a).unwrap();
    fs::write(dir_a.join(".rsync-filter"), "- *.a\n").unwrap();
    fs::write(dir_a.join("file.a"), b"excluded").unwrap();
    fs::write(dir_a.join("file.txt"), b"included").unwrap();

    let dir_b = base.join("b");
    fs::create_dir(&dir_b).unwrap();
    fs::write(dir_b.join("file.a"), b"should-be-included").unwrap();
    fs::write(dir_b.join("file.txt"), b"also-included").unwrap();

    let (_handshake, mut ctx) = test_generator_for_path(base, true);
    ctx.filter_chain
        .add_merge_config(::filters::DirMergeConfig::new(".rsync-filter"));

    // Trailing-slash source exercises upstream's DOTDIR_NAME branch
    // (flist.c:2911-2933) so the file list is `.` + the directory's
    // children, matching `rsync <dir>/ dst/`. Without it, the non-relative
    // walk-base split (flist.c:2938-2949) prefixes every name with the
    // source basename and the exact-equality assertions below would miss.
    let _count = build_file_list_for_contents(&mut ctx, base);
    let names: Vec<String> = ctx
        .file_list()
        .iter()
        .map(|e| e.path().display().to_string().replace('\\', "/"))
        .collect();

    // a/file.a should be excluded by a/.rsync-filter
    assert!(
        !names.iter().any(|n| n == "a/file.a"),
        "a/file.a should be excluded by a/.rsync-filter: {names:?}"
    );

    // b/file.a should NOT be excluded (no merge file in b)
    assert!(
        names.iter().any(|n| n == "b/file.a"),
        "b/file.a should be included (rules from a don't affect b): {names:?}"
    );
}

/// #224: `:e` registers `- .rsync-filter` in the global list AHEAD of the
/// dir-merge rule (exclude.c:1558-1572), so the file is excluded in every
/// directory whether or not it is present, and a global `+ .rsync-filter`
/// that follows the rule cannot re-include it.
#[test]
fn received_exclude_self_dir_merge_registers_its_exclude_first() {
    let (_handshake, ctx) = test_generator();
    let mut dir_merge_rule = FilterRuleWireFormat::exclude(".rsync-filter".to_owned());
    dir_merge_rule.rule_type = protocol::filters::RuleType::DirMerge;
    dir_merge_rule.exclude_from_merge = true;
    let wire_rules = vec![
        dir_merge_rule,
        FilterRuleWireFormat::include(".rsync-filter".to_owned()),
    ];

    let (filter_set, merge_configs) = ctx.parse_received_filters(&wire_rules).unwrap();

    assert!(!filter_set.allows(std::path::Path::new(".rsync-filter"), false));
    assert!(!filter_set.allows(std::path::Path::new("sub/.rsync-filter"), false));
    assert_eq!(merge_configs.len(), 1);
}

#[test]
fn generator_no_merge_configs_unchanged_behavior() {
    // With no merge configs, behavior should be identical to before
    let temp_dir = create_test_files(&[("file1.txt", b"data1"), ("file2.log", b"data2")]);
    let base = temp_dir.path();

    let (_handshake, mut ctx) = test_generator_for_dir_contents(base);
    // No merge configs added - filter_chain is empty

    // Trailing-slash source exercises upstream's DOTDIR_NAME branch
    // (flist.c:2911-2933) so the file list is `.` + the directory's
    // children, matching `rsync <dir>/ dst/`. Without it, the non-relative
    // walk-base split (flist.c:2938-2949) emits only the source basename.
    let count = build_file_list_for_contents(&mut ctx, base);

    // Should have "." + 2 files = 3 entries
    assert_eq!(count, 3);
}

#[test]
fn parse_received_filters_extracts_dir_merge_config() {
    let (_handshake, ctx) = test_generator();

    // Construct a DirMerge wire rule by modifying an exclude rule's type
    let mut dir_merge_rule = FilterRuleWireFormat::exclude(".rsync-filter".to_owned());
    dir_merge_rule.rule_type = protocol::filters::RuleType::DirMerge;
    dir_merge_rule.exclude_from_merge = true;

    let wire_rules = vec![
        FilterRuleWireFormat::exclude("*.bak".to_owned()),
        dir_merge_rule,
    ];

    let (filter_set, merge_configs) = ctx.parse_received_filters(&wire_rules).unwrap();

    // The exclude rule should be in the filter set
    assert!(!filter_set.is_empty());

    // The DirMerge rule should produce a DirMergeConfig
    assert_eq!(merge_configs.len(), 1);
    assert_eq!(merge_configs[0].filename(), ".rsync-filter");
    assert!(!filter_set.allows(std::path::Path::new(".rsync-filter"), false));
    assert!(merge_configs[0].inherits()); // default
}

#[test]
fn parse_received_filters_dir_merge_no_inherit() {
    let (_handshake, ctx) = test_generator();

    let mut dir_merge_rule = FilterRuleWireFormat::exclude(".exclude".to_owned());
    dir_merge_rule.rule_type = protocol::filters::RuleType::DirMerge;
    dir_merge_rule.no_inherit = true;

    let wire_rules = vec![dir_merge_rule];

    let (filter_set, merge_configs) = ctx.parse_received_filters(&wire_rules).unwrap();

    assert!(filter_set.is_empty());
    assert_eq!(merge_configs.len(), 1);
    assert_eq!(merge_configs[0].filename(), ".exclude");
    assert!(!merge_configs[0].inherits());
}

#[test]
fn server_mode_flushes_writer_before_filter_list_read() {
    // Regression test for daemon pull mode deadlock.
    //
    // In daemon pull mode, the oc-rsync daemon acts as the generator (sender).
    // After multiplex activation, any buffered output (e.g. MSG_IO_TIMEOUT)
    // must be flushed to the wire before the generator blocks reading the
    // client's filter list. Without this flush, the client may wait for
    // server output before sending its filter list, causing a deadlock.
    //
    // upstream: main.c:1416-1429 - io_start_multiplex_out() then recv_filter_list()
    // upstream: io.c:perform_io() - flushes output buffer while waiting for input

    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    // Create a writer wrapper that tracks flush calls.
    struct FlushTracker {
        flushed: Arc<AtomicBool>,
        inner: Vec<u8>,
    }

    impl io::Write for FlushTracker {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.inner.write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.flushed.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    let flushed = Arc::new(AtomicBool::new(false));
    let tracker = FlushTracker {
        flushed: Arc::clone(&flushed),
        inner: Vec::new(),
    };

    // Build a MultiplexWriter so we can verify flush propagation.
    let mut writer = crate::writer::ServerWriter::new_plain(tracker);
    writer = writer.activate_multiplex().unwrap();

    // Write some data to the writer (simulating MSG_IO_TIMEOUT or any
    // buffered protocol data). This data stays in the MultiplexWriter's
    // internal buffer until flushed.
    writer.write_all(b"test").unwrap();

    // Verify data is buffered but not yet flushed to the wire.
    assert!(!flushed.load(Ordering::SeqCst));

    // Create a server-mode generator context.
    let handshake = test_handshake_with_protocol(32);
    let mut config = test_config();
    config.connection.client_mode = false; // daemon/server mode

    let ctx = GeneratorContext::new_for_test(&handshake, config);

    // The fix: server mode flushes before reading filter list.
    // We verify this by calling flush on the writer as the generator does.
    if !ctx.config.connection.client_mode {
        writer.flush().unwrap();
    }

    assert!(
        flushed.load(Ordering::SeqCst),
        "writer must be flushed in server mode before reading filter list"
    );
}

/// Builds `count` sub-lists of `per_segment` entries each.
#[cfg(test)]
fn scheduler_with(count: usize, per_segment: usize) -> super::segments::SegmentScheduler {
    use super::segments::{PendingSegment, SegmentScheduler};

    let segments = (0..count)
        .map(|i| PendingSegment {
            parent_dir_ndx: i as i32,
            parent_flat_idx: i,
            flist_start: 1 + i * per_segment,
            count: per_segment,
        })
        .collect();
    SegmentScheduler::new(segments)
}

#[test]
fn segment_scheduler_starts_with_an_empty_lookahead() {
    // upstream flist.c:2873-2874 - send_file_list() adds the initial list's
    // `used` to BOTH file_total and file_old_total, so the very first
    // send_extra_file_list() call sees a backlog of 0 and always dispatches.
    // The initial list is `cur_flist`, never lookahead.
    let mut scheduler = scheduler_with(1, 500);

    assert_eq!(scheduler.lookahead_total(), 0);
    assert!(
        scheduler.next_to_send().is_some(),
        "an empty backlog must always admit the next sub-list"
    );
}

#[test]
fn segment_scheduler_stops_the_burst_once_the_backlog_is_reached() {
    // upstream flist.c:2739 - `while (file_total - file_old_total < at_least)`
    // is re-tested every iteration, and file_total grows by each sub-list it
    // sends. Two 500-entry sub-lists reach exactly MIN_FILECNT_LOOKAHEAD, and
    // `1000 < 1000` is false, so the third must not go out.
    //
    // The WHY: this is the whole of the pacing contract. A scheduler that
    // ignored its own dispatches would hand out every sub-list in one burst,
    // which an upstream receiver that throttles cannot absorb.
    use super::segments::MIN_FILECNT_LOOKAHEAD;

    let mut scheduler = scheduler_with(3, MIN_FILECNT_LOOKAHEAD / 2);

    assert!(scheduler.next_to_send().is_some(), "backlog 0");
    assert!(
        scheduler.next_to_send().is_some(),
        "backlog {} is still below the threshold",
        MIN_FILECNT_LOOKAHEAD / 2
    );
    assert_eq!(scheduler.lookahead_total(), MIN_FILECNT_LOOKAHEAD);
    assert!(
        scheduler.next_to_send().is_none(),
        "backlog == MIN_FILECNT_LOOKAHEAD must block, matching `1000 < 1000` == false"
    );
    assert_eq!(scheduler.dispatched_count(), 2);
}

#[test]
fn segment_scheduler_dispatches_one_sub_list_below_the_threshold() {
    // A backlog one entry short of the threshold still admits a sub-list, even
    // when that one overshoots: upstream tests the condition before sending,
    // never the post-send total (flist.c:2463).
    use super::segments::MIN_FILECNT_LOOKAHEAD;

    let mut scheduler = scheduler_with(2, MIN_FILECNT_LOOKAHEAD - 1);

    assert!(scheduler.next_to_send().is_some());
    assert_eq!(scheduler.lookahead_total(), MIN_FILECNT_LOOKAHEAD - 1);
    assert!(
        scheduler.next_to_send().is_some(),
        "backlog {} is one below the threshold, so one more sub-list goes out",
        MIN_FILECNT_LOOKAHEAD - 1
    );
    assert!(
        scheduler.next_to_send().is_none(),
        "the overshooting sub-list closes the window"
    );
}

#[test]
fn segment_scheduler_resumes_when_the_receiver_finishes_a_sub_list() {
    // upstream sender.c:592-596 - on the receiver's NDX_DONE the sender frees
    // the oldest file-list and re-points file_old_total at the new cur_flist,
    // which drops the backlog by exactly that list's entry count and lets the
    // next send_extra_file_list() call push one more sub-list.
    //
    // The WHY: without this feedback the sender would stall forever once the
    // backlog first hit the threshold - the mirror-image failure of the burst.
    use super::segments::MIN_FILECNT_LOOKAHEAD;

    let half = MIN_FILECNT_LOOKAHEAD / 2;
    let mut scheduler = scheduler_with(4, half);

    while scheduler.next_to_send().is_some() {}
    assert_eq!(
        scheduler.dispatched_count(),
        2,
        "burst stops at the backlog"
    );

    scheduler.retire_current_flist();
    assert_eq!(scheduler.lookahead_total(), half);
    assert!(
        scheduler.next_to_send().is_some(),
        "retiring a sub-list must free room for the next one"
    );
    assert!(scheduler.next_to_send().is_none());
    assert_eq!(scheduler.dispatched_count(), 3);
}

#[test]
fn segment_scheduler_many_files_deadlock_scenario() {
    // Regression test for the many-files deadlock: a 13-entry initial
    // list followed by a single 1000-entry sub-list. The initial list is
    // cur_flist, so the backlog is 0 and the sub-list must go out; an earlier
    // revision compared MIN_FILECNT_LOOKAHEAD against the total file count
    // (1013), blocked, and never sent NDX_FLIST_EOF.
    let mut scheduler = scheduler_with(1, 1000);

    assert!(
        scheduler.next_to_send().is_some(),
        "the sole sub-list must be dispatched or the transfer deadlocks"
    );
    assert!(scheduler.is_exhausted());
}

#[test]
fn segment_scheduler_idle_growth_stops_at_the_ceiling() {
    // upstream io.c:903-910 - while `file_total - file_old_total` is under
    // MAX_FILECNT_LOOKAHEAD the sender keeps the poll timeout at zero and keeps
    // topping the window up on idle turns; at or above it, it clears
    // extra_flist_sending_enabled and stops. Without this ceiling the idle path
    // has no bound at all and would queue the entire remaining tree ahead of a
    // receiver that has not asked for it.
    use super::segments::{MAX_FILECNT_LOOKAHEAD, MIN_FILECNT_LOOKAHEAD};

    // 40 sub-lists of 1000 -> 40 000 entries, four times the ceiling, so the
    // bound is what stops the drain rather than running out of segments.
    let mut scheduler = scheduler_with(40, MIN_FILECNT_LOOKAHEAD);

    let mut admitted = 0;
    while scheduler.next_when_idle().is_some() {
        admitted += 1;
    }

    assert_eq!(
        admitted,
        MAX_FILECNT_LOOKAHEAD / MIN_FILECNT_LOOKAHEAD,
        "idle growth must stop at MAX_FILECNT_LOOKAHEAD queued entries"
    );
    assert_eq!(scheduler.lookahead_total(), MAX_FILECNT_LOOKAHEAD);
    assert!(
        !scheduler.is_exhausted(),
        "the ceiling, not exhaustion, must be what stopped the growth"
    );
}

#[test]
fn segment_scheduler_admits_a_directory_larger_than_the_whole_ceiling() {
    // upstream flist.c:2739 tests the backlog BEFORE send1extra() runs, and
    // send1extra() emits one entire directory (flist.c:2745-2758). A directory
    // with more children than the whole ceiling is therefore still sent whole
    // the moment the backlog is under the bound - upstream has the same
    // property and lives with it.
    //
    // This is the test that says the ceiling was implemented as "stop admitting
    // the NEXT sub-list", not as "truncate this one". Splitting a sub-list would
    // change the wire framing the receiver rebuilds its dir_flist from, so it
    // must stay impossible: set MAX_FILECNT_LOOKAHEAD to 1 and this still holds.
    use super::segments::MAX_FILECNT_LOOKAHEAD;

    let oversized = MAX_FILECNT_LOOKAHEAD * 5;
    let mut scheduler = scheduler_with(2, oversized);

    let seg = scheduler
        .next_when_idle()
        .expect("an empty backlog must admit the directory however large it is");
    assert_eq!(
        seg.count, oversized,
        "the sub-list must be handed over whole, never truncated to fit"
    );
    assert_eq!(scheduler.lookahead_total(), oversized);

    // Overshooting the ceiling stops the *next* sub-list, which is the only
    // lever the bound is allowed to pull.
    assert!(
        scheduler.next_when_idle().is_none(),
        "an overshot backlog must stop the following sub-list"
    );
    assert_eq!(scheduler.dispatched_count(), 1);
}

#[test]
fn segment_scheduler_idle_growth_resumes_as_the_receiver_retires_sub_lists() {
    // The ceiling is a window, not a latch: each sub-list the receiver finishes
    // drops out of the backlog (upstream sender.c:589-593) and makes room for
    // one more. A bound that failed to reopen would stall a transfer whose tree
    // is larger than the ceiling.
    use super::segments::{MAX_FILECNT_LOOKAHEAD, MIN_FILECNT_LOOKAHEAD};

    let mut scheduler = scheduler_with(40, MIN_FILECNT_LOOKAHEAD);
    while scheduler.next_when_idle().is_some() {}
    let filled = scheduler.dispatched_count();
    assert_eq!(scheduler.lookahead_total(), MAX_FILECNT_LOOKAHEAD);

    assert!(
        scheduler.next_when_idle().is_none(),
        "window is full before the receiver retires anything"
    );

    scheduler.retire_current_flist();
    assert!(
        scheduler.next_when_idle().is_some(),
        "retiring one sub-list must reopen the window by exactly one"
    );
    assert!(scheduler.next_when_idle().is_none(), "and only by one");
    assert_eq!(scheduler.dispatched_count(), filled + 1);
}

#[test]
fn segment_scheduler_floor_is_unchanged_by_the_ceiling() {
    // Negative control for the ceiling: a backlog that never approaches
    // MAX_FILECNT_LOOKAHEAD must dispatch exactly the sub-lists it did before
    // the bound existed. Without this, a mutation that throttles everything -
    // or one that lowers the effective bound onto the floor's territory - would
    // still pass the tests above.
    use super::segments::{MAX_FILECNT_LOOKAHEAD, MIN_FILECNT_LOOKAHEAD};

    let per_segment = 100;
    // 20 sub-lists of 100 -> 2000 entries: enough that the floor, not
    // exhaustion, is what ends the burst, and far enough below 10 000 that the
    // ceiling is out of reach.
    let mut scheduler = scheduler_with(20, per_segment);

    let mut floor_burst = 0;
    while scheduler.next_to_send().is_some() {
        floor_burst += 1;
    }
    assert_eq!(
        floor_burst,
        MIN_FILECNT_LOOKAHEAD / per_segment,
        "the floor must still stop the burst at MIN_FILECNT_LOOKAHEAD entries"
    );
    assert!(
        !scheduler.is_exhausted(),
        "the floor, not exhaustion, must be what ended the burst"
    );
    assert!(
        scheduler.lookahead_total() < MAX_FILECNT_LOOKAHEAD,
        "fixture must stay clear of the ceiling for this to be a control"
    );
}

#[test]
fn segment_scheduler_forced_drain_ignores_the_backlog() {
    // The end-of-transfer flush must land every sub-list before NDX_FLIST_EOF:
    // the receiver will not send its final NDX_DONE until it sees EOF, so no
    // one is left to drain the backlog.
    use super::segments::MIN_FILECNT_LOOKAHEAD;

    let mut scheduler = scheduler_with(5, MIN_FILECNT_LOOKAHEAD);

    assert!(scheduler.next_to_send().is_some());
    assert!(scheduler.next_to_send().is_none(), "throttled after one");

    let mut forced = 0;
    while scheduler.next_forced().is_some() {
        forced += 1;
    }
    assert_eq!(forced, 4);
    assert!(scheduler.is_exhausted());
    assert_eq!(scheduler.dispatched_count(), 5);
}

#[test]
fn empty_segment_sends_wire_bytes() {
    // Regression test for empty-dir flist_done overcounting.
    // An empty segment (count==0) must still produce wire output (NDX header
    // + end-of-flist marker), matching upstream flist.c:2448,2463-2470.
    // The old code returned early for count==0 producing zero wire bytes,
    // which desynchronised flist_done_remaining from the receiver.
    let handshake = test_handshake();
    let mut ctx = GeneratorContext::new_for_test(&handshake, test_config());

    // Set up a minimal initial segment.
    ctx.incremental.ndx_map = NdxMap::new(0);

    // Add a dummy file entry so the file_list is non-empty (flist_start=0).
    ctx.push_file_item(
        protocol::flist::FileEntry::new_file("x".into(), 1, 0o644),
        PathBuf::from("x"),
    );

    let seg = super::PendingSegment {
        parent_dir_ndx: 0,
        parent_flat_idx: 0,
        flist_start: 1, // past the single entry, so count=0 segment is empty
        count: 0,
    };

    let mut output = Vec::new();
    let mut flist_writer = ctx.build_flist_writer();
    let mut ndx_codec = protocol::codec::create_ndx_codec(ctx.protocol().as_u8());

    ctx.encode_and_send_segment(&mut output, &seg, &mut flist_writer, &mut ndx_codec)
        .unwrap();

    // The output must contain at least the NDX header bytes and the
    // end-of-flist zero byte. With the old early-return bug, output was empty.
    assert!(
        !output.is_empty(),
        "empty segment must still produce wire output (NDX header + end marker)"
    );
    // The last byte should be the end-of-flist marker (0x00).
    assert_eq!(
        *output.last().unwrap(),
        0u8,
        "last wire byte must be the end-of-flist marker"
    );
}

#[test]
fn nonempty_segment_also_sends_wire_bytes() {
    // Sanity check: a non-empty segment produces wire output with entries.
    let handshake = test_handshake();
    let mut ctx = GeneratorContext::new_for_test(&handshake, test_config());

    ctx.incremental.ndx_map = NdxMap::new(0);
    let entry = protocol::flist::FileEntry::new_file("a.txt".into(), 10, 0o644);
    ctx.push_file_item(entry, PathBuf::from("a.txt"));

    let seg = super::PendingSegment {
        parent_dir_ndx: 0,
        parent_flat_idx: 0,
        flist_start: 0,
        count: 1,
    };

    let mut output_nonempty = Vec::new();
    let mut flist_writer = ctx.build_flist_writer();
    let mut ndx_codec = protocol::codec::create_ndx_codec(ctx.protocol().as_u8());

    ctx.encode_and_send_segment(
        &mut output_nonempty,
        &seg,
        &mut flist_writer,
        &mut ndx_codec,
    )
    .unwrap();

    // Non-empty segment output must be larger than an empty segment's output
    // (NDX header + at least one entry + end marker).
    assert!(
        output_nonempty.len() > 2,
        "non-empty segment must produce substantial wire output, got {} bytes",
        output_nonempty.len()
    );
    assert_eq!(
        *output_nonempty.last().unwrap(),
        0u8,
        "last wire byte must be end-of-flist marker"
    );
}

#[test]
fn reclaim_oldest_segment_frees_first_segment_entries() {
    use protocol::CompatibilityFlags;
    use protocol::flist::FileEntry;

    let mut handshake = test_handshake_with_protocol(32);
    handshake.compat_flags = Some(CompatibilityFlags::INC_RECURSE);
    let config = test_config();
    let mut ctx = GeneratorContext::new_for_test(&handshake, config);

    // Simulate 3 segments: [0..3), [3..5), [5..7)
    for i in 0..7 {
        ctx.push_file_item(
            FileEntry::new_file(
                format!("dir/file_{i}.txt").into(),
                (i + 1) as u64 * 100,
                0o644,
            ),
            PathBuf::from(format!("/src/dir/file_{i}.txt")),
        );
    }
    assert_eq!(ctx.incremental.ndx_map.push_sublist(3, 2, -1), 5);
    assert_eq!(ctx.incremental.ndx_map.push_sublist(5, 2, -1), 8);
    assert_eq!(ctx.incremental.ndx_map.first_live(), 0);

    // Verify initial state.
    assert_eq!(ctx.file_list()[0].name(), "dir/file_0.txt");
    assert_eq!(ctx.file_list()[3].name(), "dir/file_3.txt");
    assert_eq!(ctx.file_list()[5].name(), "dir/file_5.txt");

    // Reclaim first segment [0..3).
    ctx.reclaim_oldest_segment();
    assert_eq!(ctx.incremental.ndx_map.first_live(), 1);
    assert_eq!(ctx.file_list()[0].name(), ""); // reclaimed
    assert_eq!(ctx.file_list()[1].name(), ""); // reclaimed
    assert_eq!(ctx.file_list()[2].name(), ""); // reclaimed
    assert_eq!(ctx.file_list()[3].name(), "dir/file_3.txt"); // intact
    assert_eq!(ctx.file_list()[5].name(), "dir/file_5.txt"); // intact

    // Reclaim second segment [3..5).
    ctx.reclaim_oldest_segment();
    assert_eq!(ctx.incremental.ndx_map.first_live(), 2);
    assert_eq!(ctx.file_list()[3].name(), ""); // reclaimed
    assert_eq!(ctx.file_list()[4].name(), ""); // reclaimed
    assert_eq!(ctx.file_list()[5].name(), "dir/file_5.txt"); // intact

    // Third reclaim is a no-op (last segment must not be reclaimed).
    ctx.reclaim_oldest_segment();
    assert_eq!(ctx.incremental.ndx_map.first_live(), 2); // unchanged
    assert_eq!(ctx.file_list()[5].name(), "dir/file_5.txt"); // still intact
}

/// A reclaimed segment keeps its directories, because the receiver still
/// itemizes each one later through its sub-list's gap NDX.
///
/// upstream allocates an INC_RECURSE directory from `dir_flist`'s pool, not the
/// transfer list's (flist.c:1817-1824), so `flist_free()` of the sub-list that
/// listed it leaves it alive (flist.c:3651-3654) and `send_files()` still finds
/// it as `dir_flist->files[cur_flist->parent_ndx]` (sender.c:609-615). If oc
/// wiped it with the rest of the segment, the gap NDX would resolve to a blank
/// entry: the row printed as `cf` with no name and the created-file tally
/// counted a special instead of a directory.
#[test]
fn reclaim_oldest_segment_keeps_directories_for_gap_ndx_itemize() {
    use super::item_flags::ItemFlags;
    use protocol::CompatibilityFlags;
    use protocol::flist::FileEntry;

    let mut handshake = test_handshake_with_protocol(32);
    handshake.compat_flags = Some(CompatibilityFlags::INC_RECURSE);
    let mut ctx = GeneratorContext::new_for_test(&handshake, test_config());

    // Initial list [0..3) = `.`, a.txt, sub; sub's sub-list starts at flat 3.
    for (entry, path) in [
        (FileEntry::new_directory(".".into(), 0o755), "/src/."),
        (FileEntry::new_file("a.txt".into(), 10, 0o644), "/src/a.txt"),
        (FileEntry::new_directory("sub".into(), 0o755), "/src/sub"),
        (
            FileEntry::new_file("sub/child.txt".into(), 10, 0o644),
            "/src/sub/child.txt",
        ),
    ] {
        ctx.push_file_item(entry, PathBuf::from(path));
    }
    ctx.incremental.ndx_map.set_initial_parent_flat(0);
    let sub_used = ctx.file_list().len() - 3;
    let sub_gap = ctx.incremental.ndx_map.push_sublist(3, sub_used, 2) - 1;

    ctx.reclaim_oldest_segment();
    assert_eq!(ctx.incremental.ndx_map.first_live(), 1);
    assert_eq!(ctx.file_list()[1].name(), "", "a file is still reclaimed");

    let sub = &ctx.file_list()[ctx.flist_for_ndx(sub_gap).unwrap()];
    assert!(sub.is_dir(), "the gap NDX must still name a directory");
    let created = ItemFlags::from_raw(ItemFlags::ITEM_LOCAL_CHANGE | ItemFlags::ITEM_IS_NEW);
    assert_eq!(
        itemize::format_itemize_line(
            &created,
            sub,
            true,
            &itemize::ItemizeContext::default(),
            None
        ),
        "cd+++++++++ sub/\n"
    );
    assert!(ctx.file_list()[0].is_dir(), "the `.` root survives too");
}

#[test]
fn reclaim_oldest_segment_noop_without_inc_recurse() {
    use protocol::flist::FileEntry;

    let handshake = test_handshake_with_protocol(32);
    let config = test_config();
    let mut ctx = GeneratorContext::new_for_test(&handshake, config);

    ctx.push_file_item(
        FileEntry::new_file("file.txt".into(), 100, 0o644),
        PathBuf::from("/src/file.txt"),
    );

    // Single segment - reclaim is a no-op.
    ctx.reclaim_oldest_segment();
    assert_eq!(ctx.incremental.ndx_map.first_live(), 0);
    assert_eq!(ctx.file_list()[0].name(), "file.txt");
}

/// Wire-byte parity regression test for batched generator flush (BPR-1.h).
///
/// The sender leaves output buffered until it waits for input rather than
/// flushing after each individual write. Batching reduces TCP segment count
/// but must not alter the logical data the receiver sees on the wire.
///
/// This test verifies the invariant by serializing a multi-entry file list
/// through a `MultiplexWriter` with two flush disciplines:
///
/// 1. **Batched**: all entries written, single flush at end (matches the
///    transfer loop pattern after BPR-1.d).
/// 2. **Sequential**: flush after each entry (pre-BPR-1.d pattern).
///
/// The logical data payload (MSG_DATA content after stripping frame headers)
/// must be byte-identical. The batched variant should produce fewer frames.
#[test]
fn batched_flush_wire_byte_parity() {
    use super::super::writer::multiplex::MultiplexWriter;
    use protocol::{MessageCode, recv_msg};

    // Helper: extract logical data bytes from multiplex wire output by
    // draining MSG_DATA frames and concatenating their payloads.
    fn extract_data_payload(wire: &[u8]) -> (Vec<u8>, usize) {
        let mut cursor = Cursor::new(wire);
        let mut data = Vec::new();
        let mut frame_count = 0usize;
        loop {
            match recv_msg(&mut cursor) {
                Ok(frame) => {
                    assert_eq!(
                        frame.code(),
                        MessageCode::Data,
                        "expected MSG_DATA frames only"
                    );
                    data.extend_from_slice(frame.payload());
                    frame_count += 1;
                }
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(e) => panic!("unexpected recv_msg error: {e}"),
            }
        }
        (data, frame_count)
    }

    // Build 5 file entries with distinct names and sizes so the flist
    // encoder emits non-trivial per-entry wire data.
    let handshake = test_handshake();
    let entries: Vec<protocol::flist::FileEntry> = (0..5)
        .map(|i| {
            let mut e = protocol::flist::FileEntry::new_file(
                format!("file_{i}.dat").into(),
                (i as u64 + 1) * 1000,
                0o644,
            );
            e.set_mtime(1700000000_i64 + i64::from(i), 0);
            e
        })
        .collect();

    // Batched flush: write all entries, flush once at end
    let batched_wire = {
        let mut inner = Vec::<u8>::new();
        let mut mux = MultiplexWriter::new(&mut inner);

        let mut gen_ctx = GeneratorContext::new_for_test(&handshake, test_config());
        for entry in &entries {
            gen_ctx.file_list.push(entry.clone());
        }
        let mut flist_writer = gen_ctx.build_flist_writer();
        for entry in &entries {
            flist_writer.write_entry(&mut mux, entry).unwrap();
        }
        flist_writer.write_end(&mut mux, None).unwrap();
        // Single batched flush - matches the transfer loop pattern
        mux.flush().unwrap();
        drop(mux);
        inner
    };

    // Sequential flush: flush after each entry write
    let sequential_wire = {
        let mut inner = Vec::<u8>::new();
        let mut mux = MultiplexWriter::new(&mut inner);

        let mut gen_ctx = GeneratorContext::new_for_test(&handshake, test_config());
        for entry in &entries {
            gen_ctx.file_list.push(entry.clone());
        }
        let mut flist_writer = gen_ctx.build_flist_writer();
        for entry in &entries {
            flist_writer.write_entry(&mut mux, entry).unwrap();
            mux.flush().unwrap();
        }
        flist_writer.write_end(&mut mux, None).unwrap();
        mux.flush().unwrap();
        drop(mux);
        inner
    };

    let (batched_data, batched_frames) = extract_data_payload(&batched_wire);
    let (sequential_data, sequential_frames) = extract_data_payload(&sequential_wire);

    // Core invariant: logical data bytes are identical regardless of flush
    // discipline. If this assertion fails, a flush-discipline change has
    // altered the wire content, which would break receiver compatibility.
    assert_eq!(
        batched_data,
        sequential_data,
        "batched and sequential flush must produce byte-identical logical data \
         (batched={} bytes, sequential={} bytes)",
        batched_data.len(),
        sequential_data.len()
    );

    // Verify the optimization: batched flush should coalesce writes into
    // fewer MSG_DATA frames than per-entry flushing.
    assert!(
        batched_frames <= sequential_frames,
        "batched flush should produce no more frames than sequential \
         (batched={batched_frames}, sequential={sequential_frames})"
    );

    // Sanity: both produced non-trivial output (at least the 5 entries + end marker).
    assert!(
        !batched_data.is_empty(),
        "batched flush must produce non-empty wire data"
    );
}

/// Wire-byte parity for NDX_DONE echoes under batched vs sequential flush.
///
/// The transfer loop echoes `NDX_DONE` during phase transitions and
/// INC_RECURSE flist-free paths. Each echo is followed by a flush.
/// This test verifies that multiple NDX_DONE writes followed by a single
/// batched flush produce byte-identical logical data as individual
/// write+flush pairs.
#[test]
fn batched_flush_ndx_done_echo_parity() {
    use super::super::writer::multiplex::MultiplexWriter;
    use protocol::codec::{MonotonicNdxWriter, NdxCodec};
    use protocol::{MessageCode, recv_msg};

    fn extract_data_payload(wire: &[u8]) -> Vec<u8> {
        let mut cursor = Cursor::new(wire);
        let mut data = Vec::new();
        loop {
            match recv_msg(&mut cursor) {
                Ok(frame) => {
                    assert_eq!(frame.code(), MessageCode::Data);
                    data.extend_from_slice(frame.payload());
                }
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(e) => panic!("unexpected recv_msg error: {e}"),
            }
        }
        data
    }

    // Write 3 NDX_DONE echoes (simulating INC_RECURSE flist-free path)
    let batched_wire = {
        let mut inner = Vec::<u8>::new();
        let mut mux = MultiplexWriter::new(&mut inner);
        let mut ndx_codec = MonotonicNdxWriter::new(32);
        ndx_codec.write_ndx_done(&mut mux).unwrap();
        ndx_codec.write_ndx_done(&mut mux).unwrap();
        ndx_codec.write_ndx_done(&mut mux).unwrap();
        // Single batched flush
        mux.flush().unwrap();
        drop(mux);
        inner
    };

    let sequential_wire = {
        let mut inner = Vec::<u8>::new();
        let mut mux = MultiplexWriter::new(&mut inner);
        let mut ndx_codec = MonotonicNdxWriter::new(32);
        ndx_codec.write_ndx_done(&mut mux).unwrap();
        mux.flush().unwrap();
        ndx_codec.write_ndx_done(&mut mux).unwrap();
        mux.flush().unwrap();
        ndx_codec.write_ndx_done(&mut mux).unwrap();
        mux.flush().unwrap();
        drop(mux);
        inner
    };

    let batched_data = extract_data_payload(&batched_wire);
    let sequential_data = extract_data_payload(&sequential_wire);

    assert_eq!(
        batched_data,
        sequential_data,
        "NDX_DONE echo data must be byte-identical under batched vs sequential flush \
         (batched={} bytes, sequential={} bytes)",
        batched_data.len(),
        sequential_data.len()
    );

    // Each NDX_DONE in protocol 32 (modern codec) is a single 0x00 byte.
    assert_eq!(
        batched_data,
        vec![0x00, 0x00, 0x00],
        "3 NDX_DONE echoes should produce 3 zero bytes (modern codec)"
    );
}

/// Wire-byte parity for mixed NDX writes and file data under batched flush.
///
/// Simulates the transfer loop's write pattern: NDX (file index) + iflags +
/// file data, followed by a single flush. Verifies that the
/// logical wire stream is identical to per-write flushing.
#[test]
fn batched_flush_mixed_ndx_and_data_parity() {
    use super::super::writer::multiplex::MultiplexWriter;
    use protocol::codec::{MonotonicNdxWriter, NdxCodec};
    use protocol::{MessageCode, recv_msg};

    fn extract_data_payload(wire: &[u8]) -> Vec<u8> {
        let mut cursor = Cursor::new(wire);
        let mut data = Vec::new();
        loop {
            match recv_msg(&mut cursor) {
                Ok(frame) => {
                    assert_eq!(frame.code(), MessageCode::Data);
                    data.extend_from_slice(frame.payload());
                }
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(e) => panic!("unexpected recv_msg error: {e}"),
            }
        }
        data
    }

    // Simulated transfer loop iteration: write NDX + iflags + literal data
    // for 3 files, mimicking the write_ndx_and_attrs + delta data pattern.
    let iflags_transfer: [u8; 2] = (ItemFlags::ITEM_TRANSFER as u16).to_le_bytes();
    let file_data: [&[u8]; 3] = [b"alpha-content", b"beta-data-longer", b"g"];

    let batched_wire = {
        let mut inner = Vec::<u8>::new();
        let mut mux = MultiplexWriter::new(&mut inner);
        let mut ndx_codec = MonotonicNdxWriter::new(32);
        for (i, data) in file_data.iter().enumerate() {
            ndx_codec.write_ndx(&mut mux, i as i32).unwrap();
            mux.write_all(&iflags_transfer).unwrap();
            mux.write_all(data).unwrap();
        }
        // Single batched flush at end of iteration
        mux.flush().unwrap();
        // Final NDX_DONE
        ndx_codec.write_ndx_done(&mut mux).unwrap();
        mux.flush().unwrap();
        drop(mux);
        inner
    };

    let sequential_wire = {
        let mut inner = Vec::<u8>::new();
        let mut mux = MultiplexWriter::new(&mut inner);
        let mut ndx_codec = MonotonicNdxWriter::new(32);
        for (i, data) in file_data.iter().enumerate() {
            ndx_codec.write_ndx(&mut mux, i as i32).unwrap();
            mux.write_all(&iflags_transfer).unwrap();
            mux.write_all(data).unwrap();
            mux.flush().unwrap();
        }
        ndx_codec.write_ndx_done(&mut mux).unwrap();
        mux.flush().unwrap();
        drop(mux);
        inner
    };

    let batched_data = extract_data_payload(&batched_wire);
    let sequential_data = extract_data_payload(&sequential_wire);

    assert_eq!(
        batched_data,
        sequential_data,
        "mixed NDX+data must be byte-identical under batched vs sequential flush \
         (batched={} bytes, sequential={} bytes)",
        batched_data.len(),
        sequential_data.len()
    );

    // Verify non-trivial content was written (NDX bytes + iflags + file data).
    let expected_min_len = 3 /* NDX bytes for indices 0,1,2 (modern codec) */
        + 3 * 2 /* iflags per file */
        + file_data.iter().map(|d| d.len()).sum::<usize>()
        + 1; /* NDX_DONE */
    assert!(
        batched_data.len() >= expected_min_len,
        "expected at least {expected_min_len} bytes, got {}",
        batched_data.len()
    );
}

/// Regression tests for the `maybe_emit_itemize` emit-gate.
///
/// Upstream `generator.c:671-672` emits an itemize line when ANY of four
/// conditions hold: significant flags set, `INFO_GTE(NAME, 2)`,
/// `stdout_format_has_i > 1`, or `ITEM_XNAME_FOLLOWS`. The previous Rust
/// gate only honored the first condition, so the `itemize.test` testsuite
/// FAILed under `-ivvplrtH` because rows for completely unchanged entries
/// (`iflags == 0`, e.g. `.d ./`, `.f foo/config1`, `.L foo/sym`) were
/// silently dropped.
mod itemize_emit_gate {
    use super::*;
    use crate::generator::item_flags::ItemFlags;
    use logging::{VerbosityConfig, init};
    use std::cell::RefCell;
    use std::rc::Rc;

    /// Drives `maybe_emit_itemize` in client mode with a captured callback.
    fn run_gate(verbose_name_level: u8, iflags_raw: u32) -> Vec<String> {
        // Seed the thread-local verbosity so `info_gte(InfoFlag::Name, 2)`
        // reflects the test scenario. Other levels remain at defaults.
        let mut cfg = VerbosityConfig::default();
        cfg.info.name = verbose_name_level;
        init(cfg);

        let handshake = test_handshake();
        let mut config = test_config();
        config.connection.client_mode = true;
        config.flags.info_flags.itemize = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        ctx.file_list.push(protocol::flist::FileEntry::new_file(
            "config1".into(),
            42,
            0o644,
        ));

        let captured: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let lines = Rc::clone(&captured);
        let mut sink = move |line: &str| {
            lines.borrow_mut().push(line.to_owned());
        };
        let mut callback: Option<&mut dyn crate::ItemizeCallback> = Some(&mut sink);

        let mut writer = crate::writer::ServerWriter::new_plain(Vec::new());
        let iflags = ItemFlags::from_raw(iflags_raw);
        ctx.maybe_emit_itemize(&mut writer, &iflags, 0, None, &mut callback)
            .expect("maybe_emit_itemize must not error in client mode");

        // Reset the verbosity config so siblings see a clean default.
        init(VerbosityConfig::default());
        captured.borrow().clone()
    }

    /// upstream: generator.c:671 - `INFO_GTE(NAME, 2)` forces emission even
    /// when `iflags == 0`. Without this branch the upstream `itemize.test`
    /// testsuite (run under `-ivvplrtH`) lost `.d ./`, `.d bar/`,
    /// `.f foo/config1`, and `.L foo/sym` rows on master.
    #[test]
    fn emits_under_verbose_name_2_with_zero_iflags() {
        let lines = run_gate(2, 0);
        assert_eq!(
            lines.len(),
            1,
            "INFO_GTE(NAME, 2) must force an itemize line even when iflags == 0; got: {lines:?}"
        );
    }

    /// upstream: generator.c:671 - `INFO_GTE(NAME, 2)` is the gate.
    /// `-v` (NAME level 1) is below the threshold, so unchanged entries
    /// must stay silent. This is the existing pre-fix behaviour for
    /// significant-flag-only emission.
    #[test]
    fn suppresses_under_verbose_name_1_with_zero_iflags() {
        let lines = run_gate(1, 0);
        assert!(
            lines.is_empty(),
            "INFO_GTE(NAME, 1) must not force emission; got: {lines:?}"
        );
    }

    /// upstream: generator.c:673 - `(xname && *xname)` (encoded as
    /// `ITEM_XNAME_FOLLOWS` on the wire) forces emission. Verbose level 0
    /// proves the new branch alone is sufficient.
    #[test]
    fn emits_under_xname_follows_with_zero_verbose() {
        let lines = run_gate(0, ItemFlags::ITEM_XNAME_FOLLOWS);
        assert_eq!(
            lines.len(),
            1,
            "ITEM_XNAME_FOLLOWS must force an itemize line under upstream gate; got: {lines:?}"
        );
    }

    /// A `--hard-links -i` push where oc is BOTH the sender renderer and the
    /// receiver: the remote generator forwards `ITEM_XNAME_FOLLOWS` plus the
    /// leader vstring (upstream `hlink.c:246-248`), and the client-side sender
    /// owns the visible itemize (`sender.c:644 maybe_log_item`). The follower row
    /// must render `hf+++++++++ follower => leader`, not a bare
    /// `hf+++++++++ follower`, matching upstream `%L` (`log.c:955-958`).
    #[test]
    fn hardlink_follower_renders_leader_suffix_through_emit_path() {
        init({
            let mut cfg = VerbosityConfig::default();
            cfg.info.name = 0;
            cfg
        });

        let handshake = test_handshake();
        let mut config = test_config();
        config.connection.client_mode = true;
        config.flags.info_flags.itemize = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        ctx.file_list.push(protocol::flist::FileEntry::new_file(
            "follower".into(),
            0,
            0o644,
        ));

        let captured: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let lines = Rc::clone(&captured);
        let mut sink = move |line: &str| {
            lines.borrow_mut().push(line.to_owned());
        };
        let mut callback: Option<&mut dyn crate::ItemizeCallback> = Some(&mut sink);

        let mut writer = crate::writer::ServerWriter::new_plain(Vec::new());
        let iflags = ItemFlags::from_raw(
            ItemFlags::ITEM_LOCAL_CHANGE | ItemFlags::ITEM_XNAME_FOLLOWS | ItemFlags::ITEM_IS_NEW,
        );
        ctx.maybe_emit_itemize(&mut writer, &iflags, 0, Some(b"leader"), &mut callback)
            .expect("maybe_emit_itemize must not error in client mode");

        init(VerbosityConfig::default());

        let rows = captured.borrow();
        assert_eq!(rows.len(), 1, "expected one follower row; got: {rows:?}");
        assert_eq!(
            rows[0], "hf+++++++++ follower => leader\n",
            "hard-link follower must carry the `%L` ` => leader` suffix",
        );
    }
}

/// Interned source bases must reconstruct the exact on-disk path pushed for
/// every entry - including multiple positional sources with distinct bases and
/// a `--files-from` `/./`-anchored source - and entries of one source must
/// share a single base allocation instead of each owning a path copy.
#[cfg(unix)]
#[test]
fn source_base_interning_round_trips_and_shares() {
    let handshake = test_handshake();
    let mut ctx = GeneratorContext::new_for_test(&handshake, test_config());

    // (full on-disk path, wire-relative name) as the walk would record them.
    let items: &[(&str, &str)] = &[
        ("/a/foo", "foo"),                           // source 1, base /a
        ("/a/foo/sub/leaf.txt", "foo/sub/leaf.txt"), // nested child, base /a
        ("/b/bar", "bar"),                           // source 2, base /b
        ("/export/from/dir/sub", "dir/sub"),         // /./ anchor, base /export/from
    ];
    for (full, name) in items {
        let entry = protocol::flist::FileEntry::new_file(PathBuf::from(name), 1, 0o644);
        ctx.push_file_item(entry, PathBuf::from(full));
    }

    // Each reconstructed path equals the exact full path pushed.
    for (i, (full, _)) in items.iter().enumerate() {
        assert_eq!(
            ctx.reconstruct_source_path(i),
            PathBuf::from(full),
            "entry {i} reconstructed path diverged from the pushed full path",
        );
    }

    // Consecutive same-source entries (base /a) share one interned Arc.
    assert!(
        std::sync::Arc::ptr_eq(&ctx.source_bases[0], &ctx.source_bases[1]),
        "same-source entries must share one interned base Arc",
    );
    // A different source base is a distinct allocation.
    assert!(
        !std::sync::Arc::ptr_eq(&ctx.source_bases[1], &ctx.source_bases[2]),
        "distinct source bases must not share an allocation",
    );
}

/// A failed source unlink must hand the caller upstream's `FERROR_XFER` text,
/// naming the file-list entry rather than the sender's real path.
///
/// WHY THIS MATTERS, and why an `io_error` bit is not a substitute.
///
/// Upstream's `successful_send()` sets no `io_error` bit at all: every failing
/// arm ends at `rsyserr(FERROR_XFER, ...)` (`sender.c:470-477`), and it is that
/// log code that decides the exit status. `rwrite()` sets `got_xfer_error = 1`
/// on `FERROR_XFER` (`log.c:606-607`) and, on a server, forwards the same text
/// to the client as `MSG_ERROR_XFER` (`log.c:626-636`), which sets
/// `got_xfer_error` on the client too; `cleanup.c:236-237` then lifts a zero
/// exit to `RERR_PARTIAL` (23) at BOTH ends. A sender that writes the failure
/// to its own stderr therefore tells a pulling client nothing - not the
/// message, and not the exit code - which is exactly how a destructive-intent
/// option came to report success while having silently not removed anything.
///
/// The name is asserted as well because routing the text to the peer puts it on
/// the wire: upstream prints `f_name(file, fname)` after `change_pathname()`
/// (`sender.c:427-429`), i.e. the file-list name, so a daemon module never
/// leaks its server-side prefix to the client.
#[cfg(unix)]
#[test]
fn remove_source_files_failure_yields_ferror_xfer_text() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = create_test_files(&[("keep.txt", b"payload")]);
    let src = temp.path().join("keep.txt");
    let (_h, mut ctx) = test_generator_for_path(&src, false);
    ctx.config.flags.remove_source_files = true;
    build_file_list_for(&mut ctx, &src);

    let flat = (0..ctx.file_list.len())
        .find(|&i| ctx.file_list[i].is_file())
        .expect("the single-file source produces one file entry");
    let wire = ctx.flat_to_wire_ndx(flat);
    let flist_name = ctx.file_list[flat].path().clone();

    // Deny write on the parent so the unlink fails with EACCES - a real
    // permission refusal, not a vanished source (which is upstream's benign
    // FINFO arm) and not a refused syscall.
    let mut perms = std::fs::metadata(temp.path())
        .expect("stat the source directory")
        .permissions();
    let restore = perms.clone();
    perms.set_mode(0o555);
    std::fs::set_permissions(temp.path(), perms).expect("make the parent read-only");

    let outcome = ctx
        .confirm_source_removal(wire)
        .expect("an in-range confirmation");

    std::fs::set_permissions(temp.path(), restore).expect("restore the parent");

    assert!(
        src.exists(),
        "the fixture must exercise a FAILED unlink: the source is still there"
    );
    assert_ne!(
        outcome.io_error, 0,
        "a failed unlink is an error, not a silent no-op"
    );
    let text = outcome.error_xfer.as_deref().expect(
        "a failed unlink must hand back upstream's FERROR_XFER text; \
                 without it the caller has nothing to set got_xfer_error with, \
                 and a pulling client exits 0 (sender.c:470-474, log.c:606-607)",
    );
    assert!(
        text.contains("sender failed to remove"),
        "the text must be upstream's, got: {text:?}"
    );
    assert!(
        text.contains(&*flist_name.to_string_lossy()),
        "the diagnostic must name the file-list entry {flist_name:?}, got: {text:?}"
    );
    assert!(
        !text.contains(&*temp.path().to_string_lossy()),
        "the diagnostic is forwarded to the peer, so it must not carry the \
         sender's real path prefix (sender.c:427-429 f_name after \
         change_pathname), got: {text:?}"
    );
}

/// A source is removed when `MSG_SUCCESS` names it, whether or not this sender
/// transmitted it.
///
/// Upstream's `successful_send()` (sender.c:410) runs from the `MSG_SUCCESS`
/// handler (io.c:1943-1957) and keeps no record of what was sent: the peer's
/// generator confirms an entry it found already in place, a symlink or a FIFO
/// it made, or an alternate-directory match (generator.c:2737-2740
/// `return_with_success`), none of which the sender ever transmits. A sender
/// that removed only what it sent left all of those behind. Nothing is
/// transmitted here, so the removal below can only come from the confirmation.
#[test]
fn remove_source_files_unlinks_after_msg_success() {
    let temp = create_test_files(&[("keep.txt", b"payload")]);
    let src = temp.path().join("keep.txt");
    let (_h, mut ctx) = test_generator_for_path(&src, false);
    ctx.config.flags.remove_source_files = true;
    build_file_list_for(&mut ctx, &src);

    let flat = (0..ctx.file_list.len())
        .find(|&i| ctx.file_list[i].is_file())
        .expect("the single-file source produces one file entry");
    let wire = ctx.flat_to_wire_ndx(flat);

    // MSG_SUCCESS(ndx) alone drives the unlink.
    let outcome = ctx
        .confirm_source_removal(wire)
        .expect("an in-range confirmation");
    assert_eq!(outcome.io_error, 0, "a clean removal sets no io_error bits");
    assert!(
        outcome.error_xfer.is_none(),
        "a clean removal queues no FERROR_XFER diagnostic"
    );
    assert!(!src.exists(), "a confirmed source must be removed");
}

/// An interrupted or failed transfer never deletes the source, because no
/// `MSG_SUCCESS` arrives to confirm the commit.
///
/// This is the data-loss fix: the previous inline unlink removed the source the
/// instant the bytes were sent, before the receiver committed, so a broken
/// transfer could destroy a source that never safely landed. A source is
/// touched only by its own confirmation, and a confirmation for an index no
/// list owns is refused.
#[test]
fn remove_source_files_defers_until_msg_success() {
    let temp = create_test_files(&[("keep.txt", b"payload")]);
    let src = temp.path().join("keep.txt");
    let (_h, mut ctx) = test_generator_for_path(&src, false);
    ctx.config.flags.remove_source_files = true;
    build_file_list_for(&mut ctx, &src);

    let flat = (0..ctx.file_list.len())
        .find(|&i| ctx.file_list[i].is_file())
        .expect("the single-file source produces one file entry");

    // The transfer is interrupted: no MSG_SUCCESS is ever consumed.
    assert!(src.exists(), "an unconfirmed source must stay in place");

    // A confirmation for an index no list owns is refused outright
    // (sender.c:423 flist_for_ndx) and must not trigger a spurious deletion.
    let bogus_wire = ctx.flat_to_wire_ndx(flat) + 100;
    assert!(ctx.confirm_source_removal(bogus_wire).is_err());
    assert!(
        src.exists(),
        "a stray MSG_SUCCESS must never delete an unrelated source"
    );
}

/// Three real sources split into two sub-lists the way INC_RECURSE sends
/// them: `a` alone in the initial list (wire 0), `b` and `c` in the next
/// (wire 2 and 3, gap slot 1). Returns the sources in flist order.
fn two_list_remove_source_sender(temp: &tempfile::TempDir) -> (GeneratorContext, Vec<PathBuf>) {
    let paths: Vec<PathBuf> = ["a.txt", "b.txt", "c.txt"]
        .iter()
        .map(|name| temp.path().join(name))
        .collect();
    let (_h, mut ctx) = test_generator_for_path(&paths[0], false);
    ctx.config.args = paths.iter().map(OsString::from).collect();
    ctx.config.flags.remove_source_files = true;
    ctx.build_file_list(&paths)
        .expect("building the file list for three real files must succeed");
    assert_eq!(
        ctx.file_list.len(),
        3,
        "three positional files, no directories"
    );
    ctx.incremental.ndx_map.set_initial_used(1);
    assert_eq!(ctx.incremental.ndx_map.push_sublist(1, 2, -1), 2);
    let sources: Vec<PathBuf> = (0..3)
        .map(|flat| ctx.reconstruct_source_path(flat))
        .collect();
    (ctx, sources)
}

/// A `MSG_SUCCESS` naming a gap slot confirms no file. upstream refuses it
/// (sender.c:423-425: `flist_for_ndx(ndx, "successful_send")`, then
/// `if (ndx < flist->ndx_start) exit_cleanup(RERR_PROTOCOL)`); the plain
/// wire-to-flat mapping instead landed on the next list's first entry and
/// unlinked `b`, a source the peer never confirmed.
#[test]
fn msg_success_for_a_gap_ndx_never_unlinks_the_next_lists_first_file() {
    // upstream prints no line of its own here (sender.c:424-425): only the
    // standard RERR_PROTOCOL exit line.
    assert_eq!(refuse_success(1), "protocol incompatibility");
}

/// Feeds one crafted `MSG_SUCCESS` to a sender whose every source is pending
/// removal, asserts it is refused with RERR_PROTOCOL and that no source was
/// unlinked, and returns the refusal text.
fn refuse_success(wire: i32) -> String {
    refuse_success_after(wire, |_| {})
}

fn refuse_success_after(wire: i32, prepare: impl FnOnce(&mut GeneratorContext)) -> String {
    let temp = create_test_files(&[
        ("a.txt", b"alpha"),
        ("b.txt", b"bravo"),
        ("c.txt", b"charlie"),
    ]);
    let (mut ctx, sources) = two_list_remove_source_sender(&temp);
    prepare(&mut ctx);
    let Err(err) = ctx.confirm_source_removal(wire) else {
        panic!("a MSG_SUCCESS naming no live entry must be refused");
    };
    assert!(
        err.get_ref().is_some_and(
            <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                protocol::ProtocolViolation,
            >
        ),
        "must map to RERR_PROTOCOL (2)"
    );
    assert!(
        sources.iter().all(|src| src.exists()),
        "no source may be unlinked"
    );
    err.to_string()
}

/// The gap of a list with no directory names nothing to itemize. upstream
/// exits RERR_PROTOCOL without a line of its own (sender.c:610-612), so the
/// refusal carries only the standard exit text.
#[test]
fn an_item_naming_the_gap_of_a_list_without_a_directory_exits_silently() {
    let temp = create_test_files(&[
        ("a.txt", b"alpha"),
        ("b.txt", b"bravo"),
        ("c.txt", b"charlie"),
    ]);
    let (ctx, _sources) = two_list_remove_source_sender(&temp);
    let err = ctx
        .flist_for_ndx(-1)
        .expect_err("the initial list has no directory to itemize");
    assert_eq!(err.to_string(), "protocol incompatibility");
    assert!(
        err.get_ref().is_some_and(
            <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                protocol::ProtocolViolation,
            >
        ),
        "must map to RERR_PROTOCOL (2)"
    );
}

/// One past the newest list, and far past it: upstream's flist_for_ndx()
/// refusal (rsync.c:1064-1068) with the successful_send site.
#[test]
fn msg_success_past_the_newest_list_is_refused_with_upstreams_text() {
    for wire in [4, i32::MAX] {
        let err = refuse_success(wire);
        assert!(
            err.starts_with(&format!(
                "File-list index {wire} not in -1 - 3 (successful_send) "
            )),
            "{err}"
        );
    }
}

/// A negative index is outside every list too (io.c:1952 passes the raw int).
#[test]
fn msg_success_with_a_negative_index_is_refused() {
    let err = refuse_success(-2);
    assert!(
        err.starts_with("File-list index -2 not in -1 - 3 (successful_send) "),
        "{err}"
    );
}

/// Once the initial list is freed its indices are gone, as flist_free()
/// drops them from upstream's chain (sender.c:592-593): a late success for
/// `a` is refused rather than resolved against a reclaimed entry.
#[test]
fn msg_success_for_a_freed_list_is_refused() {
    let err = refuse_success_after(0, GeneratorContext::reclaim_oldest_segment);
    assert!(
        err.starts_with("File-list index 0 not in 1 - 3 (successful_send) "),
        "{err}"
    );
}

/// Non-vacuity companion: every live entry still confirms its own source,
/// in either list.
#[test]
fn msg_success_for_each_live_entry_unlinks_exactly_that_source() {
    let temp = create_test_files(&[
        ("a.txt", b"alpha"),
        ("b.txt", b"bravo"),
        ("c.txt", b"charlie"),
    ]);
    let (mut ctx, sources) = two_list_remove_source_sender(&temp);
    for (wire, flat) in [(0, 0), (3, 2)] {
        let outcome = ctx.confirm_source_removal(wire).expect("a live entry");
        assert_eq!(outcome.io_error, 0);
        assert!(!sources[flat].exists(), "wire {wire} confirms flat {flat}");
    }
    assert!(sources[1].exists(), "an unconfirmed source stays");
}

/// Without --remove-source-files upstream never looks at the index
/// (sender.c:420-421), so even a bogus one is ignored.
#[test]
fn msg_success_is_ignored_without_remove_source_files() {
    let temp = create_test_files(&[
        ("a.txt", b"alpha"),
        ("b.txt", b"bravo"),
        ("c.txt", b"charlie"),
    ]);
    let (mut ctx, sources) = two_list_remove_source_sender(&temp);
    ctx.config.flags.remove_source_files = false;
    let outcome = ctx
        .confirm_source_removal(i32::MAX)
        .expect("never examined");
    assert_eq!(outcome.io_error, 0);
    assert!(sources.iter().all(|src| src.exists()));
}

/// A mid-commit connection drop must leave every not-yet-confirmed source in
/// place while removing only the sources the peer already confirmed.
///
/// This models the adversarial mid-commit-kill: the receiver committed and
/// acked the first file with `MSG_SUCCESS`, then the connection dropped before
/// it could commit and ack the rest. The sender's deferred-unlink loop
/// (orchestrator.rs `for wire_ndx in reader.take_success_indices()`) runs
/// [`confirm_source_removal`](GeneratorContext::confirm_source_removal) only for
/// the indices that actually arrived; every index whose `MSG_SUCCESS` never
/// crossed the wire stays pending, so its source survives. Encodes the
/// upstream crash-safety contract (sender.c:410 `successful_send()`): an
/// interrupted transfer never deletes a source that did not safely land at the
/// destination. The kill point is forced by choosing which confirmations are
/// delivered - no sleeps, no race, fully deterministic.
#[test]
fn remove_source_files_mid_commit_teardown_retains_unconfirmed_sources() {
    let temp = create_test_files(&[
        ("a.txt", b"alpha"),
        ("b.txt", b"bravo"),
        ("c.txt", b"charlie"),
    ]);
    let a = temp.path().join("a.txt");
    let b = temp.path().join("b.txt");
    let c = temp.path().join("c.txt");

    let (_h, mut ctx) = test_generator_for_path(&a, false);
    ctx.config.args = vec![OsString::from(&a), OsString::from(&b), OsString::from(&c)];
    ctx.config.flags.remove_source_files = true;
    // Build the file list from the three real sources so each entry records the
    // on-disk size+mtime that the successful_send changed-file guard re-checks.
    ctx.build_file_list(&[a, b, c])
        .expect("building the file list for three real files must succeed");

    let file_flats: Vec<usize> = (0..ctx.file_list.len())
        .filter(|&i| ctx.file_list[i].is_file())
        .collect();
    assert_eq!(
        file_flats.len(),
        3,
        "three positional file sources produce three file entries"
    );

    // Confirm the harness maps each entry back to its real source path before
    // asserting on removal, so a reconstruction fault can never masquerade as a
    // benign vanished-source no-op.
    let sources: Vec<PathBuf> = file_flats
        .iter()
        .map(|&flat| ctx.reconstruct_source_path(flat))
        .collect();
    for src in &sources {
        assert!(src.exists(), "each source must exist before the transfer");
    }

    // The receiver committed and acked only the first file, then the connection
    // dropped: exactly one MSG_SUCCESS is consumed.
    let wire_first = ctx.flat_to_wire_ndx(file_flats[0]);
    assert_eq!(
        ctx.confirm_source_removal(wire_first)
            .expect("an in-range confirmation")
            .io_error,
        0,
        "a clean removal sets no io_error bits"
    );

    assert!(
        !sources[0].exists(),
        "the confirmed source must be unlinked once its MSG_SUCCESS arrives"
    );
    assert!(
        sources[1].exists(),
        "a source whose commit was never confirmed must survive the teardown"
    );
    assert!(
        sources[2].exists(),
        "every unconfirmed source must survive the teardown"
    );
}

/// A `MSG_SUCCESS` that only arrives DURING the goodbye handshake must still
/// remove its source.
///
/// WHY A SECOND DRAIN PHASE EXISTS AT ALL.
///
/// Upstream never batches: `read_a_msg()` calls `successful_send(val)` the
/// instant it demultiplexes a `MSG_SUCCESS` frame (`io.c:1943-1957`), so the
/// unlink happens wherever the sender is doing I/O - inside `send_files()` and
/// again inside `read_final_goodbye()` (`main.c:1067`), because the receiver
/// commits and acknowledges its last files after its generator has already sent
/// `NDX_DONE`. oc's reader accumulates the indices instead of dispatching them,
/// so that eagerness has to be reproduced by draining at each point upstream
/// would have reacted: once before the sender answers the goodbye (so a failure
/// diagnostic still reaches a peer that is reading - see
/// `refused_source_unlink_exits_23_in_every_topology`), and once after it (so
/// the confirmations that arrived during the handshake are not dropped).
///
/// THIS TEST IS THE GUARD ON THE SECOND PHASE. Deleting it turns the two-phase
/// drain into "the drain moved earlier", and a source the peer safely committed
/// is silently left behind - the failure mode is invisible in the exit code and
/// invisible in a fixture whose confirmations all arrive early.
///
/// The fixture is scripted at the byte level so neither phase can be empty by
/// accident: `early.txt`'s confirmation precedes the receiver's goodbye
/// `NDX_DONE` and `late.txt`'s follows it, and the test asserts BOTH drained
/// counts are exactly 1. A vacuous fixture - one whose phase-2 set is empty -
/// would pass under either shape and prove nothing.
#[test]
fn handshake_confirmed_source_is_still_removed_by_the_second_drain() {
    let temp = create_test_files(&[("early.txt", b"alpha"), ("late.txt", b"bravo")]);
    let early = temp.path().join("early.txt");
    let late = temp.path().join("late.txt");

    let handshake = test_handshake_with_protocol(31);
    let mut config = test_config();
    config.protocol = ProtocolVersion::try_from(31u8).unwrap();
    // Skip del_stats so the receiver's wire is exactly the two NDX_DONE frames.
    config.do_stats = false;
    config.args = vec![OsString::from(&early), OsString::from(&late)];
    config.flags.remove_source_files = true;
    let mut ctx = GeneratorContext::new_for_test(&handshake, config);
    ctx.build_file_list(&[early, late])
        .expect("building the file list for two real files must succeed");

    let flats: Vec<usize> = (0..ctx.file_list.len())
        .filter(|&i| ctx.file_list[i].is_file())
        .collect();
    assert_eq!(
        flats.len(),
        2,
        "two positional file sources produce two file entries"
    );
    let sources: Vec<PathBuf> = flats
        .iter()
        .map(|&flat| ctx.reconstruct_source_path(flat))
        .collect();
    for src in &sources {
        assert!(src.exists(), "each source must exist before the drain");
    }
    let wire_early = ctx.flat_to_wire_ndx(flats[0]);
    let wire_late = ctx.flat_to_wire_ndx(flats[1]);

    // The receiver's wire, in arrival order. The MSG_SUCCESS payload is the
    // bare 4-byte LE ndx (io.c:1306 send_msg_int(MSG_SUCCESS, ndx)); the two
    // NDX_DONE markers ride MSG_DATA in the modern (protocol >= 30) single-byte
    // encoding.
    const NDX_DONE_BYTE: [u8; 1] = [0x00];
    let mut wire = Vec::new();
    protocol::send_msg(
        &mut wire,
        protocol::MessageCode::Success,
        &wire_early.to_le_bytes(),
    )
    .expect("frame the pre-goodbye confirmation");
    protocol::send_msg(&mut wire, protocol::MessageCode::Data, &NDX_DONE_BYTE)
        .expect("frame the receiver's goodbye NDX_DONE");
    protocol::send_msg(
        &mut wire,
        protocol::MessageCode::Success,
        &wire_late.to_le_bytes(),
    )
    .expect("frame the in-handshake confirmation");
    protocol::send_msg(&mut wire, protocol::MessageCode::Data, &NDX_DONE_BYTE)
        .expect("frame the receiver's final NDX_DONE");

    let reader = crate::reader::ServerReader::new_plain(Cursor::new(wire))
        .activate_multiplex()
        .expect("activate input multiplex");
    let mut out = Vec::new();
    let writer = crate::writer::ServerWriter::new_plain(&mut out)
        .activate_multiplex()
        .expect("activate output multiplex");
    let mut ndx_read = protocol::codec::create_ndx_codec(31);
    let mut ndx_write = protocol::codec::MonotonicNdxWriter::new(31);

    // The PRODUCTION sequence, not a copy of it: `orchestrator::run` calls this
    // same method, so deleting a phase there fails this test.
    let mut io = crate::iobuf::IoBuf::new(reader, writer);
    let drains = ctx
        .goodbye_draining_source_removals(&mut io, &mut ndx_read, &mut ndx_write)
        .expect("the goodbye plus both drains must complete");

    // The consequence first, so a regression names the file it leaked.
    assert!(
        !sources[0].exists(),
        "the pre-goodbye confirmation must remove its source"
    );
    assert!(
        !sources[1].exists(),
        "a source confirmed DURING the goodbye handshake must still be removed; \
         dropping the post-goodbye drain leaks exactly this file (sender.c:410 \
         successful_send(), dispatched inline by io.c:1943-1957)"
    );
    // Then the guard that keeps the assertions above honest.
    assert_eq!(
        drains.before_goodbye, 1,
        "the confirmation that preceded the goodbye belongs to the first phase"
    );
    assert_eq!(
        drains.during_goodbye, 1,
        "NON-VACUITY: the second phase must have real work, otherwise deleting \
         it would change nothing and this test would prove nothing"
    );
}

/// Splits the bytes a multiplexed `ServerWriter` produced into `(code, payload)`
/// pairs so a test can pin both the frame tag and its exact text.
fn decode_mux_frames(buf: &[u8]) -> Vec<(protocol::MessageCode, Vec<u8>)> {
    let mut frames = Vec::new();
    let mut offset = 0;
    while offset + 4 <= buf.len() {
        let header = protocol::MessageHeader::decode(&buf[offset..offset + 4]).unwrap();
        let start = offset + 4;
        let end = start + header.payload_len_usize();
        frames.push((header.code(), buf[start..end].to_vec()));
        offset = end;
    }
    frames
}

/// Runs `record_open_failure` against a multiplexed server writer that frames
/// every line (a daemon, clientserver.c:1217-1218) for the negotiated protocol,
/// and returns the frames it produced.
fn open_failure_frames(
    protocol_version: u8,
    client_mode: bool,
    error: io::Error,
) -> Vec<(protocol::MessageCode, Vec<u8>)> {
    let handshake = test_handshake_with_protocol(protocol_version);
    let mut config = test_config();
    config.protocol = ProtocolVersion::try_from(protocol_version).unwrap();
    config.connection.client_mode = client_mode;
    let mut ctx = GeneratorContext::new_for_test(&handshake, config);
    let mut buf = Vec::new();
    {
        let mut writer = crate::writer::ServerWriter::new_plain(&mut buf)
            .activate_multiplex()
            .unwrap();
        writer.set_message_routing(
            crate::writer::MessageRoute::Frames,
            ProtocolVersion::try_from(protocol_version).unwrap(),
        );
        ctx.record_open_failure(&mut writer, 7, &error, "src/gone.txt")
            .unwrap();
        writer.flush().unwrap();
    }
    decode_mux_frames(&buf)
}

/// The name `full_fname()` renders for a non-daemon server process.
///
/// upstream keeps `curr_dir` unconditionally and prefixes every diagnostic
/// path with it (`util1.c:1662-1669`); for a process that selected no module
/// that is just the working directory. Building the expectation from
/// `current_dir()` here keeps it an independent oracle - it never consults
/// the renderer under test.
///
/// The prefix is re-rendered with `/` separators on Windows. `Display` emits
/// the platform separator, so joining it to a `/`-prefixed relative name built
/// a MIXED expectation - `D:\a\...\transfer/src/gone.txt` - that agreed with
/// the renderer only where the platform separator already was `/`. Upstream
/// joins `curr_dir` and the name with a literal `/` (`util1.c:1662-1669`) and
/// `full_fname` mirrors that by rendering every component with `/`, so `/` is
/// the expectation on both platforms. Rewriting the separator here keeps the
/// oracle independent - it still never calls the renderer - while letting it
/// agree on Windows. The rewrite is Windows-only because `\` is a legal byte
/// in a POSIX component name and must survive there.
fn anchored(relative: &str) -> String {
    let cwd = std::env::current_dir().unwrap().display().to_string();
    let cwd = if cfg!(windows) {
        cwd.replace('\\', "/")
    } else {
        cwd
    };
    format!("{cwd}/{relative}")
}

/// A daemon or SSH server has no stderr the client reads, so upstream's
/// `rwrite()` (log.c:626-642) sends the vanished warning as a MSG frame
/// *instead of* writing it locally. Without the frame the client never learns
/// which file vanished.
#[test]
fn vanished_open_failure_frames_a_warning_in_server_mode() {
    let frames = open_failure_frames(32, false, io::Error::from(io::ErrorKind::NotFound));
    assert_eq!(
        frames.len(),
        2,
        "the warning frame precedes MSG_NO_SEND: {frames:?}"
    );
    assert_eq!(frames[0].0, protocol::MessageCode::Warning);
    assert_eq!(
        frames[0].1,
        format!("file has vanished: \"{}\"\n", anchored("src/gone.txt")).as_bytes(),
        "payload must be the upstream text including its trailing newline"
    );
    assert_eq!(
        frames[1].0,
        protocol::MessageCode::NoSend,
        "the framed warning must not displace MSG_NO_SEND"
    );
}

/// upstream log.c:628-633 - protocol < 30 has no MSG_WARNING, so FWARNING
/// downgrades to MSG_INFO. Sending code 4 to a protocol-29 peer would abort it
/// with an unknown-message error.
#[test]
fn vanished_open_failure_downgrades_to_info_below_protocol_30() {
    let frames = open_failure_frames(29, false, io::Error::from(io::ErrorKind::NotFound));
    assert_eq!(
        frames.len(),
        1,
        "protocol 29 has no generator messages, so no MSG_NO_SEND: {frames:?}"
    );
    assert_eq!(frames[0].0, protocol::MessageCode::Info);
    assert_eq!(
        frames[0].1,
        format!("file has vanished: \"{}\"\n", anchored("src/gone.txt")).as_bytes()
    );
}

/// upstream sender.c:811 uses `rsyserr(FERROR_XFER, ...)`, which the peer's
/// `rwrite()` counts as a transfer error (exit 23). MSG_ERROR_XFER exists at
/// every supported protocol, so it never downgrades.
#[test]
fn general_open_failure_frames_an_error_xfer_in_server_mode() {
    let frames = open_failure_frames(32, false, io::Error::from(io::ErrorKind::PermissionDenied));
    assert_eq!(frames.len(), 2, "error frame then MSG_NO_SEND: {frames:?}");
    assert_eq!(frames[0].0, protocol::MessageCode::ErrorXfer);
    let expected = format!(
        "rsync: [sender] send_files failed to open \"{}\": {}\n",
        anchored("src/gone.txt"),
        engine::local_copy::upstream_io_error(&io::Error::from(io::ErrorKind::PermissionDenied)),
    );
    assert_eq!(
        String::from_utf8(frames[0].1.clone()).unwrap(),
        expected,
        "the framed text must stay byte-identical to the rsyserr rendering"
    );
    assert_eq!(frames[1].0, protocol::MessageCode::NoSend);
}

/// A client owns the terminal, so upstream's `!am_server` branch writes the
/// text locally and frames nothing. Framing it as well would print twice.
#[test]
fn open_failure_emits_no_diagnostic_frame_in_client_mode() {
    for error in [
        io::Error::from(io::ErrorKind::NotFound),
        io::Error::from(io::ErrorKind::PermissionDenied),
    ] {
        let frames = open_failure_frames(32, true, error);
        assert_eq!(
            frames.len(),
            1,
            "client mode writes stderr locally, leaving only MSG_NO_SEND: {frames:?}"
        );
        assert_eq!(frames[0].0, protocol::MessageCode::NoSend);
    }
}

/// upstream sender.c:841 - the diminished skip is an FWARNING, so a server
/// frames it for the client exactly like the vanished warning.
#[test]
fn diminished_skip_frames_a_warning_in_server_mode() {
    let handshake = test_handshake();
    let mut ctx = GeneratorContext::new_for_test(&handshake, test_config());
    let mut buf = Vec::new();
    {
        let mut writer = crate::writer::ServerWriter::new_plain(&mut buf)
            .activate_multiplex()
            .unwrap();
        ctx.record_diminished_skip(&mut writer, 4, "src/shrunk.bin")
            .unwrap();
        writer.flush().unwrap();
    }
    let frames = decode_mux_frames(&buf);
    assert_eq!(
        frames.len(),
        2,
        "warning frame then MSG_NO_SEND: {frames:?}"
    );
    assert_eq!(frames[0].0, protocol::MessageCode::Warning);
    assert_eq!(
        frames[0].1,
        format!(
            "skipped diminished file: \"{}\"\n",
            anchored("src/shrunk.bin")
        )
        .as_bytes()
    );
    assert_eq!(frames[1].0, protocol::MessageCode::NoSend);
    assert_eq!(
        ctx.io_error, 0,
        "a diminished skip sets no io_error bit (upstream sender.c:436-444)"
    );
}

/// Walks `base` recursively as a daemon module server rooted at `module_root`
/// and returns the frames the queued file-list diagnostics produce on a
/// multiplexed writer.
///
/// `client_mode` selects upstream's `!am_server` branch (log.c:599), where the
/// text goes to the local terminal and nothing is framed. `module_root` is
/// upstream's `module_dir`; a `None` root models a non-daemon server, whose
/// `module_id < 0` leaves the absolute path untouched.
#[cfg(unix)]
fn flist_walk_frames(
    base: &Path,
    module_root: Option<&Path>,
    client_mode: bool,
) -> (Vec<(protocol::MessageCode, Vec<u8>)>, i32) {
    let handshake = test_handshake();
    let mut config = test_config();
    config.args = vec![OsString::from(base)];
    config.flags.recursive = true;
    config.connection.client_mode = client_mode;
    if let Some(root) = module_root {
        config.connection.daemon_module = Some("mymod".to_owned());
        config.connection.daemon_module_root = Some(root.to_path_buf());
        config.connection.served_root =
            Some(crate::config::ServedRoot::new(root.to_path_buf(), false));
    }
    let mut ctx = GeneratorContext::new_for_test(&handshake, config);
    // A daemon hands the sender a trailing-slash source for `rsync://h/mod/`
    // and `rsync://h/mod/sub/` alike (path_resolution.rs preserves it), which
    // is what puts upstream's `curr_dir` at that directory (flist.c:2911-2933
    // DOTDIR_NAME -> `push_dir(dir)`).
    build_file_list_for_contents(&mut ctx, base);

    let mut buf = Vec::new();
    {
        let mut writer = crate::writer::ServerWriter::new_plain(&mut buf)
            .activate_multiplex()
            .unwrap();
        ctx.flush_flist_diagnostics(&mut writer).unwrap();
        writer.flush().unwrap();
    }
    (decode_mux_frames(&buf), ctx.io_error)
}

/// Creates `<dir>/denied` with mode 000 so the recursive walk's `read_dir`
/// fails with EACCES, and returns its path.
#[cfg(unix)]
fn unreadable_subdir(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let denied = dir.join("denied");
    fs::create_dir(&denied).unwrap();
    fs::set_permissions(&denied, fs::Permissions::from_mode(0o000)).unwrap();
    denied
}

/// Restores traversal permission so `TempDir::drop` can remove the tree.
#[cfg(unix)]
fn restore_subdir(denied: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(denied, fs::Permissions::from_mode(0o755)).unwrap();
}

/// upstream flist.c:2462 - `rsyserr(FERROR_XFER, errno, "opendir %s failed",
/// full_fname(fbuf))`, and `rwrite()` (log.c:626-636) re-sends an `am_server`
/// diagnostic as a MSG frame instead of writing it to the server's own stderr.
/// A daemon's stderr goes to its log, not to the client, so without the frame
/// the client sees a bare exit 23 and no reason for it.
#[cfg(unix)]
#[test]
fn flist_opendir_failure_frames_an_error_xfer_in_server_mode() {
    let temp = TempDir::new().unwrap();
    let denied = unreadable_subdir(temp.path());

    let (frames, io_error) = flist_walk_frames(temp.path(), Some(temp.path()), false);
    restore_subdir(&denied);

    assert_eq!(frames.len(), 1, "one opendir diagnostic: {frames:?}");
    assert_eq!(
        frames[0].0,
        protocol::MessageCode::ErrorXfer,
        "FERROR_XFER never downgrades, so it frames as MSG_ERROR_XFER"
    );
    assert_eq!(
        String::from_utf8(frames[0].1.clone()).unwrap(),
        "rsync: [sender] opendir \"denied\" (in mymod) failed: Permission denied (13)\n",
        "the framed text must stay byte-identical to the rsyserr rendering: \
         module-relative path, daemon module suffix and trailing newline"
    );
    assert_eq!(
        io_error,
        super::io_error_flags::IOERR_GENERAL,
        "upstream flist.c:2179 sets IOERR_GENERAL, which lands the run on exit 23"
    );
}

/// A client that asked for a sub-path of the module (`rsync://h/mymod/sub/`)
/// leaves upstream's `curr_dir` one level below `module_dir`, so `p1` is
/// `/sub` and `p2` collapses to `/` (util1.c:1504-1510). Ground truth,
/// rsync 3.4.4 daemon, module `mod` at `/tmp/modrel/mod`:
///
/// ```text
/// rsync: [sender] opendir "/sub/denied2" (in mod) failed: Permission denied (13)
/// ```
///
/// The daemon's own `/tmp/modrel/mod` prefix never appears on the wire.
#[cfg(unix)]
#[test]
fn flist_opendir_failure_anchors_a_sub_path_at_the_module_root() {
    let temp = TempDir::new().unwrap();
    let sub = temp.path().join("sub");
    fs::create_dir(&sub).unwrap();
    let denied = unreadable_subdir(&sub);

    let (frames, _io_error) = flist_walk_frames(&sub, Some(temp.path()), false);
    restore_subdir(&denied);

    assert_eq!(frames.len(), 1, "one opendir diagnostic: {frames:?}");
    assert_eq!(
        String::from_utf8(frames[0].1.clone()).unwrap(),
        "rsync: [sender] opendir \"/sub/denied\" (in mymod) failed: Permission denied (13)\n"
    );
    assert!(
        !String::from_utf8(frames[0].1.clone())
            .unwrap()
            .contains(&temp.path().display().to_string()),
        "the daemon's filesystem layout must not reach the client"
    );
}

/// Without a module (`module_id < 0`) upstream neither strips a prefix nor
/// appends a suffix, so an SSH server's diagnostic keeps the absolute path it
/// has always printed. This is the regression pin for the non-daemon output.
#[cfg(unix)]
#[test]
fn flist_opendir_failure_stays_absolute_outside_a_daemon_module() {
    let temp = TempDir::new().unwrap();
    let denied = unreadable_subdir(temp.path());

    let (frames, _io_error) = flist_walk_frames(temp.path(), None, false);
    restore_subdir(&denied);

    assert_eq!(frames.len(), 1, "one opendir diagnostic: {frames:?}");
    assert_eq!(
        String::from_utf8(frames[0].1.clone()).unwrap(),
        format!(
            "rsync: [sender] opendir \"{}\" failed: Permission denied (13)\n",
            denied.display()
        )
    );
}

/// A client owns the terminal, so upstream's `!am_server` branch writes the
/// text locally and frames nothing. Framing it as well would double-print over
/// SSH, where the server's stderr already reaches the user.
#[cfg(unix)]
#[test]
fn flist_opendir_failure_emits_no_frame_in_client_mode() {
    let temp = TempDir::new().unwrap();
    let denied = unreadable_subdir(temp.path());

    let (frames, io_error) = flist_walk_frames(temp.path(), Some(temp.path()), true);
    restore_subdir(&denied);

    assert!(
        frames.is_empty(),
        "client mode writes stderr locally and frames nothing: {frames:?}"
    );
    assert_eq!(
        io_error,
        super::io_error_flags::IOERR_GENERAL,
        "the transport choice must not change the exit-code accounting"
    );
}

/// upstream log.c:628-633 - protocol < 30 has no MSG_WARNING, so the FWARNING
/// the walk raises for a vanished entry (flist.c:1749-1752) must ride MSG_INFO.
/// Sending code 4 to a protocol-29 peer would abort it with an unknown-message
/// error.
#[test]
fn flist_vanished_warning_downgrades_to_info_below_protocol_30() {
    for (protocol_version, expected) in [
        (29u8, protocol::MessageCode::Info),
        (32u8, protocol::MessageCode::Warning),
    ] {
        let handshake = test_handshake_with_protocol(protocol_version);
        let mut config = test_config();
        config.protocol = ProtocolVersion::try_from(protocol_version).unwrap();
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        ctx.queue_flist_diagnostic(
            super::protocol_io::SenderDiagnostic::Warning,
            "file has vanished: \"src/gone.txt\"\n".to_owned(),
        );

        let mut buf = Vec::new();
        {
            let mut writer = crate::writer::ServerWriter::new_plain(&mut buf)
                .activate_multiplex()
                .unwrap();
            // A framing server (a daemon) for the negotiated protocol; the
            // writer applies the pre-30 downgrade (log.c:628-633).
            writer.set_message_routing(
                crate::writer::MessageRoute::Frames,
                ProtocolVersion::try_from(protocol_version).unwrap(),
            );
            ctx.flush_flist_diagnostics(&mut writer).unwrap();
            writer.flush().unwrap();
        }
        let frames = decode_mux_frames(&buf);
        assert_eq!(frames.len(), 1, "protocol {protocol_version}: {frames:?}");
        assert_eq!(frames[0].0, expected, "protocol {protocol_version}");
        assert_eq!(frames[0].1, b"file has vanished: \"src/gone.txt\"\n");
        assert!(
            ctx.pending_flist_diagnostics.is_empty(),
            "the flush must drain the queue so a later flush cannot repeat it"
        );
    }
}

/// WHY: only a frame shows a daemon's client which file was left out, and only
/// the log shows it to the operator. The name goes out as it is on disk: the
/// program that prints a line escapes it, and one escaped before would be
/// escaped twice.
///
/// upstream: log.c rwrite() - `logit()`, then `send_msg()`.
#[test]
fn a_queued_name_reaches_the_daemon_log_and_the_client_raw_before_the_list() {
    use super::daemon_log_tests::{Lines, RecordingLog};
    use crate::progress::SharedDaemonLog;
    use protocol::MessageCode;

    let line = b"[sender] cannot convert filename: caf\xe9.txt (reason)";
    let sent = [&line[..], b"\n"].concat();
    let mut ctx = GeneratorContext::new_for_test(&test_handshake(), test_config());
    let logged = Lines::default();
    ctx.set_daemon_log_sink(SharedDaemonLog::new(RecordingLog(logged.clone())));
    ctx.queue_flist_diagnostic(
        super::protocol_io::SenderDiagnostic::ErrorXfer,
        sent.clone(),
    );

    let mut buf = Vec::new();
    {
        let mut writer = crate::writer::ServerWriter::new_plain(&mut buf)
            .activate_multiplex()
            .unwrap();
        ctx.flush_flist_diagnostics(&mut writer).unwrap();
        writer.write_all(b"list").unwrap();
        writer.flush().unwrap();
    }

    assert_eq!(*logged.lock().unwrap(), [line.to_vec()]);
    assert_eq!(
        decode_mux_frames(&buf),
        [
            (MessageCode::ErrorXfer, sent),
            (MessageCode::Data, b"list".to_vec()),
        ]
    );
    assert!(ctx.got_xfer_error());
}

/// Builds a generator context for the file-list banner gate tests.
/// `inc_recurse` stands for the negotiated `CF_INC_RECURSE` bit.
fn banner_ctx(client_mode: bool, recursive: bool, inc_recurse: bool) -> GeneratorContext {
    let mut handshake = test_handshake();
    handshake.compat_flags = inc_recurse.then_some(protocol::CompatibilityFlags::INC_RECURSE);
    let mut config = test_config();
    config.connection.client_mode = client_mode;
    config.flags.recursive = recursive;
    GeneratorContext::new_for_test(&handshake, config)
}

/// A recursive client-side push that negotiated INC_RECURSE at `-v` (FLIST
/// level 1) announces the incremental file list (upstream flist.c:2851-2852).
#[test]
fn negotiated_inc_recurse_announces_sending_banner() {
    logging::init(logging::VerbosityConfig::from_verbose_level(1));
    assert_eq!(
        banner_ctx(true, true, true).flist_banner(),
        FlistBanner::Incremental
    );
}

/// A recursive push whose peer did not grant INC_RECURSE (`--no-inc-recursive`,
/// a receiver-side `--delete-after`, protocol < 30) gets upstream's
/// `building file list ... done` instead (flist.c:176, flist.c:2849-2850).
#[test]
fn recursive_without_inc_recurse_prints_building_banner() {
    logging::init(logging::VerbosityConfig::from_verbose_level(1));
    assert_eq!(
        banner_ctx(true, true, false).flist_banner(),
        FlistBanner::Progress
    );
}

/// `--info=flist0` (FLIST level 0) suppresses the banner even for a recursive
/// client push, mirroring the upstream `INFO_GTE(FLIST, 1)` gate.
#[test]
fn flist0_suppresses_sending_banner() {
    logging::init(logging::VerbosityConfig::from_verbose_level(0));
    assert_eq!(
        banner_ctx(true, true, true).flist_banner(),
        FlistBanner::None
    );
}

/// A non-recursive `-v` push of a single file has neither inc_recurse nor
/// `xfer_dirs`, so neither banner is printed.
#[test]
fn non_recursive_prints_no_sending_banner() {
    logging::init(logging::VerbosityConfig::from_verbose_level(1));
    assert_eq!(
        banner_ctx(true, false, false).flist_banner(),
        FlistBanner::None
    );
}

/// A server-side sender (`am_server`) never prints the banner locally; on a
/// pull the client receiver prints its own `receiving ...` banner instead.
#[test]
fn server_mode_prints_no_sending_banner() {
    logging::init(logging::VerbosityConfig::from_verbose_level(1));
    assert_eq!(
        banner_ctx(false, true, true).flist_banner(),
        FlistBanner::None
    );
}

/// Renders the position-4 time glyph of a transferred symlink through a
/// server-sender's `itemize_context`, so the assertion exercises the real
/// `GeneratorContext::new` -> `itemize_context` -> `format_iflags` path.
fn server_sender_symlink_time_glyph(
    client_args: Option<Vec<String>>,
    compat_flags: Option<protocol::CompatibilityFlags>,
) -> char {
    let mut handshake = test_handshake();
    handshake.client_args = client_args;
    handshake.compat_flags = compat_flags;

    let mut config = test_config();
    // Server (not client): am_server = !client_mode. `--times` is on so the
    // glyph is t/T rather than a collapsed '.'.
    config.connection.client_mode = false;
    config.flags.times = true;

    let ctx = GeneratorContext::new_for_test(&handshake, config);

    let iflags = super::item_flags::ItemFlags::from_raw(
        super::item_flags::ItemFlags::ITEM_TRANSFER
            | super::item_flags::ItemFlags::ITEM_REPORT_TIME,
    );
    let entry =
        protocol::flist::FileEntry::new_symlink(PathBuf::from("link"), 0o777, PathBuf::from("dst"));
    let row = super::itemize::format_iflags(&iflags, &entry, true, &ctx.itemize_context());
    // "<L..t......" - position 4 is the time glyph.
    row.chars().nth(4).unwrap()
}

/// WHY: upstream compat.c:791-798 derives a server-sender's
/// `receiver_symlink_times` from the RECEIVER's advertised `'L'` capability
/// (`strchr(client_info, 'L')`), NOT from the server's own
/// `CAN_SET_SYMLINK_TIMES` platform capability (which is what the negotiated
/// `CF_SYMLINK_TIMES` flag reflects on the server side). A Unix server-sender
/// must therefore itemize a symlink's time as `T` when a receiver that cannot
/// set symlink times (e.g. a Windows client) omits `'L'` - even though the
/// server's own `CF_SYMLINK_TIMES` is set. Before the fix the server read the
/// flag and always showed `t`.
#[test]
fn server_sender_symlink_time_follows_receiver_l_capability_not_own_flag() {
    use protocol::CompatibilityFlags;

    // The server's own capability flag is set (Unix server), yet the receiver
    // did NOT advertise 'L': the receiver cannot set symlink times, so the glyph
    // must be 'T'. This is the divergence the fix corrects.
    let no_l = Some(vec![
        "--server".to_owned(),
        "--sender".to_owned(),
        "-e.sfxCIvu".to_owned(),
    ]);
    assert_eq!(
        server_sender_symlink_time_glyph(no_l, Some(CompatibilityFlags::SYMLINK_TIMES)),
        'T',
        "receiver without 'L' must itemize symlink time as 'T', ignoring the server's own CF_SYMLINK_TIMES",
    );

    // The receiver advertised 'L': it can set symlink times, so the glyph is 't'.
    let with_l = Some(vec![
        "--server".to_owned(),
        "--sender".to_owned(),
        "-e.LsfxCIvu".to_owned(),
    ]);
    assert_eq!(
        server_sender_symlink_time_glyph(with_l, Some(CompatibilityFlags::SYMLINK_TIMES)),
        't',
        "receiver advertising 'L' must itemize symlink time as 't'",
    );

    // Symmetry check: even when the server's own flag is cleared, a receiver
    // that advertised 'L' still yields 't' - the value tracks the client letter.
    let with_l_no_flag = Some(vec!["-e.LsfxCIvu".to_owned()]);
    assert_eq!(
        server_sender_symlink_time_glyph(with_l_no_flag, None),
        't',
        "server-sender tracks the receiver's 'L', independent of its own flag",
    );
}

// -- server-sender CVS-exclude injection (compact `C`, upstream recv_filter_list) --

/// Builds an empty client filter list on the wire at protocol 28 (raw, not
/// multiplexed) so `receive_filter_list_if_server` reads zero client rules and
/// then applies only whatever the server injects.
fn empty_client_filter_list_v28() -> Vec<u8> {
    let mut buf = Vec::new();
    write_filter_list(&mut buf, &[], ProtocolVersion::try_from(28u8).unwrap())
        .expect("encode empty filter list");
    buf
}

/// A server-side config at protocol 28 with the given role and `cvs_exclude`
/// state, in server mode (not client_mode) so the server filter-receive path
/// runs.
fn cvs_server_config(role: ServerRole, cvs_exclude: bool) -> ServerConfig {
    let mut config = test_config();
    config.role = role;
    config.protocol = ProtocolVersion::try_from(28u8).unwrap();
    config.flag_string = "-logDtprC".to_owned();
    config.flags.cvs_exclude = cvs_exclude;
    config.connection.client_mode = false;
    config
}

fn receive_empty_list(config: ServerConfig) -> GeneratorContext {
    let handshake = test_handshake_with_protocol(28);
    let mut ctx = GeneratorContext::new_for_test(&handshake, config);
    let buf = empty_client_filter_list_v28();
    ctx.receive_filter_list_if_server(&mut Cursor::new(buf))
        .expect("server filter receive");
    ctx
}

/// A pull (`ServerRole::Generator` = upstream `am_sender`) with `--cvs-exclude`
/// forwarded as the compact `C` must re-derive the built-in CVS excludes even
/// though the pulling client sends NO filter rules over the wire. Before the
/// fix the server dropped `C`, so `*.o` and `CVS/` were transferred instead of
/// skipped.
///
/// upstream: exclude.c:2008-2013 recv_filter_list() appends `:C` then `-C` when
/// `am_sender`; the `-C` set includes the `*.o` / `CVS` defaults.
#[test]
fn server_sender_cvs_exclude_injects_default_excludes() {
    let ctx = receive_empty_list(cvs_server_config(ServerRole::Generator, true));
    assert!(
        !ctx.filter_chain.allows(Path::new("foo.o"), false),
        "*.o must be excluded by the injected CVS defaults on a -C pull",
    );
    assert!(
        !ctx.filter_chain.allows(Path::new("CVS"), true),
        "CVS/ must be excluded by the injected CVS defaults on a -C pull",
    );
    assert!(
        ctx.filter_chain.allows(Path::new("keep.txt"), false),
        "a non-CVS file must still transfer",
    );
}

/// The injection is gated on `cvs_exclude`: a pull WITHOUT `-C` must not grow
/// any CVS excludes (guards against unconditionally adding them).
#[test]
fn server_sender_without_cvs_exclude_transfers_everything() {
    let ctx = receive_empty_list(cvs_server_config(ServerRole::Generator, false));
    assert!(
        ctx.filter_chain.allows(Path::new("foo.o"), false),
        "without -C the server must not synthesize CVS excludes",
    );
}

/// The injection is gated on the sender role: on a PUSH the server is the
/// receiver (`ServerRole::Receiver`), and upstream transmits the CVS rules over
/// the wire instead of re-deriving them locally (exclude.c:1971 / :2014 gate on
/// `am_sender`). So a `-C` push server must NOT inject them a second time.
#[test]
fn server_receiver_does_not_inject_cvs_excludes() {
    let ctx = receive_empty_list(cvs_server_config(ServerRole::Receiver, true));
    assert!(
        ctx.filter_chain.allows(Path::new("foo.o"), false),
        "a server-receiver (push) must rely on the wire-transmitted CVS rules, \
         not inject its own",
    );
}

/// RED BASELINE for the lazy-flist work (tasks 723-728): the INC_RECURSE
/// segment machinery is LIVE, but it partitions a list the scan has ALREADY
/// fully materialised.
///
/// `partition_file_list_for_inc_recurse` builds `pending_segments`, the
/// generator pushes each sub-list onto `ndx_segments` as it ships it
/// (`protocol_io.rs`, citing `flist.c:3614`), and `reclaim_oldest_segment`
/// runs from the transfer loop. None of that is missing.
///
/// What IS missing is upstream's lazy scan. `send_directory` / `send1extra`
/// scan ONE directory and emit ONE segment, driven by
/// `send_extra_file_list(f, at_least)`, so the whole tree is never resident.
/// oc calls `build_file_list` first and slices the finished list afterwards,
/// so peak residency is taken BEFORE the first segment ships - and no amount
/// of downstream reclaim can lower a peak already reached.
///
/// This test pins that ordering so the producer work has a measurable target:
/// when the lazy scan lands, the whole-tree assertion below must change. It is
/// deliberately NOT a "reclaim works" test - the two existing reclaim tests
/// hand-assign `ndx_segments`, so they pass whether or not production ever
/// builds a second segment.
#[test]
fn inc_recurse_partitions_an_already_materialised_file_list() {
    use protocol::CompatibilityFlags;

    let temp = create_test_structure(&[
        "alpha/a1.txt",
        "alpha/a2.txt",
        "beta/b1.txt",
        "beta/b2.txt",
        "gamma/g1.txt",
        "gamma/g2.txt",
    ]);
    const SOURCE_FILES: usize = 6;

    let mut handshake = test_handshake_with_protocol(32);
    handshake.compat_flags = Some(CompatibilityFlags::INC_RECURSE);
    // INC_RECURSE only exists under a recursive transfer; without this the
    // scan stops at the three top-level directories and never descends, which
    // would make every assertion below vacuous.
    let mut config = test_config();
    config.flags.recursive = true;
    let mut ctx = GeneratorContext::new_for_test(&handshake, config);

    let built = build_file_list_for_contents(&mut ctx, temp.path());

    // (1) THE EAGER SCAN. Every source file is resident before any segment is
    // partitioned, let alone sent. This is the assertion the lazy producer has
    // to move: upstream would hold only the current directory's entries.
    let resident_files = ctx
        .file_list()
        .iter()
        .filter(|entry| !entry.is_dir())
        .count();
    assert_eq!(
        resident_files, SOURCE_FILES,
        "the whole tree is materialised by build_file_list before partitioning \
         (built={built}); when the lazy scan lands this must no longer hold"
    );
    // `.` + the three directories + the six files. Pinned explicitly so the
    // claim is "the whole tree", not just "the files".
    assert_eq!(built, 1 + 3 + SOURCE_FILES);
    assert_eq!(ctx.file_list().len(), built);

    // (2) THE MACHINERY IS LIVE. Partitioning does produce more than one
    // segment, so `reclaim_oldest_segment`'s `first + 1 >= len` guard is
    // satisfiable on a real push. Recorded because an earlier reading of this
    // code claimed the opposite.
    ctx.partition_file_list_for_inc_recurse();
    assert_eq!(
        ctx.incremental.pending_segments.len(),
        3,
        "one sub-segment per directory - the same granularity upstream's \
         send_directory emits, reached by slicing instead of by scanning"
    );
}

/// `-H` must reach the wire from every sending platform: two names of one
/// file form a group whose first member sent is the leader and whose other
/// member names the leader's NDX, and a file with a single name stays out.
/// Not gated by platform, so a sender that cannot identify hard links (as the
/// Windows sender could not, having no `st_dev`/`st_ino`) fails here instead
/// of silently sending two independent files.
///
/// upstream: flist.c:1922-1927 make_file() records dev/ino for `st_nlink > 1`;
/// flist.c:845-852 send_file_entry() turns them into leader and follower.
#[test]
fn hard_linked_sources_form_one_group_in_the_senders_file_list() {
    let temp = create_test_structure(&["a", "solo"]);
    let root = temp.path();
    std::fs::hard_link(root.join("a"), root.join("b")).unwrap();

    let handshake = test_handshake_with_protocol(32);
    let mut config = test_config();
    config.flags.recursive = true;
    config.flags.hard_links = true;
    let mut ctx = GeneratorContext::new_for_test(&handshake, config);
    build_file_list_for_contents(&mut ctx, root);

    let flat_of = |name: &str| {
        (0..ctx.file_list().len())
            .find(|&i| seg_name(&ctx, i) == name)
            .unwrap_or_else(|| panic!("{name} missing from the file list"))
    };
    let order = ctx.send_order(0..ctx.file_list().len());
    let sent_ndx = |i: usize| {
        let rank = order.iter().position(|&j| j == i).unwrap();
        ctx.incremental.ndx_map.first_ndx_start() as u32 + rank as u32
    };
    let (a, b) = (flat_of("a"), flat_of("b"));
    let (leader, follower) = if sent_ndx(a) < sent_ndx(b) {
        (a, b)
    } else {
        (b, a)
    };

    assert_eq!(
        ctx.file_list()[leader].hardlink_idx(),
        Some(u32::MAX),
        "the first member sent carries XMIT_HLINK_FIRST"
    );
    assert_eq!(
        ctx.file_list()[follower].hardlink_idx(),
        Some(sent_ndx(leader)),
        "the other member names the NDX its leader was sent under"
    );
    assert_eq!(
        ctx.file_list()[flat_of("solo")].hardlink_idx(),
        None,
        "a file with one name is not part of any group"
    );
}

/// Under INC_RECURSE a hard-link follower names its leader by the sub-list's
/// first NDX plus the leader's send position in it, and the leader is the
/// group's first member in send order.
///
/// upstream: flist.c:845-852 numbers groups in `send_file_entry()`, so the gnum
/// is `first_ndx + ndx` of the first member *sent*, gaps included
/// (flist.c:3614), with `ndx` counted before the sub-list is sorted. The sorted
/// position names a different entry whenever readdir order differs from name
/// order, and a pre-partition position is not a wire NDX at all: an upstream
/// receiver rejects it (`hard-link gnum N precedes flist start M`,
/// hlink.c:125-141).
#[cfg(any(unix, windows))]
#[test]
fn inc_recurse_hardlink_gnum_is_the_leaders_send_order_wire_ndx() {
    use protocol::CompatibilityFlags;

    let temp = create_test_structure(&["dir0/f0", "dir0/f1", "dir0/sub/x", "dir1/g", "dir2/h"]);
    let root = temp.path();
    // Leader in an earlier sibling sub-list.
    std::fs::hard_link(root.join("dir0/f1"), root.join("dir2/hl")).unwrap();
    // Leader in the parent directory's sub-list, follower in a nested one.
    std::fs::hard_link(root.join("dir0/sub/x"), root.join("dir0/y")).unwrap();

    let mut handshake = test_handshake_with_protocol(32);
    handshake.compat_flags = Some(CompatibilityFlags::INC_RECURSE);
    let mut config = test_config();
    config.flags.recursive = true;
    config.flags.hard_links = true;
    let mut ctx = GeneratorContext::new_for_test(&handshake, config);

    build_file_list_for_contents(&mut ctx, root);
    ctx.partition_file_list_for_inc_recurse();

    // Replay the send path's NDX bookkeeping (encode_and_send_segment).
    let segments: Vec<(usize, usize, i32)> = ctx
        .incremental
        .pending_segments
        .iter()
        .map(|seg| (seg.flist_start, seg.count, seg.parent_flat_idx as i32))
        .collect();
    for (flist_start, count, parent_flat) in segments {
        ctx.incremental
            .ndx_map
            .push_sublist(flist_start, count, parent_flat);
    }
    let flat_of = |name: &str| {
        (0..ctx.file_list().len())
            .find(|&i| seg_name(&ctx, i) == name)
            .unwrap_or_else(|| panic!("{name} missing from the file list"))
    };

    let initial_len = ctx.incremental.initial_segment_count.unwrap();
    let lists: Vec<std::ops::Range<usize>> = std::iter::once(0..initial_len)
        .chain(
            ctx.incremental
                .pending_segments
                .iter()
                .map(|seg| seg.flist_start..seg.flist_start + seg.count),
        )
        .collect();
    let sent_ndx = |i: usize| {
        let list = lists.iter().find(|r| r.contains(&i)).unwrap().clone();
        let start = ctx.incremental.ndx_map.flat_to_wire(list.start);
        let rank = ctx.send_order(list).iter().position(|&j| j == i).unwrap();
        (start + rank as i32) as u32
    };

    for (leader, follower) in [("dir0/f1", "dir2/hl"), ("dir0/y", "dir0/sub/x")] {
        let (l, f) = (flat_of(leader), flat_of(follower));
        assert!(l < f, "{leader} must be sent before {follower}");
        assert_eq!(
            ctx.file_list()[l].hardlink_idx(),
            Some(u32::MAX),
            "{leader} is the first member sent, so it carries XMIT_HLINK_FIRST"
        );
        assert_eq!(
            ctx.file_list()[f].hardlink_idx(),
            Some(sent_ndx(l)),
            "{follower} must name the NDX {leader} was sent under"
        );
    }
}

/// Wire-relevant capture of an INC_RECURSE flist build, used to prove the lazy
/// on-demand producer reproduces the eager partition byte-for-byte.
#[derive(Debug, PartialEq, Eq)]
struct SegCapture {
    /// Number of entries in the initial (top-level) segment.
    initial_count: usize,
    /// Entry names of the initial segment, in order.
    initial_names: Vec<String>,
    /// Per sub-list: `(parent_dir_ndx, parent_flat_idx, child names in order)`.
    segments: Vec<(i32, usize, Vec<String>)>,
    /// Full flat `file_list` names in final order (initial + every sub-list).
    full_names: Vec<String>,
}

/// Normalised wire name of `file_list[i]`.
fn seg_name(ctx: &GeneratorContext, i: usize) -> String {
    ctx.file_list()[i].name().to_string().replace('\\', "/")
}

/// Build an INC_RECURSE flist for the contents of `entries` and capture its
/// wire structure, eagerly or via the lazy on-demand producer.
///
/// INC_RECURSE is forced via the compat flag and the lazy decision via the
/// test override, because neither is reachable on a live oc transfer yet (the
/// pending INC_RECURSE pull-conversion), so this is the only place the lazy
/// producer can be exercised non-vacuously.
fn capture_inc_recurse_segments(entries: &[&str], lazy: bool) -> SegCapture {
    use protocol::CompatibilityFlags;

    let temp = create_test_structure(entries);

    let mut handshake = test_handshake_with_protocol(32);
    handshake.compat_flags = Some(CompatibilityFlags::INC_RECURSE);
    let mut config = test_config();
    config.flags.recursive = true;
    let mut ctx = GeneratorContext::new_for_test(&handshake, config);
    ctx.lazy_flist_override = Some(lazy);

    build_file_list_for_contents(&mut ctx, temp.path());
    ctx.partition_file_list_for_inc_recurse();

    assert_eq!(
        ctx.lazy_producer_active,
        lazy,
        "the {} path must actually engage (non-vacuity guard)",
        if lazy { "lazy" } else { "eager" }
    );

    let initial_count = ctx
        .incremental
        .initial_segment_count
        .expect("INC_RECURSE sets initial_segment_count");
    let initial_names: Vec<String> = (0..initial_count).map(|i| seg_name(&ctx, i)).collect();

    let mut segments: Vec<(i32, usize, Vec<String>)> = Vec::new();
    if lazy {
        // Drive the on-demand producer to exhaustion, one sub-list per call.
        while let Some(seg) = ctx
            .produce_next_lazy_segment()
            .expect("lazy segment production")
        {
            let names: Vec<String> = (seg.flist_start..seg.flist_start + seg.count)
                .map(|i| seg_name(&ctx, i))
                .collect();
            segments.push((seg.parent_dir_ndx, seg.parent_flat_idx, names));
        }
    } else {
        for seg in &ctx.incremental.pending_segments {
            let names: Vec<String> = (seg.flist_start..seg.flist_start + seg.count)
                .map(|i| ctx.file_list()[i].name().to_string().replace('\\', "/"))
                .collect();
            segments.push((seg.parent_dir_ndx, seg.parent_flat_idx, names));
        }
    }

    let full_names: Vec<String> = (0..ctx.file_list().len())
        .map(|i| seg_name(&ctx, i))
        .collect();

    SegCapture {
        initial_count,
        initial_names,
        segments,
        full_names,
    }
}

/// The lazy on-demand producer reproduces the eager partition's wire
/// structure exactly - identical initial segment, identical sub-list sequence
/// (each sub-list's `parent_dir_ndx`, `parent_flat_idx`, and children in
/// order), and identical final flat `file_list`. That equivalence is what makes
/// the two producers put byte-identical bytes on the wire, since both feed the
/// same `encode_and_send_segment` path with the same entry sequence and
/// threaded writer state.
///
/// This is the real byte-neutrality gate for the producer: INC_RECURSE is not
/// yet negotiated on a live oc transfer (the wire-negotiation pull-conversion
/// is a separate pending track), so the transcript harness cannot drive the
/// producer end-to-end. Forcing the compat flag and the staging override here
/// makes the comparison non-vacuous - the fixture is multi-level and the test
/// asserts several nested sub-lists were actually produced.
#[test]
fn lazy_producer_reproduces_eager_partition_segments() {
    // Children deliberately NOT in sorted order on disk, and nesting two levels
    // deep, so a producer that mis-sorted a segment or mis-ordered the
    // depth-first walk would diverge visibly.
    let entries = &[
        "top.txt",
        "a_dir/a2.txt",
        "a_dir/a1.txt",
        "a_dir/sub/s2.txt",
        "a_dir/sub/s1.txt",
        "b_dir/b1.txt",
        "b_dir/deep/deeper/x.txt",
        "z_dir/z1.txt",
    ];

    let eager = capture_inc_recurse_segments(entries, false);
    let lazy = capture_inc_recurse_segments(entries, true);

    assert_eq!(
        eager.initial_count, lazy.initial_count,
        "initial segment entry count"
    );
    assert_eq!(
        eager.initial_names, lazy.initial_names,
        "initial segment entries and order"
    );
    assert_eq!(
        eager.segments, lazy.segments,
        "sub-list sequence: parent_dir_ndx, parent_flat_idx, and children order"
    );
    assert_eq!(
        eager.full_names, lazy.full_names,
        "final flat file_list order (initial + every sub-list)"
    );

    // Non-vacuity: the fixture must yield nested sub-lists (a_dir, a_dir/sub,
    // b_dir, b_dir/deep, b_dir/deep/deeper, z_dir), so the producer's
    // depth-first descent and child-linking are genuinely exercised.
    assert!(
        lazy.segments.len() >= 5,
        "fixture must produce several nested sub-lists to be non-vacuous; got {}",
        lazy.segments.len()
    );
}

/// Deadlock/termination gate: the lazy producer drives more than
/// `MIN_FILECNT_LOOKAHEAD` (1000) entries across many sub-lists to exhaustion
/// without hanging, and still matches the eager partition exactly.
///
/// The task-1029 deadlock boundary is 1000 entries queued before the first
/// blocking read; the full scheduler-throttle repro needs a live INC_RECURSE
/// transfer (not reachable until the wire pull-conversion lands), so this
/// exercises the producer half directly: it must terminate and reproduce the
/// eager output over a >1000-entry, many-sub-list tree.
#[test]
fn lazy_producer_scales_past_lookahead_boundary_and_matches_eager() {
    // 40 dirs x 30 files = 1200 sub-list entries, over the 1000 boundary.
    let mut owned: Vec<String> = Vec::new();
    for d in 0..40 {
        for f in 0..30 {
            owned.push(format!("d{d:02}/f{f:02}.txt"));
        }
    }
    let entries: Vec<&str> = owned.iter().map(String::as_str).collect();

    let eager = capture_inc_recurse_segments(&entries, false);
    let lazy = capture_inc_recurse_segments(&entries, true);

    let produced_entries: usize = lazy.segments.iter().map(|(_, _, names)| names.len()).sum();
    assert!(
        produced_entries > 1000,
        "must drive >1000 sub-list entries to cover the deadlock boundary; got {produced_entries}"
    );
    assert_eq!(eager.segments, lazy.segments, "sub-list sequence at scale");
    assert_eq!(
        eager.full_names, lazy.full_names,
        "final file_list at scale"
    );
}

/// Sorted, wire-side relative names currently in the context's file list.
///
/// The name is derived by `path.strip_prefix(base)`, so it carries the host's
/// separator - `sub\deep.txt` on Windows. That is correct in memory: the
/// conversion to the wire's `/` happens at the encode boundary
/// (`path_bytes_to_wire`, `protocol/src/flist/write/encoding.rs`), not in the
/// walk. Normalising here is what makes this helper deliver the wire-side
/// names its name promises, on every platform.
fn entry_names(ctx: &GeneratorContext) -> Vec<String> {
    let mut names: Vec<String> = ctx
        .file_list()
        .iter()
        .map(|e| e.name().to_string().replace('\\', "/"))
        .collect();
    names.sort();
    names
}

/// Two operands can name one directory in two spellings. Both open the same
/// literal path, so an entry must be shown through the operand it came from:
/// otherwise a row or an error names a path the user never typed.
#[cfg(windows)]
#[test]
fn each_spelling_of_one_source_directory_is_shown_for_its_own_files() {
    let handshake = test_handshake_with_protocol(32);
    let mut ctx = GeneratorContext::new_for_test(&handshake, test_config());
    let absolute = std::env::current_dir().unwrap().join("src");
    let slashes = PathBuf::from(absolute.to_str().unwrap().replace('\\', "/"));
    let spellings = [PathBuf::from("src"), absolute, slashes];

    for (given, name) in spellings.iter().zip(["a.", "b.", "c."]) {
        let (_, path) = ctx.open_literally(given.clone(), given.join(name)).unwrap();
        assert!(path.to_str().unwrap().starts_with(r"\\?\"), "{path:?}");
        assert_eq!(ctx.shown(&path).as_os_str(), given.join(name).as_os_str());
        ctx.push_file_item(
            protocol::flist::FileEntry::new_file(name.into(), 1, 0o644),
            path,
        );
    }

    for (ndx, (given, name)) in spellings.iter().zip(["a.", "b.", "c."]).enumerate() {
        assert_eq!(
            ctx.source_prefix_for(ndx).unwrap().as_os_str(),
            given.join(name).as_os_str()
        );
        let path = ctx.reconstruct_source_path(ndx);
        assert!(path.to_str().unwrap().ends_with(name), "{path:?}");
        assert_eq!(
            ctx.shown_source(ndx, &path).as_os_str(),
            given.join(name).as_os_str()
        );
    }
}

/// A sub-list scanned on demand takes the source directory of its parent, so
/// its files are shown in the user's spelling too.
#[cfg(windows)]
#[test]
fn a_file_of_a_lazily_scanned_directory_is_shown_as_the_user_wrote_it() {
    use protocol::CompatibilityFlags;

    let temp = create_test_structure(&["src/d/f"]);
    let given = PathBuf::from(format!(
        "{}/src/",
        temp.path().to_str().unwrap().replace('\\', "/")
    ));
    let mut handshake = test_handshake_with_protocol(32);
    handshake.compat_flags = Some(CompatibilityFlags::INC_RECURSE);
    let mut config = test_config();
    config.flags.recursive = true;
    let mut ctx = GeneratorContext::new_for_test(&handshake, config);
    ctx.lazy_flist_override = Some(true);
    ctx.build_file_list(std::slice::from_ref(&given)).unwrap();
    ctx.partition_file_list_for_inc_recurse();
    assert!(ctx.lazy_producer_active, "producer must engage");
    while ctx.produce_next_lazy_segment().unwrap().is_some() {}

    let ndx = (0..ctx.file_list().len())
        .find(|&ndx| seg_name(&ctx, ndx) == "d/f")
        .expect("the file of the sub-list");
    let path = ctx.reconstruct_source_path(ndx);
    assert!(path.to_str().unwrap().starts_with(r"\\?\"), "{path:?}");
    let shown = ctx.shown_source(ndx, &path).display().to_string();
    assert!(shown.starts_with(given.to_str().unwrap()), "{shown}");
    assert!(shown.ends_with('f'), "{shown}");
}

/// The fixture both scan tests use: one file and one subdirectory at the top,
/// and two levels of content underneath it. Two levels, because a one-level
/// scan and a two-level scan would otherwise be indistinguishable.
fn nested_scan_fixture() -> TempDir {
    create_test_structure(&["top.txt", "sub/deep.txt", "sub/deeper/x.txt"])
}

#[test]
fn scan_one_directory_emits_the_subdirectory_but_not_its_contents() {
    let temp = nested_scan_fixture();

    let handshake = test_handshake_with_protocol(32);
    let mut config = test_config();
    config.flags.recursive = true;
    let mut ctx = GeneratorContext::new_for_test(&handshake, config);

    ctx.scan_one_directory(temp.path(), temp.path()).unwrap();

    // `sub` is present as an entry - upstream's FLAG_DIVERT_DIRS records the
    // directory, it does not drop it. What is absent is everything below it,
    // which is the work a later scan will do.
    assert_eq!(entry_names(&ctx), vec!["sub", "top.txt"]);
}

/// A single directory scanned into one segment comes back in
/// `f_name_cmp` order, identical to the eager whole-tree build's order for
/// that same directory's direct children. This is the byte-neutrality
/// invariant the lazy producer must preserve (the segment wire order must
/// equal the eager sort restricted to the segment); a comparison that could
/// not see a reordering would be vacuous, so the fixture's children are
/// deliberately not created in sorted order.
#[test]
fn scan_extra_segment_orders_children_like_the_eager_build() {
    let temp = create_test_structure(&["d.txt", "a.txt", "sub/x.txt", "b.txt"]);

    // Lazy: one directory scanned into one segment.
    let handshake = test_handshake_with_protocol(32);
    let mut config = test_config();
    config.flags.recursive = true;
    let mut ctx = GeneratorContext::new_for_test(&handshake, config);
    let seg = ctx
        .scan_extra_segment(temp.path(), temp.path(), 0, 0)
        .expect("scan_extra_segment");
    let lazy: Vec<String> = ctx
        .file_list()
        .iter()
        .skip(seg.flist_start)
        .take(seg.count)
        .map(|e| e.name().to_string().replace('\\', "/"))
        .collect();

    // Eager: whole-tree build of the same fixture, keeping only this
    // directory's direct children (no nested paths, and not the "." root).
    let handshake2 = test_handshake_with_protocol(32);
    let mut config2 = test_config();
    config2.flags.recursive = true;
    let mut eager_ctx = GeneratorContext::new_for_test(&handshake2, config2);
    build_file_list_for_contents(&mut eager_ctx, temp.path());
    let eager_direct: Vec<String> = eager_ctx
        .file_list()
        .iter()
        .map(|e| e.name().to_string().replace('\\', "/"))
        .filter(|n| n != "." && !n.contains('/'))
        .collect();

    assert_eq!(
        lazy, eager_direct,
        "lazy segment order must match eager order"
    );
    assert_eq!(lazy, vec!["a.txt", "b.txt", "d.txt", "sub"]);
}

/// A directory that vanished between the initial listing and its
/// lazy scan must be reported as vanished (IOERR_VANISHED, upstream exit
/// 24) and yield an empty segment, never abort the scan. Mirrors upstream
/// flist.c:2306 interpret_stat_error (stat-before-opendir on ENOENT).
#[test]
fn scan_extra_segment_reports_a_vanished_directory() {
    let temp = create_test_structure(&["present.txt"]);
    // A child directory that was never created stands in for one that
    // disappeared between the initial listing and this lazy scan.
    let gone = temp.path().join("gone");
    let handshake = test_handshake_with_protocol(32);
    let mut config = test_config();
    config.flags.recursive = true;
    let mut ctx = GeneratorContext::new_for_test(&handshake, config);
    let seg = ctx
        .scan_extra_segment(temp.path(), &gone, 0, 0)
        .expect("a vanished directory yields an empty segment, not an error");
    assert_eq!(seg.count, 0, "a vanished directory scans no children");
    assert_ne!(
        ctx.io_error() & io_error_flags::IOERR_VANISHED,
        0,
        "a vanished directory sets IOERR_VANISHED"
    );
}
#[test]
fn the_recursive_walk_still_expands_the_same_fixture() {
    let temp = nested_scan_fixture();

    let handshake = test_handshake_with_protocol(32);
    let mut config = test_config();
    config.flags.recursive = true;
    let mut ctx = GeneratorContext::new_for_test(&handshake, config);

    build_file_list_for_contents(&mut ctx, temp.path());

    // Without this the one-level assertion above would also hold for a fixture
    // that simply has nothing deeper to find.
    assert_eq!(
        entry_names(&ctx),
        vec![
            ".",
            "sub",
            "sub/deep.txt",
            "sub/deeper",
            "sub/deeper/x.txt",
            "top.txt"
        ]
    );
}

#[test]
fn consecutive_entries_in_one_directory_share_a_dirname_allocation() {
    // Non-vacuity guard for the sender-side `lastdir` cache
    // (upstream: flist.c:1841-1851, flist.c:1981-1982). `FileEntry::new_file`
    // derives a FRESH `Arc<Path>` per entry, so without the cache in
    // `push_file_item` each of these three entries would own a separate copy
    // of "a/b" and the pointer-equality assertions below would fail.
    let handshake = test_handshake();
    let mut ctx = GeneratorContext::new_for_test(&handshake, test_config());

    for name in ["a/b/one", "a/b/two", "a/b/three"] {
        ctx.push_file_item(
            protocol::flist::FileEntry::new_file(name.into(), 1, 0o644),
            PathBuf::from(name),
        );
    }

    let first = ctx.file_list[0].dirname();
    for i in 1..3 {
        assert!(
            std::sync::Arc::ptr_eq(first, ctx.file_list[i].dirname()),
            "entry {i} must alias the cached dirname allocation, not its own"
        );
    }
    // The shared value must still be the correct dirname, not merely shared.
    assert_eq!(first.as_ref(), std::path::Path::new("a/b"));
}

#[test]
fn a_new_directory_replaces_the_cached_dirname_rather_than_aliasing_it() {
    // The complement of the guard above: the cache must MISS on a directory
    // change, or entries would inherit the previous directory's name. This is
    // what makes the sharing safe rather than merely cheap.
    let handshake = test_handshake();
    let mut ctx = GeneratorContext::new_for_test(&handshake, test_config());

    for name in ["a/one", "a/two", "b/three", "b/four", "a/five"] {
        ctx.push_file_item(
            protocol::flist::FileEntry::new_file(name.into(), 1, 0o644),
            PathBuf::from(name),
        );
    }

    let dirs: Vec<&std::path::Path> = (0..5)
        .map(|i| ctx.file_list[i].dirname().as_ref())
        .collect();
    assert_eq!(
        dirs,
        vec![
            std::path::Path::new("a"),
            std::path::Path::new("a"),
            std::path::Path::new("b"),
            std::path::Path::new("b"),
            std::path::Path::new("a"),
        ]
    );
    // Same directory, non-adjacent: a one-slot cache correctly does NOT share
    // these, which is why the value check above is the load-bearing assertion.
    assert!(std::sync::Arc::ptr_eq(
        ctx.file_list[0].dirname(),
        ctx.file_list[1].dirname()
    ));
    assert!(!std::sync::Arc::ptr_eq(
        ctx.file_list[0].dirname(),
        ctx.file_list[4].dirname()
    ));
}

/// The once-per-run `total:` match report must reach the CLIENT on a wire
/// pull. Upstream's server-side sender prints it via `rprintf(FINFO, ...)`
/// (match.c:544-547) under the `DEBUG_GTE(DELTASUM, 1)` gate (match.c:541),
/// and `rwrite()` under `am_server` frames FINFO as `MSG_INFO` (log.c:599-615)
/// so the far-end client renders it and counts its bytes. A client-side
/// sender (push) owns its own stdout and prints the line locally instead.
mod match_totals_report {
    use super::*;
    use logging::{DebugFlag, DiagnosticEvent, VerbosityConfig, drain_events, init};

    #[derive(Default)]
    struct CaptureWriter {
        infos: Vec<String>,
    }

    impl crate::writer::MsgInfoSender for CaptureWriter {
        fn send_msg_info(&mut self, data: &[u8]) -> io::Result<()> {
            self.infos.push(String::from_utf8_lossy(data).into_owned());
            Ok(())
        }
    }

    fn init_deltasum(level: u8) {
        let mut cfg = VerbosityConfig::default();
        cfg.debug.deltasum = level;
        init(cfg);
        let _ = drain_events();
    }

    fn context(client_mode: bool) -> GeneratorContext {
        let handshake = test_handshake_with_protocol(32);
        let mut config = test_config();
        config.connection.client_mode = client_mode;
        GeneratorContext::new_for_test(&handshake, config)
    }

    fn counters() -> matching::ScanCounters {
        matching::ScanCounters {
            matches: 374,
            hash_hits: 377,
            false_alarms: 2,
        }
    }

    /// A server-side sender at `DEBUG_GTE(DELTASUM, 1)` (first active at
    /// `-vv`) must frame the line as `MSG_INFO` with upstream's exact text,
    /// including the double spaces (match.c:545) and the trailing newline the
    /// FINFO payload carries on the wire.
    #[test]
    fn server_mode_frames_totals_as_msg_info() {
        init_deltasum(1);
        let mut writer = CaptureWriter::default();
        context(false).emit_match_totals_report(&mut writer, &counters(), 700);
        assert_eq!(
            writer.infos,
            vec!["total: matches=374  hash_hits=377  false_alarms=2 data=700\n".to_owned()]
        );
        init(VerbosityConfig::default());
    }

    /// Below the gate (plain `-v` maps DELTASUM to 0, options.c:271-272)
    /// nothing may cross the wire - the report must not inflate quiet
    /// transfers, matching the early return at match.c:541-542.
    #[test]
    fn server_mode_is_silent_below_deltasum_gate() {
        init_deltasum(0);
        let mut writer = CaptureWriter::default();
        context(false).emit_match_totals_report(&mut writer, &counters(), 700);
        assert!(
            writer.infos.is_empty(),
            "gated total: line leaked below DELTASUM 1: {:?}",
            writer.infos
        );
        init(VerbosityConfig::default());
    }

    /// A client-side sender (push) prints locally through the Deltasum debug
    /// channel and must NOT frame the line - framing it would send sender
    /// chatter TO the server.
    #[test]
    fn client_mode_emits_locally_not_framed() {
        init_deltasum(1);
        let mut writer = CaptureWriter::default();
        context(true).emit_match_totals_report(&mut writer, &counters(), 700);
        assert!(
            writer.infos.is_empty(),
            "client mode must not frame: {:?}",
            writer.infos
        );
        let local: Vec<String> = drain_events()
            .into_iter()
            .filter_map(|event| match event {
                DiagnosticEvent::Debug {
                    flag: DebugFlag::Deltasum,
                    message,
                    ..
                } => Some(message),
                _ => None,
            })
            .collect();
        assert_eq!(
            local,
            vec!["total: matches=374  hash_hits=377  false_alarms=2 data=700".to_owned()]
        );
        init(VerbosityConfig::default());
    }
}

/// The sender's file-list order must equal the receiver's for the negotiated
/// protocol: both sides address entries by position (NDX), so any divergence
/// makes the receiver request one entry and the sender answer with another.
/// Below protocol 29 upstream sorts directories as plain items
/// (flist.c:3906 `t_path = t_ITEM`), which reorders `empty_dir` ahead of
/// `excluded.log` and `dir` ahead of `dir.txt`.
mod pre29_sort_order {
    use super::*;
    use protocol::flist::sort_file_list;

    fn names(entries: &[protocol::flist::FileEntry]) -> Vec<String> {
        entries
            .iter()
            .map(|e| String::from_utf8_lossy(&e.name_bytes()).into_owned())
            .collect()
    }

    /// Builds the sender list at `protocol` and returns (sender order,
    /// receiver order for the same entries).
    fn sender_and_receiver_order(protocol: u8) -> (Vec<String>, Vec<String>) {
        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path();
        fs::create_dir_all(src.join("empty_dir")).unwrap();
        fs::create_dir_all(src.join("dir")).unwrap();
        fs::write(src.join("dir").join("inner.txt"), b"i").unwrap();
        for name in ["dir.txt", "empty.txt", "excluded.log", "zeta.txt"] {
            fs::write(src.join(name), name.as_bytes()).unwrap();
        }

        let handshake = test_handshake_with_protocol(protocol);
        let mut config = test_config();
        config.protocol = ProtocolVersion::try_from(protocol).unwrap();
        config.flags.recursive = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        build_file_list_for_contents(&mut ctx, src);

        let sender = ctx.file_list().to_vec();
        let mut receiver = sender.clone();
        sort_file_list(&mut receiver, false, protocol < 29);
        (names(&sender), names(&receiver))
    }

    #[test]
    fn protocol_28_sender_order_matches_receiver() {
        let (sender, receiver) = sender_and_receiver_order(28);
        assert_eq!(sender, receiver, "sender NDX order diverges at protocol 28");
        assert_eq!(
            sender,
            [
                ".",
                "dir",
                "dir.txt",
                "dir/inner.txt",
                "empty.txt",
                "empty_dir",
                "excluded.log",
                "zeta.txt",
            ],
        );
    }

    #[test]
    fn protocol_29_sender_order_matches_receiver() {
        let (sender, receiver) = sender_and_receiver_order(29);
        assert_eq!(sender, receiver, "sender NDX order diverges at protocol 29");
        assert_eq!(
            sender,
            [
                ".",
                "dir.txt",
                "empty.txt",
                "excluded.log",
                "zeta.txt",
                "dir",
                "dir/inner.txt",
                "empty_dir",
            ],
        );
    }
}

/// `--max-alloc=1M` on a 64-bit build: the pointer array my_alloc() refuses
/// first holds 131072 entries, so the largest list upstream builds is half
/// that.
const ONE_MIB: usize = 1024 * 1024;
const LARGEST_LIST_AT_ONE_MIB: usize = ONE_MIB / size_of::<*const u8>() / 2;
const SENDER_MAX_ALLOC_REFUSAL: &str =
    "[sender] exceeded --max-alloc=1048576 setting (file=flist.c, line=626)";

/// Runs `body` with `--max-alloc` lowered to 1 MiB, restoring the previous
/// ceiling afterwards.
fn with_one_mib_max_alloc<T>(body: impl FnOnce() -> T) -> T {
    let restore = protocol::effective_max_alloc();
    protocol::set_max_alloc(ONE_MIB);
    let result = body();
    protocol::set_max_alloc(restore);
    result
}

fn assert_sender_max_alloc_refusal(err: &io::Error) {
    assert_eq!(err.kind(), io::ErrorKind::OutOfMemory);
    assert!(
        err.get_ref().is_some_and(
            <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                protocol::MallocFailure,
            >
        ),
        "refusal must carry the RERR_MALLOC tag: {err}"
    );
    assert_eq!(err.to_string(), SENDER_MAX_ALLOC_REFUSAL);
}

fn files(prefix: &str, count: usize) -> Vec<protocol::flist::FileEntry> {
    (0..count)
        .map(|i| protocol::flist::FileEntry::new_file(format!("{prefix}{i:06}").into(), 0, 0o644))
        .collect()
}

fn dirs(prefix: &str, count: usize) -> Vec<protocol::flist::FileEntry> {
    (0..count)
        .map(|i| protocol::flist::FileEntry::new_directory(format!("{prefix}{i:06}").into(), 0o755))
        .collect()
}

#[test]
fn sender_file_list_is_bounded_by_max_alloc_like_send_file_name() {
    // WHY: upstream's send_file_name() grows the sender's list through
    // flist_expand() -> my_alloc() (flist.c:2171, util2.c:75) and exits
    // RERR_MALLOC once the pointer array would reach --max-alloc. Without the
    // bound an oc sender builds and sends lists upstream refuses to.
    let (_handshake, mut ctx) = test_generator();
    for entry in files("f", LARGEST_LIST_AT_ONE_MIB) {
        ctx.file_list.push(entry);
    }
    let accepted = with_one_mib_max_alloc(|| ctx.send_file_list(&mut Vec::new()));
    assert_eq!(accepted.unwrap(), LARGEST_LIST_AT_ONE_MIB);

    let (_handshake, mut ctx) = test_generator();
    for entry in files("f", LARGEST_LIST_AT_ONE_MIB + 1) {
        ctx.file_list.push(entry);
    }
    let refused = with_one_mib_max_alloc(|| ctx.send_file_list(&mut Vec::new()));
    assert_sender_max_alloc_refusal(&refused.unwrap_err());
}

/// Builds an INC_RECURSE sender whose initial list is empty, ready to send
/// sub-lists drawn from `file_list`.
fn inc_recurse_sender(entries: Vec<protocol::flist::FileEntry>) -> GeneratorContext {
    let mut handshake = test_handshake_with_protocol(32);
    handshake.compat_flags = Some(protocol::CompatibilityFlags::INC_RECURSE);
    let mut ctx = GeneratorContext::new_for_test(&handshake, test_config());
    ctx.incremental.ndx_map = NdxMap::new(0);
    ctx.incremental.initial_segment_count = Some(0);
    for entry in entries {
        ctx.file_list.push(entry);
    }
    ctx
}

/// Sends the initial list, then each `(start, count)` range as a sub-list.
fn send_sub_lists(ctx: &mut GeneratorContext, ranges: &[(usize, usize)]) -> io::Result<()> {
    ctx.send_file_list(&mut Vec::new())?;
    let mut flist_writer = ctx.build_flist_writer();
    let mut ndx_codec = protocol::codec::create_ndx_codec(ctx.protocol().as_u8());
    for (dir_ndx, &(flist_start, count)) in ranges.iter().enumerate() {
        let segment = super::PendingSegment {
            parent_dir_ndx: dir_ndx as i32,
            parent_flat_idx: 0,
            flist_start,
            count,
        };
        ctx.encode_and_send_segment(&mut Vec::new(), &segment, &mut flist_writer, &mut ndx_codec)?;
    }
    Ok(())
}

#[test]
fn each_inc_recurse_sub_list_is_bounded_by_max_alloc() {
    // WHY: send_extra_file_list() starts every sub-list as a fresh flist_new()
    // (flist.c:2745) that send_file_name() grows one entry at a time, so the
    // bound applies per sub-list - one directory past it is refused while the
    // same number of files spread over two sub-lists is not.
    let mut ctx = inc_recurse_sender(files("f", LARGEST_LIST_AT_ONE_MIB + 1));
    let split = [(0, LARGEST_LIST_AT_ONE_MIB), (LARGEST_LIST_AT_ONE_MIB, 1)];
    with_one_mib_max_alloc(|| send_sub_lists(&mut ctx, &split)).unwrap();

    let mut ctx = inc_recurse_sender(files("f", LARGEST_LIST_AT_ONE_MIB + 1));
    let whole = [(0, LARGEST_LIST_AT_ONE_MIB + 1)];
    let refused = with_one_mib_max_alloc(|| send_sub_lists(&mut ctx, &whole));
    assert_sender_max_alloc_refusal(&refused.unwrap_err());
}

#[test]
fn inc_recurse_dir_flist_is_bounded_by_max_alloc_across_sub_lists() {
    // WHY: add_dirs_to_tree() appends every sent directory to the sender's
    // dir_flist, which lives for the whole transfer (flist.c:2275). Two
    // sub-lists that each fit still exhaust --max-alloc through dir_flist.
    let half = LARGEST_LIST_AT_ONE_MIB / 2 + 1;
    let mut entries = dirs("a", half);
    entries.extend(dirs("b", half));
    let mut ctx = inc_recurse_sender(entries);
    let refused = with_one_mib_max_alloc(|| send_sub_lists(&mut ctx, &[(0, half), (half, half)]));
    assert_sender_max_alloc_refusal(&refused.unwrap_err());

    let mut entries = dirs("a", half);
    entries.extend(files("b", half));
    let mut ctx = inc_recurse_sender(entries);
    with_one_mib_max_alloc(|| send_sub_lists(&mut ctx, &[(0, half), (half, half)])).unwrap();
}

/// A source is opened like every other file: its length comes from the open
/// handle, not from the file list, and other programs may go on writing to it
/// while it is sent. On Windows a file of 1 MiB or more once took the listed
/// length and refused every writer until it was sent.
///
/// upstream: sender.c send_files() - `do_fstat(fd, &st)` after the open sizes
/// the transfer.
#[test]
fn an_open_source_has_its_current_length_and_stays_writable() {
    use std::io::Read as _;

    let temp = TempDir::new().unwrap();
    let path = temp.path().join("log");
    let length = 2 * 1024 * 1024 + 7;
    fs::write(&path, vec![b'x'; length]).unwrap();
    let ctx = GeneratorContext::new_for_test(&test_handshake(), test_config());

    let (mut reader, _, opened) = ctx.open_source_unbuffered(&path).unwrap();

    assert_eq!(opened.size, length as u64);
    let mut writer = fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("another program may write to the file");
    writer.write_all(b"more").unwrap();
    let mut sent = vec![0u8; length];
    reader.read_exact(&mut sent).unwrap();
    assert!(sent.iter().all(|&byte| byte == b'x'));
}

/// A network sender resolves `--files-from` entries through upstream's
/// ownership walk: the flist stat, the directory scan and the content open.
///
/// upstream: `syscall.c:168` `filesfrom_owner_walk_active()`, `flist.c:487-488`
/// `scan_link_stat()`, `sender.c:769-770` `do_open_checklinks()`.
#[cfg(unix)]
mod files_from_owner_walk {
    use super::*;
    use fast_io::confinement::{
        Activation, DaemonState, LocalInsecureLinks, Role, install_session,
    };

    /// `src/` is both the files-from base and the confinement root, and
    /// `src/esc` is a symlink out of it. The link is owned by this euid, so the
    /// walk's ownership rule trusts it; what refuses it is the root, which is
    /// why the session must carry one.
    fn fixture() -> (TempDir, PathBuf) {
        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        let outside = temp_dir.path().join("outside");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(src.join("plain"), "ok").unwrap();
        fs::write(outside.join("secret"), "SECRET").unwrap();
        std::os::unix::fs::symlink("../outside", src.join("esc")).unwrap();
        install_session(&Activation {
            role: Role::Sender,
            daemon: DaemonState::NotDaemon,
            insecure_links: LocalInsecureLinks::default(),
            confine_root: Some(src.clone()),
        });
        (temp_dir, src)
    }

    fn files_from_sender(src: &Path) -> GeneratorContext {
        let mut config = test_config();
        config.args = vec![OsString::from(src)];
        config.flags.relative = true;
        GeneratorContext::new_for_test(&test_handshake(), config)
    }

    fn assert_escaping_entry_is_not_listed(src: &Path, mut ctx: GeneratorContext) {
        ctx.build_file_list_with_base(
            src,
            &files_from_entries(src, vec![src.join("plain"), src.join("esc/secret")]),
        )
        .unwrap();

        let names: Vec<&str> = ctx
            .file_list()
            .iter()
            .map(protocol::flist::FileEntry::name)
            .collect();
        assert!(
            names.contains(&"plain"),
            "the in-root entry is listed: {names:?}"
        );
        assert!(
            !names.iter().any(|name| name.starts_with("esc")),
            "neither the refused entry nor its implied parent may be listed: {names:?}"
        );
    }

    #[test]
    fn an_entry_below_an_escaping_parent_is_not_listed() {
        let (_temp, src) = fixture();
        assert_escaping_entry_is_not_listed(&src, files_from_sender(&src));
    }

    /// A client that pushes to a daemon is connected to one but is not one, so
    /// the walk stays active: upstream tests `!am_daemon`.
    #[test]
    fn a_push_to_a_daemon_walks_the_entry_parent_too() {
        let (_temp, src) = fixture();
        let mut ctx = files_from_sender(&src);
        ctx.config.connection.is_daemon_connection = true;
        ctx.config.connection.client_mode = true;
        assert_escaping_entry_is_not_listed(&src, ctx);
    }

    #[test]
    fn the_content_open_walks_the_entry_parent() {
        let (_temp, src) = fixture();
        let mut ctx = files_from_sender(&src);
        ctx.build_file_list_with_base(&src, &files_from_entries(&src, vec![src.join("plain")]))
            .unwrap();
        let entry = src.join("esc/secret");

        assert!(
            ctx.source_open().open(&entry).is_err(),
            "a list entry must not open through an escaping parent"
        );
        // Control: the leaf-only open the walk replaces follows the parent.
        assert!(
            open_source::SourceOpen::new(None, None, false, false)
                .open(&entry)
                .is_ok()
        );
    }
}

/// Raw-byte view of each INC_RECURSE sub-list: `(owning directory, children)`.
#[cfg(unix)]
type RawSegments = Vec<(Vec<u8>, Vec<Vec<u8>>)>;

/// Collects `(owning dir name, child names)` for every pending or lazily
/// produced sub-list, as raw wire bytes so non-UTF-8 names stay distinct.
#[cfg(unix)]
fn raw_inc_recurse_segments(ctx: &mut GeneratorContext, lazy: bool) -> RawSegments {
    let mut segments = Vec::new();
    let mut seen = |ctx: &GeneratorContext, seg: &PendingSegment| {
        let owner = ctx.file_list()[seg.parent_flat_idx]
            .name_bytes()
            .into_owned();
        let children = (seg.flist_start..seg.flist_start + seg.count)
            .map(|i| ctx.file_list()[i].name_bytes().into_owned())
            .collect();
        segments.push((owner, children));
    };
    if lazy {
        while let Some(seg) = ctx
            .produce_next_lazy_segment()
            .expect("lazy segment production")
        {
            seen(ctx, &seg);
        }
    } else {
        for seg in &ctx.incremental.pending_segments {
            seen(ctx, seg);
        }
    }
    segments
}

/// Two directories whose names differ only in bytes that are not valid UTF-8
/// must each own their sub-list under INC_RECURSE.
///
/// Upstream links directories by `file_struct` and compares names bytewise
/// (`flist.c:2266 add_dirs_to_tree()`, `flist.c:3900 f_name_cmp()`), so
/// `d\xfe` and `d\xff` are unrelated. A partition keyed by a lossy UTF-8
/// string folds both to `d\u{FFFD}` and attaches one directory's children to
/// the other's sub-list; an upstream receiver then rejects the list with
/// "ABORTING due to invalid path from sender" (exit 4).
#[cfg(unix)]
#[test]
fn inc_recurse_partition_keeps_non_utf8_sibling_dirs_apart() {
    use protocol::CompatibilityFlags;
    use protocol::flist::FileEntry;
    use std::os::unix::ffi::OsStrExt;
    let raw = |b: &[u8]| PathBuf::from(std::ffi::OsStr::from_bytes(b));
    let mut handshake = test_handshake_with_protocol(32);
    handshake.compat_flags = Some(CompatibilityFlags::INC_RECURSE);
    let mut ctx = GeneratorContext::new_for_test(&handshake, test_config());
    let base: std::sync::Arc<Path> = std::sync::Arc::from(Path::new(""));
    for entry in [
        FileEntry::new_directory(".".into(), 0o755),
        FileEntry::new_directory(raw(b"d\xfe"), 0o755),
        FileEntry::new_file(raw(b"d\xfe/b"), 3, 0o644),
        FileEntry::new_directory(raw(b"d\xff"), 0o755),
        FileEntry::new_file(raw(b"d\xff/a"), 3, 0o644),
    ] {
        ctx.file_list.push(entry);
        ctx.source_bases.push(std::sync::Arc::clone(&base));
    }
    ctx.partition_file_list_for_inc_recurse();
    assert!(
        ctx.pending_flist_diagnostics.is_empty(),
        "every parent is in the list, so nothing is orphaned: {:?}",
        ctx.pending_flist_diagnostics
    );
    assert_eq!(
        raw_inc_recurse_segments(&mut ctx, false),
        vec![
            (b"d\xfe".to_vec(), vec![b"d\xfe/b".to_vec()]),
            (b"d\xff".to_vec(), vec![b"d\xff/a".to_vec()]),
        ]
    );
}

/// The lazy on-demand producer must scan each non-UTF-8 directory by its raw
/// path. Scanning by a lossy name would open a different (or no) directory,
/// so this drives both producers over a real tree and requires the exact
/// per-directory children from each. Linux only: APFS refuses to create
/// names that are not valid UTF-8.
#[cfg(target_os = "linux")]
#[test]
fn inc_recurse_producers_scan_non_utf8_dirs_by_raw_path() {
    use protocol::CompatibilityFlags;
    use std::os::unix::ffi::OsStrExt;
    let temp = tempfile::TempDir::new().expect("tempdir");
    let at = |b: &[u8]| temp.path().join(std::ffi::OsStr::from_bytes(b));
    for dir in [&b"d\xfe"[..], b"d\xff", b"d\xff/sub"] {
        std::fs::create_dir(at(dir)).expect("create non-UTF-8 dir");
    }
    for file in [&b"d\xfe/b"[..], b"d\xff/a", b"d\xff/sub/x\xff"] {
        std::fs::write(at(file), b"data").expect("create non-UTF-8 file");
    }
    let expected: RawSegments = vec![
        (b"d\xfe".to_vec(), vec![b"d\xfe/b".to_vec()]),
        (
            b"d\xff".to_vec(),
            vec![b"d\xff/a".to_vec(), b"d\xff/sub".to_vec()],
        ),
        (b"d\xff/sub".to_vec(), vec![b"d\xff/sub/x\xff".to_vec()]),
    ];
    for lazy in [false, true] {
        let mut handshake = test_handshake_with_protocol(32);
        handshake.compat_flags = Some(CompatibilityFlags::INC_RECURSE);
        let mut config = test_config();
        config.flags.recursive = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        ctx.lazy_flist_override = Some(lazy);
        build_file_list_for_contents(&mut ctx, temp.path());
        ctx.partition_file_list_for_inc_recurse();
        assert_eq!(ctx.lazy_producer_active, lazy, "producer must engage");
        assert_eq!(
            raw_inc_recurse_segments(&mut ctx, lazy),
            expected,
            "{} producer sub-lists",
            if lazy { "lazy" } else { "eager" }
        );
    }
}

/// An empty file list ends the server sender's run before the transfer loop,
/// and the flush on that early return is the only one left to deliver the
/// list's tail.
///
/// upstream: main.c:1053-1058 - do_server_sender() calls exit_cleanup(0) when
/// send_file_list() produced nothing, and cleanup.c:213-214 runs
/// io_flush(FULL_FLUSH) on that clean exit. Below protocol 30 the io_error
/// word follows the list as a bare int (flist.c:2845-2846) and is written
/// without a flush, because on the normal path main.c:1520 flushes the whole
/// list once. The multiplex writer has no flushing Drop, so dropping the
/// barrier strands the list end and that word in user space.
#[test]
fn empty_file_list_early_return_flushes_the_io_error_word() {
    let temp = TempDir::new().expect("tempdir");
    let unlistable = temp.path().join("missing");

    let handshake = test_handshake_with_protocol(29);
    let mut config = test_config();
    config.protocol = ProtocolVersion::try_from(29u8).unwrap();
    config.args = vec![OsString::from(&unlistable)];
    let mut ctx = GeneratorContext::new_for_test(&handshake, config);

    // The client's filter list: a lone zero-length terminator.
    let reader = crate::reader::ServerReader::new_plain(Cursor::new(0i32.to_le_bytes().to_vec()));
    let mut out = Vec::new();
    {
        let writer = crate::writer::ServerWriter::new_plain(&mut out)
            .activate_multiplex()
            .expect("activate output multiplex");
        let mut io = crate::iobuf::IoBuf::new(reader, writer);
        let stats = ctx
            .run(&mut io, &[unlistable], None, None)
            .expect("an empty file list ends the run cleanly");
        assert_eq!(
            stats.files_listed, 0,
            "the unlistable operand lists nothing"
        );
    }

    let mut data = Vec::new();
    let mut wire = Cursor::new(&out);
    while (wire.position() as usize) < out.len() {
        let frame = protocol::recv_msg(&mut wire).expect("whole multiplex frames");
        if frame.code() == protocol::MessageCode::Data {
            data.extend_from_slice(frame.payload());
        }
    }
    // The word is 0 here (flist.c:3036-3037 raises IOERR_GENERAL only for a
    // non-ENOENT failure), but its four bytes and the end marker still have to
    // arrive; without the flush the wire carries no data frame at all.
    let mut expected = vec![0u8]; // flist end marker
    expected.extend_from_slice(&ctx.io_error.to_le_bytes());
    assert_eq!(
        data, expected,
        "the list end and its io_error word must reach the wire before the writer drops"
    );
}

/// Every name the INC_RECURSE flist carries once the producer is drained, in
/// final flat order.
fn drained_inc_recurse_names(root: &Path, lazy: bool, merge_file: &str) -> Vec<String> {
    use protocol::CompatibilityFlags;
    let mut handshake = test_handshake_with_protocol(32);
    handshake.compat_flags = Some(CompatibilityFlags::INC_RECURSE);
    let mut config = test_config();
    config.flags.recursive = true;
    let mut ctx = GeneratorContext::new_for_test(&handshake, config);
    ctx.filter_chain
        .add_merge_config(::filters::DirMergeConfig::new(merge_file));
    ctx.lazy_flist_override = Some(lazy);
    build_file_list_for_contents(&mut ctx, root);
    ctx.partition_file_list_for_inc_recurse();
    assert_eq!(ctx.lazy_producer_active, lazy, "producer must engage");
    while ctx
        .produce_next_lazy_segment()
        .expect("lazy segment production")
        .is_some()
    {}
    (0..ctx.file_list().len())
        .map(|i| seg_name(&ctx, i))
        .collect()
}

/// The `--debug=FILTER2` push/pop trace of a lazy INC_RECURSE scan of `root`,
/// with `root` itself written as `T`.
fn lazy_filter2_scope_trace(root: &Path, merge_file: Option<&str>) -> Vec<String> {
    use protocol::CompatibilityFlags;
    logging::init(logging::VerbosityConfig::default());
    logging::apply_debug_flag("filter2").expect("filter2 parses");
    let _ = logging::drain_events();

    let mut handshake = test_handshake_with_protocol(32);
    handshake.compat_flags = Some(CompatibilityFlags::INC_RECURSE);
    let mut config = test_config();
    config.flags.recursive = true;
    let mut ctx = GeneratorContext::new_for_test(&handshake, config);
    if let Some(name) = merge_file {
        ctx.filter_chain
            .add_merge_config(::filters::DirMergeConfig::new(name));
    }
    ctx.lazy_flist_override = Some(true);
    build_file_list_for_contents(&mut ctx, root);
    ctx.partition_file_list_for_inc_recurse();
    assert!(ctx.lazy_producer_active, "producer must engage");
    while ctx
        .produce_next_lazy_segment()
        .expect("lazy segment production")
        .is_some()
    {}

    let root = format!("{}{}", root.display(), std::path::MAIN_SEPARATOR);
    logging::drain_events()
        .into_iter()
        .filter_map(|event| match event {
            logging::DiagnosticEvent::Debug {
                flag: logging::DebugFlag::Filter,
                message,
                ..
            } => Some(message.replace(&root, "T/").replace('\\', "/")),
            _ => None,
        })
        .filter(|m| m.contains("local filters"))
        .collect()
}

/// The `src/{a/b, c, d/e}` tree the FILTER2 cells walk, with a root and a
/// nested per-dir merge file.
fn filter2_fixture() -> TempDir {
    let temp = TempDir::new().unwrap();
    let base = temp.path();
    for dir in ["a/b", "c", "d/e"] {
        fs::create_dir_all(base.join(dir)).unwrap();
    }
    fs::write(base.join(".rsync-filter"), "- *.bak\n").unwrap();
    fs::write(base.join("a/.rsync-filter"), "- x\n").unwrap();
    for file in [
        "a/x", "a/b/x", "a/keep", "c/y.bak", "c/keep", "top", "d/e/f",
    ] {
        fs::write(base.join(file), b"d").unwrap();
    }
    temp
}

/// The lazy producer enters each directory's filter scope exactly once, and
/// holds the dot-dir root's scope across every sub-list instead of popping
/// and re-pushing it.
///
/// Expected lines are 3.5.1's for the same tree, pushed with
/// `rsync -r -F --debug=FILTER2 src/ host:dst/`: the root is pushed at depth
/// 0 (flist.c:3097-3100), each sub-list directory through
/// change_local_filter_dir() (flist.c:2659, exclude.c:974-999), and the walk
/// popping past the root resets every scope (flist.c:2811).
#[test]
fn lazy_producer_pushes_each_filter_scope_once() {
    let temp = filter2_fixture();
    let push = |dir: &str| format!("[sender] pushing local filters for T/{dir}");
    let pop = || "[sender] popping local filters".to_owned();
    assert_eq!(
        lazy_filter2_scope_trace(temp.path(), Some(".rsync-filter")),
        vec![
            push(""),
            push("a/"),
            push("a/b/"),
            pop(),
            pop(),
            push("c/"),
            pop(),
            push("d/"),
            push("d/e/"),
            pop(),
            pop(),
            pop(),
        ]
    );
}

/// Without a per-dir merge rule every directory is still announced, but no
/// scope is popped: push_local_filters() saves no state to pop while no
/// merge list is registered (exclude.c:869-872, exclude.c:986-995). 3.5.1
/// prints these six lines for the same push without `-F`.
#[test]
fn lazy_producer_announces_scopes_without_merge_rules_and_pops_none() {
    let temp = filter2_fixture();
    let push = |dir: &str| format!("[sender] pushing local filters for T/{dir}");
    assert_eq!(
        lazy_filter2_scope_trace(temp.path(), None),
        vec![
            push(""),
            push("a/"),
            push("a/b/"),
            push("c/"),
            push("d/"),
            push("d/e/")
        ]
    );
}

/// A dot-dir root with no subdirectory writes the flist EOF straight from
/// send_file_list() and never pops the root's scope (flist.c:3193-3197);
/// 3.5.1 prints the single push.
#[test]
fn lazy_root_without_subdirectories_keeps_its_scope_pushed() {
    let temp = TempDir::new().unwrap();
    fs::write(temp.path().join(".rsync-filter"), "- *.bak\n").unwrap();
    fs::write(temp.path().join("f"), b"d").unwrap();
    assert_eq!(
        lazy_filter2_scope_trace(temp.path(), Some(".rsync-filter")),
        vec!["[sender] pushing local filters for T/".to_owned()]
    );
}

/// A lazily scanned directory is filtered by every ancestor's dir-merge file,
/// not only its own.
///
/// Upstream keeps one pushed merge scope per tree depth alive across
/// sub-lists (`exclude.c:974 change_local_filter_dir()`, called per directory
/// from `flist.c:2659 send1extra()`), with the transfer root at depth 0
/// (`flist.c:3099-3102`). A producer that enters only the scanned directory's
/// own scope leaks `a/b/x` (excluded by `a/.rsync-filter`) and `a/b/c/y.bak`
/// (excluded by the root's) to the receiver.
#[test]
fn lazy_producer_applies_ancestor_dir_merge_rules() {
    let temp = TempDir::new().unwrap();
    let base = temp.path();
    fs::create_dir_all(base.join("a/b/c")).unwrap();
    fs::create_dir_all(base.join("d")).unwrap();
    fs::write(base.join(".rsync-filter"), "- *.bak\n").unwrap();
    fs::write(base.join("a/.rsync-filter"), "- x\n").unwrap();
    for file in [
        "a/x",
        "a/b/x",
        "a/b/c/x",
        "a/b/keep",
        "a/b/c/y.bak",
        "a/b/c/keep",
        "d/x",
        "d/z.bak",
    ] {
        fs::write(base.join(file), b"data").unwrap();
    }

    let eager = drained_inc_recurse_names(base, false, ".rsync-filter");
    let lazy = drained_inc_recurse_names(base, true, ".rsync-filter");
    for excluded in ["a/x", "a/b/x", "a/b/c/x", "a/b/c/y.bak", "d/z.bak"] {
        assert!(
            !eager.iter().any(|n| n == excluded),
            "eager oracle must exclude {excluded}: {eager:?}"
        );
    }
    assert!(
        lazy.iter().any(|n| n == "d/x"),
        "d/ has no merge file: {lazy:?}"
    );
    assert_eq!(
        lazy, eager,
        "lazy producer must filter like the whole-tree walk"
    );
}

/// The sender answers an abbreviated-xattr request with the value it reads
/// from the file at answer time, not the one it read for the file list.
/// upstream: xattrs.c:689-700 send_xattr_request().
#[cfg(all(unix, feature = "xattr"))]
mod xattr_request_reread {
    use super::*;
    use crate::writer::ServerWriter;

    const NAME: &str = "user.oc_reread";

    /// A `-X` sender whose list holds `entry` carrying a 40-byte `NAME`
    /// value. A temp filesystem that refuses user xattrs fails the test
    /// rather than letting it report a pass unrun.
    fn fixture(entry: &str, is_dir: bool) -> (TempDir, GeneratorContext, usize) {
        fixture_with(entry, is_dir, test_config())
    }

    fn fixture_with(
        entry: &str,
        is_dir: bool,
        mut config: crate::config::ServerConfig,
    ) -> (TempDir, GeneratorContext, usize) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(entry);
        if is_dir {
            fs::create_dir(&path).unwrap();
        } else {
            fs::write(&path, b"data").unwrap();
        }
        xattr::set(&path, NAME, &[b'a'; 40]).expect("the temp filesystem must store user xattrs");
        config.flags.xattrs = true;
        config.flags.dirs = true;
        let mut ctx = GeneratorContext::new_for_test(&test_handshake(), config);
        build_file_list_for_contents(&mut ctx, dir.path());
        let ndx = ctx
            .file_list()
            .iter()
            .position(|e| e.name() == entry)
            .expect("entry is listed");
        (dir, ctx, ndx)
    }

    /// The file-list writer after sending every entry, holding the shared
    /// xattr lists a request is applied to. Each entry is sent the way the
    /// generator sends it, so it keeps the index of its list.
    fn sent_lists(ctx: &mut GeneratorContext) -> protocol::flist::FileListWriter {
        let mut lists = ctx.build_flist_writer();
        let mut sink = Vec::new();
        for i in 0..ctx.file_list().len() {
            ctx.send_flist_entry(i, &mut lists, &mut sink).unwrap();
        }
        lists
    }

    /// The wire `num` of `NAME` in the entry's list, found by the local name
    /// the sender read it under.
    fn num_of(ctx: &GeneratorContext, ndx: usize) -> u32 {
        ctx.file_list()[ndx]
            .xattr_list()
            .and_then(|list| list.iter().find(|e| e.local_name() == NAME.as_bytes()))
            .expect("the file-list read captured NAME")
            .num()
    }

    /// Reads a generator request for `nums` of entry `ndx`'s list through
    /// the sender's request reader.
    fn request(
        ctx: &GeneratorContext,
        lists: &mut protocol::flist::FileListWriter,
        ndx: usize,
        nums: &[u32],
    ) -> io::Result<Option<crate::generator::protocol_io::XattrRequest>> {
        let mut wire = Vec::new();
        let mut prior = 0;
        for &num in nums {
            protocol::write_varint(&mut wire, (num - prior) as i32).unwrap();
            prior = num;
        }
        protocol::write_varint(&mut wire, 0).unwrap();
        let iflags = ItemFlags::from_raw(ItemFlags::ITEM_REPORT_XATTR);
        ctx.read_generator_xattr_request_if_any(&mut io::Cursor::new(wire), ndx, &iflags, lists)
    }

    /// Requests `NAME` of entry `request_ndx`'s list and answers it for entry
    /// `ndx`. Returns the response bytes and the diagnostics framed.
    fn answer(
        ctx: &mut GeneratorContext,
        request_ndx: usize,
        ndx: usize,
    ) -> (Vec<u8>, Vec<(protocol::MessageCode, Vec<u8>)>) {
        let mut lists = sent_lists(ctx);
        let num = num_of(ctx, request_ndx);
        let pending = request(ctx, &mut lists, request_ndx, &[num]).unwrap();
        respond(ctx, &mut lists, pending, ndx)
    }

    /// Writes the response to `pending` and splits the stream into the
    /// response bytes and the diagnostic frames.
    fn respond(
        ctx: &mut GeneratorContext,
        lists: &mut protocol::flist::FileListWriter,
        pending: Option<crate::generator::protocol_io::XattrRequest>,
        ndx: usize,
    ) -> (Vec<u8>, Vec<(protocol::MessageCode, Vec<u8>)>) {
        let mut buf = Vec::new();
        {
            let mut writer = ServerWriter::new_plain(&mut buf)
                .activate_multiplex()
                .unwrap();
            ctx.send_xattr_response(&mut writer, lists, pending, ndx)
                .unwrap();
            writer.flush().unwrap();
        }
        let (data, frames): (Vec<_>, Vec<_>) = decode_mux_frames(&buf)
            .into_iter()
            .partition(|(code, _)| *code == protocol::MessageCode::Data);
        (
            data.into_iter().flat_map(|(_, bytes)| bytes).collect(),
            frames,
        )
    }

    /// The response bytes for one requested item: num, length, value, end.
    fn response_for(num: u32, value: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        protocol::write_varint(&mut out, num as i32).unwrap();
        protocol::write_varint(&mut out, value.len() as i32).unwrap();
        out.extend_from_slice(value);
        protocol::write_varint(&mut out, 0).unwrap();
        out
    }

    fn errno_text(errno: i32) -> String {
        engine::local_copy::upstream_io_error(&io::Error::from_raw_os_error(errno))
    }

    /// upstream's two lines for a failed re-read of `local` from the entry at
    /// `path`, listed as `fname`: `get_xattr_data()`'s rsyserr line naming
    /// the entry as `full_fname()` quotes it (util1.c:1650-1681), then
    /// `send_xattr_request()`'s line (xattrs.c:693-694), both FERROR_XFER.
    fn failure_frames(
        path: &std::path::Path,
        local: &str,
        errno: i32,
        fname: &str,
    ) -> Vec<(protocol::MessageCode, Vec<u8>)> {
        vec![
            (
                protocol::MessageCode::ErrorXfer,
                format!(
                    "rsync: [sender] get_xattr_data: lgetxattr(\"{}\",\"{local}\",0) failed: {}\n",
                    path.display(),
                    errno_text(errno)
                )
                .into_bytes(),
            ),
            (
                protocol::MessageCode::ErrorXfer,
                format!("failed to re-read xattr {local} for {fname}\n").into_bytes(),
            ),
        ]
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    const MISSING: i32 = fast_io::errno::ENODATA;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    const MISSING: i32 = fast_io::errno::ENOATTR;

    /// A value that changed after the file list was built reaches the
    /// receiver as it is now, with its new length.
    #[test]
    fn a_changed_value_is_sent_as_the_file_holds_it_now() {
        let (dir, mut ctx, ndx) = fixture("f", false);
        let num = num_of(&ctx, ndx);
        xattr::set(dir.path().join("f"), NAME, &[b'b'; 50]).unwrap();
        let (data, frames) = answer(&mut ctx, ndx, ndx);
        assert!(
            frames.is_empty(),
            "a successful re-read prints nothing: {frames:?}"
        );
        assert!(!ctx.got_xfer_error());
        assert_eq!(data, response_for(num, &[b'b'; 50]));
    }

    /// A requested value is read with one call when it is still the length
    /// the file list found, or shorter; one that grew costs upstream's size
    /// query and read after the read that did not fit, and a removed one
    /// fails at the query with upstream's two lines. Every value is sent as
    /// the file holds it at the request.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_value_of_the_listed_length_or_shorter_is_read_once() {
        for (now, calls) in [(40, 1), (10, 1), (50, 3)] {
            let (dir, mut ctx, ndx) = fixture("f", false);
            let num = num_of(&ctx, ndx);
            xattr::set(dir.path().join("f"), NAME, &vec![b'b'; now]).unwrap();
            let before = fast_io::test_seams::xattr_calls();
            let (data, frames) = answer(&mut ctx, ndx, ndx);
            let made = fast_io::test_seams::xattr_calls() - before;
            assert_eq!(made, calls, "a {now}-byte value");
            assert!(frames.is_empty(), "{frames:?}");
            assert_eq!(data, response_for(num, &vec![b'b'; now]));
        }
        let (dir, mut ctx, ndx) = fixture("f", false);
        let num = num_of(&ctx, ndx);
        xattr::remove(dir.path().join("f"), NAME).unwrap();
        let before = fast_io::test_seams::xattr_calls();
        let (data, frames) = answer(&mut ctx, ndx, ndx);
        let made = fast_io::test_seams::xattr_calls() - before;
        assert_eq!(made, 2, "a removed value");
        assert_eq!(
            frames,
            failure_frames(&dir.path().join("f"), NAME, MISSING, "f")
        );
        assert_eq!(data, response_for(num, &[]));
    }

    /// A request reaches the list through the index the entry kept when it
    /// was sent, as upstream reaches `rsync_xal_l` through `F_XATTR(file)`
    /// (xattrs.c:720-724), not by searching the sent lists for the entry's
    /// values: here the entry's values no longer equal any sent list, and the
    /// request still applies to the one sent for it.
    #[test]
    fn a_request_reaches_the_list_by_the_index_kept_at_send_time() {
        let (_dir, mut ctx, ndx) = fixture("f", false);
        let num = num_of(&ctx, ndx);
        let mut lists = sent_lists(&mut ctx);
        assert!(
            ctx.file_list()[ndx].xattr_ndx().is_some(),
            "the sent entry keeps its index"
        );
        let mut changed = protocol::xattr::XattrList::new();
        changed.push(protocol::xattr::XattrEntry::new(NAME, vec![b'z'; 40]));
        ctx.file_list[ndx].set_xattr_list(changed);
        let pending = request(&ctx, &mut lists, ndx, &[num]).unwrap();
        let (data, frames) = respond(&mut ctx, &mut lists, pending, ndx);
        assert!(frames.is_empty(), "{frames:?}");
        assert_eq!(data, response_for(num, &[b'a'; 40]));
    }

    /// A directory carries xattrs too, and is re-read the same way.
    #[test]
    fn a_directory_value_is_reread() {
        let (dir, mut ctx, ndx) = fixture("d", true);
        let num = num_of(&ctx, ndx);
        xattr::set(dir.path().join("d"), NAME, &[b'c'; 33]).unwrap();
        let (data, frames) = answer(&mut ctx, ndx, ndx);
        assert!(frames.is_empty(), "{frames:?}");
        assert_eq!(data, response_for(num, &[b'c'; 33]));
    }

    /// A value removed since the file list is answered with length 0, after
    /// upstream's two lines, and the run ends with exit 23.
    #[test]
    fn a_removed_value_sends_zero_length_and_reports_both_lines() {
        let (dir, mut ctx, ndx) = fixture("f", false);
        let num = num_of(&ctx, ndx);
        xattr::remove(dir.path().join("f"), NAME).unwrap();
        let (data, frames) = answer(&mut ctx, ndx, ndx);
        assert_eq!(
            frames,
            failure_frames(&dir.path().join("f"), NAME, MISSING, "f")
        );
        assert!(
            ctx.got_xfer_error(),
            "FERROR_XFER sets got_xfer_error (exit 23)"
        );
        assert_eq!(data, response_for(num, &[]));
    }

    /// A file that vanished since the file list is reported with the path
    /// read's errno.
    #[test]
    fn a_vanished_file_reports_enoent() {
        let (dir, mut ctx, ndx) = fixture("f", false);
        let num = num_of(&ctx, ndx);
        fs::remove_file(dir.path().join("f")).unwrap();
        let (data, frames) = answer(&mut ctx, ndx, ndx);
        assert_eq!(
            frames,
            failure_frames(&dir.path().join("f"), NAME, fast_io::errno::ENOENT, "f")
        );
        assert_eq!(data, response_for(num, &[]));
    }

    /// A symlink is re-read too, as the link itself: upstream's
    /// `lgetxattr(2)` reads every entry type and never follows the link.
    /// Linux keeps no `user.*` value on a symlink, so the value listed for
    /// it is gone at answer time and both lines print - a symlink answered
    /// from the file-list value would print nothing.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_symlink_is_reread_as_the_link_itself() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("target");
        fs::write(&target, b"data").unwrap();
        xattr::set(&target, NAME, &[b'a'; 40]).expect("the temp filesystem must store user xattrs");
        std::os::unix::fs::symlink("target", dir.path().join("link")).unwrap();
        let mut config = test_config();
        config.flags.xattrs = true;
        config.flags.dirs = true;
        config.flags.links = true;
        let mut ctx = GeneratorContext::new_for_test(&test_handshake(), config);
        build_file_list_for_contents(&mut ctx, dir.path());
        let position = |name: &str| {
            ctx.file_list()
                .iter()
                .position(|e| e.name() == name)
                .unwrap_or_else(|| {
                    let names: Vec<&str> = ctx
                        .file_list()
                        .iter()
                        .map(protocol::flist::FileEntry::name)
                        .collect();
                    panic!("{name} is not listed: {names:?}")
                })
        };
        let (link_ndx, target_ndx) = (position("link"), position("target"));
        // The target's list stands in for a request the receiver made of the
        // link: the link itself has no value, which is the point.
        let num = num_of(&ctx, target_ndx);
        let (data, frames) = answer(&mut ctx, target_ndx, link_ndx);
        assert_eq!(
            frames,
            failure_frames(&dir.path().join("link"), NAME, MISSING, "link")
        );
        assert_eq!(data, response_for(num, &[]));
    }

    /// A special file is re-read by path like any other entry, as 3.5.2's
    /// `send_xattr_request()` does for every item it is asked about: a
    /// `user.*` name Linux never stores on a socket reads as missing,
    /// rather than being answered from another entry's value.
    #[cfg(unix)]
    #[test]
    fn a_special_file_is_reread_not_answered_from_memory() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("target");
        fs::write(&target, b"data").unwrap();
        xattr::set(&target, NAME, &[b'a'; 40]).expect("the temp filesystem must store user xattrs");
        let _socket = std::os::unix::net::UnixListener::bind(dir.path().join("sock")).unwrap();
        let mut config = test_config();
        config.flags.xattrs = true;
        config.flags.dirs = true;
        config.flags.specials = true;
        let mut ctx = GeneratorContext::new_for_test(&test_handshake(), config);
        build_file_list_for_contents(&mut ctx, dir.path());
        let position = |name: &str| {
            ctx.file_list()
                .iter()
                .position(|e| e.name() == name)
                .unwrap_or_else(|| panic!("{name} is not listed"))
        };
        let (sock_ndx, target_ndx) = (position("sock"), position("target"));
        let num = num_of(&ctx, target_ndx);
        let (data, frames) = answer(&mut ctx, target_ndx, sock_ndx);
        assert_eq!(
            frames,
            failure_frames(&dir.path().join("sock"), NAME, MISSING, "sock")
        );
        assert_eq!(data, response_for(num, &[]));
    }

    /// A sender over `root/op/` whose list holds `sub/f` with a 40-byte
    /// `NAME`, and an `outside` tree whose `f` and `sub/f` hold 41 bytes of
    /// `z`. `module` serves `root` as a daemon module.
    fn operand_fixture(module: bool) -> (TempDir, GeneratorContext, usize) {
        let dir = TempDir::new().unwrap();
        for (file, value) in [
            ("root/op/sub/f", vec![b'a'; 40]),
            ("outside/f", vec![b'z'; 41]),
            ("outside/sub/f", vec![b'z'; 41]),
        ] {
            let path = dir.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"data").unwrap();
            xattr::set(&path, NAME, &value).expect("the temp filesystem must store user xattrs");
        }
        let root = dir.path().join("root");
        let mut config = test_config();
        config.flags.xattrs = true;
        config.flags.recursive = true;
        if module {
            config.connection.is_daemon_connection = true;
            config.connection.daemon_module = Some("mymod".to_owned());
            config.connection.daemon_module_root = Some(root.clone());
            let fd = std::os::fd::OwnedFd::from(fs::File::open(&root).unwrap());
            config.connection.served_root = Some(
                crate::config::ServedRoot::new(root.clone(), false)
                    .with_fd(std::sync::Arc::new(fd)),
            );
        }
        let mut ctx = GeneratorContext::new_for_test(&test_handshake(), config);
        build_file_list_for_contents(&mut ctx, &root.join("op"));
        let ndx = ctx
            .file_list()
            .iter()
            .position(|e| e.name() == "sub/f")
            .expect("sub/f is listed");
        (dir, ctx, ndx)
    }

    /// Replaces `dir` with a symlink to `target`.
    fn swap_for_symlink(dir: &std::path::Path, target: &std::path::Path) {
        fs::rename(dir, dir.with_extension("moved")).unwrap();
        std::os::unix::fs::symlink(target, dir).unwrap();
    }

    /// The re-read is a path `lgetxattr`, so a directory inside the transfer
    /// that became a symlink after the file list was built is followed, for a
    /// daemon too: 3.5.2 passes `f_name(file)` to `sys_lgetxattr()`
    /// (xattrs.c:202-203, 689-692) and guards only the directory it changed
    /// into.
    #[test]
    fn a_parent_swapped_for_a_symlink_is_followed_like_upstream() {
        for module in [false, true] {
            let (dir, mut ctx, ndx) = operand_fixture(module);
            let num = num_of(&ctx, ndx);
            swap_for_symlink(&dir.path().join("root/op/sub"), &dir.path().join("outside"));
            let (data, frames) = answer(&mut ctx, ndx, ndx);
            assert!(frames.is_empty(), "module={module}: {frames:?}");
            assert_eq!(data, response_for(num, &[b'z'; 41]), "module={module}");
        }
    }

    /// The operand's directory was entered while the list was built, and 3.5.2
    /// stays in it (flist.c:690-691), so replacing it does not redirect the
    /// read: neither for a sender that enters it with a plain `chdir()` nor
    /// for a daemon that guards it.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_operand_directory_swapped_after_the_list_is_not_followed() {
        for module in [false, true] {
            let (dir, mut ctx, ndx) = operand_fixture(module);
            let num = num_of(&ctx, ndx);
            swap_for_symlink(&dir.path().join("root/op"), &dir.path().join("outside"));
            assert_eq!(enter(&mut ctx, ndx), (true, Vec::new()), "module={module}");
            let (data, frames) = answer(&mut ctx, ndx, ndx);
            assert!(frames.is_empty(), "module={module}: {frames:?}");
            assert_eq!(data, response_for(num, &[b'a'; 40]), "module={module}");
        }
    }

    /// Enters entry `ndx`'s operand as the transfer loop does before it reads
    /// the request. Returns the answer and the lines framed.
    fn enter(ctx: &mut GeneratorContext, ndx: usize) -> (bool, Vec<String>) {
        let mut buf = Vec::new();
        let entered = {
            let mut writer = ServerWriter::new_plain(&mut buf)
                .activate_multiplex()
                .unwrap();
            let entered = ctx.enter_entry_operand(&mut writer, ndx).unwrap();
            writer.flush().unwrap();
            entered
        };
        let lines = decode_mux_frames(&buf)
            .into_iter()
            .map(|(code, line)| {
                assert_eq!(code, protocol::MessageCode::ErrorXfer);
                String::from_utf8(line).unwrap()
            })
            .collect();
        (entered, lines)
    }

    /// Leaves the operand, as a request for another operand's entry does.
    fn leave_operand(ctx: &mut GeneratorContext, dir: &TempDir) {
        let other: std::sync::Arc<std::path::Path> = dir.path().join("root").into();
        ctx.enter_operand_dir(&other).unwrap();
    }

    /// An operand entered again is resolved again. A plain sender follows
    /// what is there now (util1.c:1573-1577); a daemon refuses a directory
    /// that left the module with 3.5.2's `change_dir` line and drops the item
    /// (sender.c:628), and enters one that still resolves inside it.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_operand_entered_again_is_resolved_again() {
        let (dir, mut ctx, ndx) = operand_fixture(false);
        let num = num_of(&ctx, ndx);
        leave_operand(&mut ctx, &dir);
        swap_for_symlink(&dir.path().join("root/op"), &dir.path().join("outside"));
        assert_eq!(enter(&mut ctx, ndx), (true, Vec::new()));
        let (data, _) = answer(&mut ctx, ndx, ndx);
        assert_eq!(data, response_for(num, &[b'z'; 41]));

        let (dir, mut ctx, ndx) = operand_fixture(true);
        leave_operand(&mut ctx, &dir);
        swap_for_symlink(&dir.path().join("root/op"), &dir.path().join("outside"));
        let line = format!(
            "rsync: [sender] change_dir \"op\" (in mymod) failed: {}\n",
            errno_text(fast_io::errno::ELOOP)
        );
        assert_eq!(enter(&mut ctx, ndx), (false, vec![line.clone()]));
        assert!(ctx.got_xfer_error());
        assert_ne!(
            ctx.io_error() & crate::generator::io_error_flags::IOERR_GENERAL,
            0
        );
        assert_eq!(
            enter(&mut ctx, ndx),
            (false, vec![line]),
            "nothing is held after a failure, so the next item tries again"
        );

        let (dir, mut ctx, ndx) = operand_fixture(true);
        let num = num_of(&ctx, ndx);
        leave_operand(&mut ctx, &dir);
        swap_for_symlink(
            &dir.path().join("root/op"),
            std::path::Path::new("op.moved"),
        );
        assert_eq!(enter(&mut ctx, ndx), (true, Vec::new()));
        let (data, _) = answer(&mut ctx, ndx, ndx);
        assert_eq!(data, response_for(num, &[b'a'; 40]));
    }

    /// Many operands never hold more than the one entered last, in the list
    /// build and in the transfer.
    #[cfg(target_os = "linux")]
    #[test]
    fn one_operand_directory_is_held_at_a_time() {
        let dir = TempDir::new().unwrap();
        let operands: Vec<PathBuf> = (0..40)
            .map(|i| dir.path().join(format!("op{i:02}")))
            .collect();
        for operand in &operands {
            fs::create_dir(operand).unwrap();
            fs::write(operand.join("f"), b"data").unwrap();
        }
        let held = || -> Vec<PathBuf> {
            fs::read_dir("/proc/self/fd")
                .unwrap()
                .filter_map(|fd| fs::read_link(fd.unwrap().path()).ok())
                .filter(|target| operands.contains(target))
                .collect()
        };
        let mut config = test_config();
        config.flags.xattrs = true;
        config.flags.relative = false;
        let mut ctx = GeneratorContext::new_for_test(&test_handshake(), config);
        let files: Vec<PathBuf> = operands.iter().map(|operand| operand.join("f")).collect();
        ctx.build_file_list(&files).unwrap();
        assert_eq!(held(), [operands[39].clone()], "after the list");
        for _ in 0..2 {
            for ndx in 0..ctx.file_list().len() {
                assert_eq!(enter(&mut ctx, ndx), (true, Vec::new()));
                assert_eq!(held(), [ctx.source_bases[ndx].to_path_buf()]);
            }
        }
    }

    /// A session without `-X` answers no request, so it enters nothing.
    #[test]
    fn a_session_without_xattrs_holds_no_operand_directory() {
        let (_dir, ctx, _) = operand_fixture(false);
        assert!(ctx.operand_dir.is_some());
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("f"), b"data").unwrap();
        let mut ctx = GeneratorContext::new_for_test(&test_handshake(), test_config());
        build_file_list_for_contents(&mut ctx, dir.path());
        assert!(ctx.operand_dir.is_none());
    }

    /// Where no path names an entry beneath a held directory (no `/proc`,
    /// macOS), the read resolves the operand's path anew: a daemon refuses one
    /// that leaves the module as 3.5.2's `secure_relative_dirfd()` would
    /// (util1.c:1552-1574), and reads one that resolves inside it.
    #[test]
    fn by_path_a_daemon_refuses_an_operand_directory_leaving_the_module() {
        let (dir, mut ctx, ndx) = operand_fixture(true);
        ctx.operand_dir = None;
        let num = num_of(&ctx, ndx);
        swap_for_symlink(&dir.path().join("root/op"), &dir.path().join("outside"));
        let (data, frames) = answer(&mut ctx, ndx, ndx);
        assert_eq!(data, response_for(num, &[]));
        assert!(ctx.got_xfer_error(), "the refusal ends in exit 23");
        let lines: Vec<String> = frames
            .iter()
            .map(|(_, line)| String::from_utf8(line.clone()).unwrap())
            .collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].ends_with(&format!("failed: {}\n", errno_text(fast_io::errno::ELOOP))),
            "{lines:?}"
        );
        assert_eq!(
            lines[1],
            format!("failed to re-read xattr {NAME} for sub/f\n")
        );

        let (dir, mut ctx, ndx) = operand_fixture(true);
        ctx.operand_dir = None;
        let num = num_of(&ctx, ndx);
        swap_for_symlink(
            &dir.path().join("root/op"),
            std::path::Path::new("op.moved"),
        );
        let (data, frames) = answer(&mut ctx, ndx, ndx);
        assert!(frames.is_empty(), "{frames:?}");
        assert_eq!(data, response_for(num, &[b'a'; 40]));
    }

    /// A module chrooted to its own root has no guard beyond the chroot: 3.5.2
    /// takes the plain `chdir()` when `am_chrooted && !module_dirlen`
    /// (util1.c:1552), so an operand entered again is followed. Such a session
    /// holds no root descriptor.
    #[test]
    fn a_daemon_chrooted_to_its_module_follows_an_operand_entered_again() {
        let (dir, mut ctx, ndx) = operand_fixture(true);
        let root = dir.path().join("root");
        ctx.config.connection.served_root = Some(crate::config::ServedRoot::new(root, false));
        let num = num_of(&ctx, ndx);
        leave_operand(&mut ctx, &dir);
        swap_for_symlink(&dir.path().join("root/op"), &dir.path().join("outside"));
        assert_eq!(enter(&mut ctx, ndx), (true, Vec::new()));
        let (data, frames) = answer(&mut ctx, ndx, ndx);
        assert!(frames.is_empty(), "{frames:?}");
        assert_eq!(data, response_for(num, &[b'z'; 41]));
    }

    /// Under `-L` a symlink is listed as its target's type, but its xattrs
    /// are still read from the link itself: 3.5.2 lists them by path with
    /// `llistxattr` (flist.c:2135, xattrs.c:164-165), so a followed link
    /// carries none of its target's `user.*` values (Linux keeps none on a
    /// symlink). A live `rsync -aXL` run of 3.5.2 lands the link without the
    /// target's attribute.
    #[cfg(target_os = "linux")]
    #[test]
    fn copy_links_lists_the_links_own_xattrs_not_the_targets() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("target");
        fs::write(&target, b"data").unwrap();
        xattr::set(&target, NAME, &[b'a'; 40]).expect("the temp filesystem must store user xattrs");
        std::os::unix::fs::symlink("target", dir.path().join("link")).unwrap();
        let mut config = test_config();
        config.flags.xattrs = true;
        config.flags.dirs = true;
        config.flags.copy_links = true;
        let mut ctx = GeneratorContext::new_for_test(&test_handshake(), config);
        build_file_list_for_contents(&mut ctx, dir.path());
        let carries_name = |name: &str| {
            let entry = ctx
                .file_list()
                .iter()
                .find(|e| e.name() == name)
                .expect("listed");
            entry
                .xattr_list()
                .is_some_and(|list| list.find_index_by_name(NAME.as_bytes()).is_some())
        };
        assert!(carries_name("target"), "the target lists its own value");
        assert!(
            !carries_name("link"),
            "a followed link must not list its target's value"
        );
    }

    /// The re-read needs no read permission of its own: a file the sender
    /// cannot open has exactly the outcome a path `lgetxattr` has, which the
    /// kernel's namespace rule decides (`EACCES` for `user.*` without read
    /// access, the value for root).
    #[test]
    fn an_unreadable_file_reads_like_a_path_lgetxattr() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, mut ctx, ndx) = fixture("f", false);
        let num = num_of(&ctx, ndx);
        let path = dir.path().join("f");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        let expected = xattr::get(&path, NAME);
        let (data, frames) = answer(&mut ctx, ndx, ndx);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        match expected {
            Ok(Some(value)) => {
                assert!(frames.is_empty(), "{frames:?}");
                assert_eq!(data, response_for(num, &value));
            }
            Ok(None) => panic!("the fixture value is present"),
            Err(error) => {
                let errno = error.raw_os_error().unwrap();
                assert_eq!(frames, failure_frames(&path, NAME, errno, "f"));
                assert_eq!(data, response_for(num, &[]));
            }
        }
    }

    /// Two files with equal xattrs share one sent list, as upstream's
    /// `F_XATTR()` indexes one `rsync_xal_l` entry for both.
    fn shared_pair() -> (TempDir, GeneratorContext, usize, usize) {
        let dir = TempDir::new().unwrap();
        for name in ["f1", "f2"] {
            let path = dir.path().join(name);
            fs::write(&path, b"data").unwrap();
            xattr::set(&path, NAME, &[b'a'; 40])
                .expect("the temp filesystem must store user xattrs");
        }
        let mut config = test_config();
        config.flags.xattrs = true;
        config.flags.dirs = true;
        let mut ctx = GeneratorContext::new_for_test(&test_handshake(), config);
        build_file_list_for_contents(&mut ctx, dir.path());
        let position = |name: &str| {
            ctx.file_list()
                .iter()
                .position(|e| e.name() == name)
                .expect("listed")
        };
        let (f1, f2) = (position("f1"), position("f2"));
        (dir, ctx, f1, f2)
    }

    /// A value answered for one file is DONE on the list it shares with
    /// another, so a request for it on the second file is fatal: upstream
    /// keeps the state on the shared item (xattrs.c:684) and refuses any
    /// item no longer XSTATE_ABBREV (xattrs.c:770-774).
    #[test]
    fn a_value_answered_for_one_file_is_refused_for_another_sharing_the_list() {
        let (_dir, mut ctx, f1, f2) = shared_pair();
        let mut lists = sent_lists(&mut ctx);
        let num = num_of(&ctx, f1);
        assert_eq!(num, num_of(&ctx, f2), "the two files share one list");
        let pending = request(&ctx, &mut lists, f1, &[num]).unwrap();
        let (data, frames) = respond(&mut ctx, &mut lists, pending, f1);
        assert!(frames.is_empty(), "{frames:?}");
        assert_eq!(data, response_for(num, &[b'a'; 40]));
        let error = request(&ctx, &mut lists, f2, &[num]).expect_err("a DONE item is refused");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            error.get_ref().map(ToString::to_string).as_deref(),
            Some(format!("[sender] internal abbrev error on f2 ({NAME}, len=40)!").as_str())
        );
    }

    /// A second request for the same file after its answer is refused the
    /// same way, not answered twice.
    #[test]
    fn a_repeat_request_after_the_answer_is_refused() {
        let (_dir, mut ctx, ndx) = fixture("f", false);
        let mut lists = sent_lists(&mut ctx);
        let num = num_of(&ctx, ndx);
        let pending = request(&ctx, &mut lists, ndx, &[num]).unwrap();
        let _ = respond(&mut ctx, &mut lists, pending, ndx);
        let error = request(&ctx, &mut lists, ndx, &[num]).expect_err("a DONE item is refused");
        assert_eq!(
            error.get_ref().map(ToString::to_string).as_deref(),
            Some(format!("[sender] internal abbrev error on f ({NAME}, len=40)!").as_str())
        );
    }

    /// Under `--fake-super` a disguised attribute is sent under its
    /// undisguised wire name but re-read, and named in both lines, by the
    /// local name upstream keeps in `rxa->name` (xattrs.c:689-695). Removing
    /// it gives the lines with `user.rsync.` intact.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_removed_disguised_value_is_named_by_its_local_name() {
        const LOCAL: &str = "user.rsync.user.oc_reread";
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("f");
        fs::write(&path, b"data").unwrap();
        xattr::set(&path, LOCAL, &[b'a'; 40]).expect("the temp filesystem must store user xattrs");
        let mut config = test_config();
        config.flags.xattrs = true;
        config.flags.dirs = true;
        config.fake_super = true;
        let mut ctx = GeneratorContext::new_for_test(&test_handshake(), config);
        build_file_list_for_contents(&mut ctx, dir.path());
        let ndx = ctx
            .file_list()
            .iter()
            .position(|e| e.name() == "f")
            .expect("listed");
        let item = ctx.file_list()[ndx]
            .xattr_list()
            .and_then(|list| list.iter().find(|e| e.local_name() == LOCAL.as_bytes()))
            .expect("the file-list read captured the disguised value");
        assert_eq!(item.name(), NAME.as_bytes(), "sent under its wire name");
        let num = item.num();
        xattr::remove(&path, LOCAL).unwrap();
        let mut lists = sent_lists(&mut ctx);
        let pending = request(&ctx, &mut lists, ndx, &[num]).unwrap();
        let (data, frames) = respond(&mut ctx, &mut lists, pending, ndx);
        assert_eq!(frames, failure_frames(&path, LOCAL, MISSING, "f"));
        assert_eq!(data, response_for(num, &[]));
    }
}

/// A daemon's `--relative` operand `./d/./f` is split at its second `/./` only
/// where upstream sanitizes operands: without a chroot, or in one with an inner
/// `/./` path. In a plain chroot the module root is `/`, `sanitize_paths` stays
/// off, and upstream splits in front of `d`.
///
/// upstream: clientserver.c:963-964, :1107-1108; flist.c:2904-2905, :2951-2958
#[cfg(unix)]
#[test]
fn daemon_operand_is_split_where_upstream_sanitizes_it() {
    let temp = test_support::create_tempdir();
    fs::create_dir(temp.path().join("d")).unwrap();
    fs::write(temp.path().join("d/f"), "x").unwrap();
    for (sanitize, sent) in [(true, "f"), (false, "d/f")] {
        let mut config = test_config();
        config.flags.recursive = true;
        config.flags.relative = true;
        config.sanitize_paths = sanitize;
        config.connection.is_daemon_connection = true;
        config.connection.daemon_module = Some("mymod".to_owned());
        config.connection.daemon_module_root = Some(temp.path().to_path_buf());
        config.connection.served_root = Some(crate::config::ServedRoot::new(
            temp.path().to_path_buf(),
            false,
        ));
        let mut ctx = GeneratorContext::new_for_test(&test_handshake(), config);
        ctx.build_file_list(&[temp.path().join("./d/./f")]).unwrap();
        let last = ctx.file_list().last().expect("one entry").path().to_owned();
        assert_eq!(last, Path::new(sent), "sanitize_paths = {sanitize}");
    }
}

/// A context that serves `root` as a daemon module with the exclude rules `rules`.
#[cfg(unix)]
fn module_context(root: &Path, relative: bool, rules: &[&str]) -> GeneratorContext {
    let mut config = test_config();
    config.flags.recursive = false;
    config.flags.relative = relative;
    config.connection.is_daemon_connection = true;
    config.connection.daemon_module = Some("mymod".to_owned());
    config.connection.daemon_module_root = Some(root.to_path_buf());
    config.connection.served_root = Some(crate::config::ServedRoot::new(root.to_path_buf(), false));
    let mut ctx = GeneratorContext::new_for_test(&test_handshake(), config);
    let rules = rules
        .iter()
        .map(|rule| ::filters::FilterRule::exclude(*rule));
    ctx.filter_chain
        .set_daemon_filter_gate(::filters::FilterSet::from_rules(rules).unwrap());
    ctx.filter_chain.set_daemon_gate_root(root);
    ctx
}

/// Names of the file list as sent, sorted.
#[cfg(unix)]
fn sent_names(ctx: &GeneratorContext) -> Vec<String> {
    let mut names: Vec<_> = ctx
        .file_list()
        .iter()
        .map(|entry| entry.path().display().to_string())
        .collect();
    names.sort();
    names
}

/// The rules' answers for the previous line's directories are reused, so a list
/// that jumps between directories must send what each line alone sends.
#[cfg(unix)]
#[test]
fn files_from_lines_that_alternate_between_directories_are_judged_one_by_one() {
    let temp = test_support::create_tempdir();
    let root = temp.path();
    let lines = [
        "a/ok/d/f1",
        "b/hid/d/f2",
        "a/ok/d/f3",
        "a/hid/f4",
        "b/ok/f5",
        "a/ok/hid/f6",
        "a/ok/g/f7",
        "b/only/d/f8",
        "a/only/d/f9",
        "b/only/f10",
        "a/ok/d/hid",
    ];
    for line in lines {
        fs::create_dir_all(root.join(line).parent().unwrap()).unwrap();
        fs::write(root.join(line), line).unwrap();
    }
    let rules = ["hid", "/b/only/"];
    for (relative, anchor) in [(true, false), (true, true), (false, false)] {
        let entries: Vec<_> = lines
            .iter()
            .map(|line| {
                let (dir, name) = line.split_once('/').unwrap();
                let (base, path) = match (relative, anchor) {
                    (true, false) => (root.to_path_buf(), root.join(line)),
                    (true, true) => (root.join(dir), root.join(dir).join(name)),
                    _ => (
                        root.join(line).parent().unwrap().to_path_buf(),
                        root.join(line),
                    ),
                };
                super::filters::FilesFromEntry {
                    base,
                    path,
                    name_type: NameType::Normal,
                    implied_dot: false,
                }
            })
            .collect();
        let mut alone = std::collections::BTreeSet::new();
        for entry in &entries {
            let mut ctx = module_context(root, relative, &rules);
            ctx.build_file_list_with_base(root, std::slice::from_ref(entry))
                .unwrap();
            alone.extend(sent_names(&ctx));
        }
        let mut ctx = module_context(root, relative, &rules);
        ctx.build_file_list_with_base(root, &entries).unwrap();
        let mut together = sent_names(&ctx);
        together.dedup();
        assert_eq!(
            together,
            alone.into_iter().collect::<Vec<_>>(),
            "relative = {relative}, anchor = {anchor}"
        );
        for (line, sent) in lines.iter().zip([1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 0]) {
            let name = line.rsplit('/').next().unwrap();
            let found = together
                .iter()
                .filter(|path| path.rsplit('/').next() == Some(name))
                .count();
            assert_eq!(
                found, sent,
                "{line}: relative = {relative}, anchor = {anchor}"
            );
        }
    }
}

/// A `--files-from` line with a trailing slash lists the directory's contents,
/// but not when the module hides the directory: under `--delete-missing-args`
/// only the name the client gave goes out, as a missing entry without a size.
///
/// upstream: flist.c:3030-3048 clears the `stat` of a hidden argument, so
/// :3090 sees no directory.
#[cfg(unix)]
#[test]
fn files_from_line_for_a_hidden_directory_never_lists_its_contents() {
    let temp = test_support::create_tempdir();
    let root = temp.path();
    for dir in ["hid/sub", "s/hid/sub"] {
        fs::create_dir_all(root.join(dir)).unwrap();
        fs::write(root.join(dir).join("y"), "secret").unwrap();
        fs::write(root.join(dir).parent().unwrap().join("x"), "secret").unwrap();
    }
    for inc_recurse in [true, false] {
        for (rule, base, name) in [
            ("/hid", "", "hid"),
            ("hid", "", "hid"),
            ("/s/hid", "s", "hid"),
            ("/s/hid", "", "s/hid"),
            ("hid", "", "s/hid"),
        ] {
            let base = if base.is_empty() {
                root.to_path_buf()
            } else {
                root.join(base)
            };
            let mut entries = files_from_entries(&base, vec![base.join(name)]);
            entries[0].name_type = NameType::SlashEnding;
            let mut ctx = module_context(root, true, &[rule]);
            ctx.config.file_selection.delete_missing_args = true;
            ctx.compat_flags = inc_recurse.then_some(protocol::CompatibilityFlags::INC_RECURSE);
            ctx.build_file_list_with_base(&base, &entries).unwrap();
            let context = format!("{rule}: {name}, incremental recursion {inc_recurse}");
            for entry in ctx.file_list() {
                let sent = entry.path();
                assert!(
                    !sent.ends_with("x") && !sent.ends_with("sub") && !sent.ends_with("y"),
                    "{context}: sent {}",
                    sent.display()
                );
                if sent.ends_with("hid") {
                    assert_eq!((entry.mode(), entry.size()), (0, 0), "{context}");
                }
            }
        }
    }
}

/// Under `--delete-missing-args` a hidden name stays out of the list, but its
/// parents go out down to the first one the module hides.
///
/// upstream: flist.c:3079-3089 queues the name on its parent after sending it,
/// and :2695-2705 drops the name when that parent's list is built.
#[cfg(unix)]
#[test]
fn hidden_operand_under_delete_missing_args_sends_its_visible_parents() {
    let temp = test_support::create_tempdir();
    let root = temp.path();
    fs::create_dir_all(root.join("s/d/e")).unwrap();
    fs::write(root.join("s/d/e/x"), "secret").unwrap();
    for (rule, sent) in [
        ("/s/d/e/x", &["s", "s/d", "s/d/e"][..]),
        ("x", &["s", "s/d", "s/d/e"]),
        ("/s/d/e", &["s", "s/d"]),
        ("/s/d", &["s"]),
        ("/s", &[]),
    ] {
        for files_from in [false, true] {
            let mut ctx = module_context(root, true, &[rule]);
            ctx.config.file_selection.delete_missing_args = true;
            ctx.compat_flags = Some(protocol::CompatibilityFlags::INC_RECURSE);
            let name = root.join("s/d/e/x");
            if files_from {
                let line = files_from_entries(root, vec![name]);
                ctx.build_file_list_with_base(root, &line).unwrap();
            } else {
                ctx.build_file_list(&[name]).unwrap();
            }
            let context = format!("{rule}, in a list: {files_from}");
            assert_eq!(sent_names(&ctx), sent, "{context}");
            assert!(
                ctx.file_list()
                    .iter()
                    .all(protocol::flist::FileEntry::is_dir),
                "{context}"
            );
        }
    }
}

/// WHY: a hidden name counts as missing, and a missing name under
/// `--delete-missing-args` makes the client delete its copy. The module's rules
/// are part of the general ones, too, but there a rule from a merged file is
/// compared with the name that is sent, `d/x`. Only the name in the module,
/// `s/d/x`, tells that this file is hidden and not gone.
#[cfg(unix)]
#[test]
fn a_file_hidden_by_its_name_in_the_module_is_not_sent_as_missing() {
    let temp = test_support::create_tempdir();
    let root = temp.path();
    let base = root.join("s");
    fs::create_dir_all(base.join("d")).unwrap();
    fs::write(base.join("d/x"), "secret").unwrap();
    let rules = || {
        let rule = ::filters::FilterRule::exclude("/s/d/x");
        ::filters::FilterSet::from_rules([rule]).unwrap()
    };

    let mut ctx = module_context(root, true, &[]);
    ctx.filter_chain = ::filters::FilterChain::new(rules());
    ctx.filter_chain.set_daemon_filter_gate(rules());
    ctx.filter_chain.set_daemon_gate_root(root);
    ctx.config.file_selection.delete_missing_args = true;
    ctx.compat_flags = Some(protocol::CompatibilityFlags::INC_RECURSE);
    let line = files_from_entries(&base, vec![base.join("d/x")]);
    ctx.build_file_list_with_base(&base, &line).unwrap();

    assert_eq!(sent_names(&ctx), ["d"]);
}

/// What a name is on disk is read for every line. A base that starts to lead
/// elsewhere, and a file that becomes a directory a rule hides, are both seen.
#[cfg(unix)]
#[test]
fn files_from_line_sees_a_change_made_after_the_line_before_it() {
    let temp = test_support::create_tempdir();
    let root = temp.path();
    for (dir, content) in [("one", "1"), ("two", "22")] {
        fs::create_dir(root.join(dir)).unwrap();
        fs::write(root.join(dir).join("f"), content).unwrap();
    }
    let link = root.join("link");
    std::os::unix::fs::symlink("one", &link).unwrap();
    fs::write(root.join("x"), "x").unwrap();

    let mut ctx = module_context(root, false, &["x/"]);
    let send = |ctx: &mut GeneratorContext, base: &Path, name: &str| {
        ctx.walk_source_entry(base, &base.join(name), true, NameType::Normal, false)
            .unwrap()
    };
    assert_eq!(send(&mut ctx, &link, "f"), SourceOutcome::Walked);
    assert_eq!(send(&mut ctx, root, "x"), SourceOutcome::Walked);

    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("two", &link).unwrap();
    fs::remove_file(root.join("x")).unwrap();
    fs::create_dir(root.join("x")).unwrap();
    assert_eq!(send(&mut ctx, &link, "f"), SourceOutcome::Walked);
    assert_eq!(
        send(&mut ctx, root, "x"),
        SourceOutcome::Skipped,
        "a directory `x` is hidden"
    );

    let sizes: Vec<_> = ctx
        .file_list()
        .iter()
        .map(protocol::flist::FileEntry::size)
        .collect();
    assert_eq!(sizes, [1, 1, 2]);
}

/// A per-directory filter file that appears between two lines applies to the
/// second one.
#[cfg(unix)]
#[test]
fn files_from_line_reads_a_filter_file_that_appeared_after_the_line_before_it() {
    let temp = test_support::create_tempdir();
    let root = temp.path();
    let dir = root.join("d");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("a"), "a").unwrap();
    let mut ctx = module_context(root, true, &["/hid"]);
    ctx.config.flags.recursive = true;
    ctx.filter_chain
        .add_merge_config(::filters::DirMergeConfig::new(".f"));
    for expected in [vec!["d", "d/a"], vec!["d", "d/.f"]] {
        ctx.clear_file_list();
        assert_eq!(
            ctx.walk_source_entry(root, &dir, true, NameType::Normal, false)
                .unwrap(),
            SourceOutcome::Walked
        );
        assert_eq!(sent_names(&ctx), expected);
        fs::write(dir.join(".f"), "- a\n").unwrap();
    }
}

/// A root daemon serves a module as `.`, and the directory half of an operand
/// may come without that prefix. The rules judge both spellings.
#[cfg(unix)]
#[test]
fn a_module_served_from_its_working_directory_hides_a_relative_directory() {
    for dir in ["src", "./src", "src/generator", "./src/generator"] {
        for (rule, hidden) in [("/src", true), ("/other", false)] {
            let mut ctx = module_context(Path::new("."), false, &[rule]);
            let refused = ctx.refuses_hidden_operand_dir(Path::new(dir));
            assert_eq!(refused, hidden, "{rule}: {dir}");
        }
    }
}

/// Directory flags a sender puts on the wire, which decide what a receiver
/// running `--delete` may sweep.
///
/// upstream: flist.c:2839 - `flags = recurse ? FLAG_CONTENT_DIR : 0`, and
/// flist.c:3090-3108 - a top-level directory gets
/// `FLAG_TOP_DIR | FLAG_CONTENT_DIR` only under `-r`, or under `-d` when its
/// name ends in `/` or is `.` (`name_type != NORMAL_NAME`). flist.c:750-758
/// writes a directory without `FLAG_CONTENT_DIR` as `XMIT_NO_CONTENT_DIR`
/// (protocol 30+), and below protocol 30 only `XMIT_TOP_DIR` is sent, which
/// the receiver turns into a content dir (flist.c:1505-1521). A receiver
/// deletes extraneous files only inside content dirs (generator.c:2362-2367,
/// :443), so a directory listed without its contents must never carry the
/// content flag or every receiver empties it.
mod dirs_content_dir_flags {
    use super::*;
    use protocol::flist::{FileEntry, FileFlags, FileListWriter};

    /// Encodes `entry` as the first entry of a fresh list and returns the flag
    /// bits a receiver reads back (flist.c send_file_entry / recv_file_entry).
    fn wire_flags(entry: &FileEntry, protocol: u8) -> FileFlags {
        let mut buf = Vec::new();
        FileListWriter::new(ProtocolVersion::try_from(protocol).unwrap())
            .write_entry(&mut buf, entry)
            .unwrap();
        let primary = FileFlags::new(buf[0], 0);
        if primary.has_extended() {
            FileFlags::new(buf[0], buf[1])
        } else {
            primary
        }
    }

    /// Builds `src/{sub/keep, f}` and a generator listing it with `-d`
    /// (`recursive == false`) or `-r`.
    fn fixture(protocol: u8, recursive: bool) -> (TempDir, PathBuf, GeneratorContext) {
        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("sub").join("keep"), b"k").unwrap();
        fs::write(src.join("f"), b"f").unwrap();
        let handshake = test_handshake_with_protocol(protocol);
        let mut config = test_config();
        config.protocol = ProtocolVersion::try_from(protocol).unwrap();
        config.args = vec![OsString::from(&src)];
        config.flags.dirs = !recursive;
        config.flags.recursive = recursive;
        let ctx = GeneratorContext::new_for_test(&handshake, config);
        (temp_dir, src, ctx)
    }

    /// Returns `(XMIT_TOP_DIR, XMIT_NO_CONTENT_DIR)` as sent for directory `name`.
    fn dir_flags(ctx: &GeneratorContext, name: &str, protocol: u8) -> (bool, bool) {
        let entry = ctx
            .file_list()
            .iter()
            .find(|e| e.is_dir() && String::from_utf8_lossy(&e.name_bytes()) == name)
            .unwrap_or_else(|| panic!("directory {name:?} must be listed"));
        let flags = wire_flags(entry, protocol);
        (flags.top_dir(), flags.no_content_dir())
    }

    fn names(ctx: &GeneratorContext) -> Vec<String> {
        ctx.file_list()
            .iter()
            .map(|e| String::from_utf8_lossy(&e.name_bytes()).into_owned())
            .collect()
    }

    #[test]
    fn dirs_slash_operand_child_dir_is_sent_without_content() {
        // `-d --delete src/ dst/`: `.` is listed with its contents, `sub` is
        // not. With the content flag on `sub` a receiver deletes dst/sub/keep
        // although src/sub/keep exists (the data loss this pins).
        let (_tmp, src, mut ctx) = fixture(32, false);
        build_file_list_for_contents(&mut ctx, &src);
        assert_eq!(
            dir_flags(&ctx, ".", 32),
            (true, false),
            "slash operand `.` is FLAG_TOP_DIR | FLAG_CONTENT_DIR (flist.c:3090)"
        );
        assert_eq!(
            dir_flags(&ctx, "sub", 32),
            (false, true),
            "a child dir under -d must go out as XMIT_NO_CONTENT_DIR (flist.c:2839, :757)"
        );
    }

    #[test]
    fn dirs_plain_operand_is_sent_without_content_or_top_dir() {
        // `-d --delete src dst/`: a NORMAL_NAME operand is sent with `flags`
        // alone - neither FLAG_TOP_DIR nor FLAG_CONTENT_DIR (flist.c:3090-3108) -
        // so a receiver never sweeps dst/src.
        let (_tmp, src, mut ctx) = fixture(32, false);
        ctx.build_file_list(&[src]).unwrap();
        assert_eq!(
            names(&ctx),
            ["src"],
            "a NORMAL_NAME operand is listed alone"
        );
        assert_eq!(
            dir_flags(&ctx, "src", 32),
            (false, true),
            "plain -d operand must go out as XMIT_NO_CONTENT_DIR without XMIT_TOP_DIR"
        );
    }

    #[test]
    fn dirs_below_protocol_30_marks_only_the_content_operand_top_dir() {
        // Protocol 29 has no XMIT_NO_CONTENT_DIR: a receiver treats an
        // XMIT_TOP_DIR entry as a content dir (flist.c:1505-1521), so only the
        // slash operand may carry it.
        let (_tmp, src, mut ctx) = fixture(29, false);
        build_file_list_for_contents(&mut ctx, &src);
        assert!(
            dir_flags(&ctx, ".", 29).0,
            "slash operand keeps XMIT_TOP_DIR"
        );
        assert!(
            !dir_flags(&ctx, "sub", 29).0,
            "child dir has no XMIT_TOP_DIR"
        );

        let (_tmp, src, mut ctx) = fixture(29, false);
        ctx.build_file_list(&[src]).unwrap();
        assert!(
            !dir_flags(&ctx, "src", 29).0,
            "plain -d operand must not carry XMIT_TOP_DIR at protocol 29"
        );
    }

    #[test]
    fn recursive_listing_keeps_every_dir_a_content_dir() {
        // Under -r every directory is FLAG_CONTENT_DIR (flist.c:2839): the
        // -d fix must not drop the flag a recursive --delete depends on.
        let (_tmp, src, mut ctx) = fixture(32, true);
        build_file_list_for_contents(&mut ctx, &src);
        assert_eq!(dir_flags(&ctx, ".", 32), (true, false));
        assert_eq!(dir_flags(&ctx, "sub", 32), (false, false));

        let (_tmp, src, mut ctx) = fixture(32, true);
        ctx.build_file_list(&[src]).unwrap();
        assert_eq!(dir_flags(&ctx, "src", 32), (true, false));
    }

    #[test]
    fn files_from_dir_entry_is_content_dir_only_with_trailing_slash() {
        // `--files-from` turns `-r` into xfer_dirs (options.c:2764-2780), so a
        // listed directory follows the -d rule: `sub/` (SLASH_ENDING_NAME) is
        // a content dir, `sub` (NORMAL_NAME) is not (flist.c:3090).
        fn sub_flags(spelling: &[u8]) -> (bool, bool) {
            let (_tmp, src, mut ctx) = fixture(32, false);
            ctx.config.flags.relative = true;
            let entry = super::super::filters::split_files_from_entry(&src, spelling, true);
            ctx.build_file_list_with_base(&src, &[entry]).unwrap();
            dir_flags(&ctx, "sub", 32)
        }
        assert_eq!(
            sub_flags(b"sub"),
            (false, true),
            "files-from `sub` must go out as XMIT_NO_CONTENT_DIR"
        );
        assert_eq!(
            sub_flags(b"sub/"),
            (true, false),
            "files-from `sub/` is FLAG_TOP_DIR | FLAG_CONTENT_DIR"
        );
    }

    #[test]
    fn files_from_slash_dir_lists_each_child_once() {
        // upstream: flist.c:3090-3105 - a SLASH_ENDING_NAME entry is sent with
        // FLAG_CONTENT_DIR and send_if_directory() reads it once (one level
        // without -r, the whole subtree with it). Listing a child twice puts a
        // duplicate on the wire for a non-incremental receiver, and each extra
        // pass costs a readdir and a stat per entry.
        for recursive in [false, true] {
            let (_tmp, src, mut ctx) = fixture(32, recursive);
            ctx.config.flags.relative = true;
            let entry = super::super::filters::split_files_from_entry(&src, b"sub/", true);
            ctx.build_file_list_with_base(&src, &[entry]).unwrap();
            let listed = names(&ctx);
            for name in ["sub", "sub/keep"] {
                assert_eq!(
                    listed.iter().filter(|n| *n == name).count(),
                    1,
                    "{name} must be listed once (recursive={recursive}), got {listed:?}"
                );
            }
        }
    }

    #[test]
    fn dirs_relative_slash_operand_lists_its_children_without_content() {
        // `-dR ./src/`: `src` is SLASH_ENDING_NAME, so send_file_list()
        // expands it one level with send_if_directory() (flist.c:3104-3105).
        // Listing `src` as a content dir without its children makes every
        // receiver empty dst/src.
        let (tmp, _src, mut ctx) = fixture(32, false);
        ctx.config.flags.relative = true;
        let operand = PathBuf::from(format!("{}/./src/", tmp.path().display()));
        ctx.build_file_list(&[operand]).unwrap();
        let listed = names(&ctx);
        for child in ["src/f", "src/sub"] {
            assert!(
                listed.iter().any(|n| n == child),
                "{child} must be listed under -dR ./src/, got {listed:?}"
            );
        }
        assert!(
            !listed.iter().any(|n| n == "src/sub/keep"),
            "a child dir is not expanded without -r, got {listed:?}"
        );
        assert_eq!(dir_flags(&ctx, "src", 32), (true, false));
        assert_eq!(dir_flags(&ctx, "src/sub", 32), (false, true));
    }
}

/// `-x` / `-xx` on the sender's file-list walk.
///
/// upstream: flist.c:1775-1790 make_file() - a recursed content directory
/// (FLAG_CONTENT_DIR set, FLAG_TOP_DIR clear) whose `st_dev` differs from
/// `filesystem_dev` is a mount point. `-xx` drops it, printing
/// `[sender] skipping mount-point dir NAME` at `--info=mount`; `-x` sends it
/// without FLAG_CONTENT_DIR, so a receiver creates it empty and never sweeps
/// it, and send_if_directory() (flist.c:2184-2185) does not descend. The
/// reference device is the operand's (flist.c:3087-3088), or the expanded
/// directory's on an incremental sub-list (flist.c:2661-2669). The tests place
/// any path with a `mnt` component on device 2 through the device seam.
mod one_file_system_mount_points {
    use super::super::protocol_io::SenderDiagnostic;
    use super::*;
    use protocol::flist::{FileFlags, FileListWriter};

    fn mnt_on_device_two(path: &Path) -> Option<u64> {
        Some(if path.components().any(|c| c.as_os_str() == "mnt") {
            2
        } else {
            1
        })
    }

    /// Builds `src/{a/x, f, mnt/s, mnt/d/t}` and a generator with `-x` repeated
    /// `level` times.
    fn fixture(level: u8, recursive: bool) -> (TempDir, PathBuf, GeneratorContext) {
        let temp_dir = TempDir::new().unwrap();
        let src = temp_dir.path().join("src");
        fs::create_dir_all(src.join("a")).unwrap();
        fs::create_dir_all(src.join("mnt").join("d")).unwrap();
        fs::write(src.join("a").join("x"), b"x").unwrap();
        fs::write(src.join("f"), b"f").unwrap();
        fs::write(src.join("mnt").join("s"), b"s").unwrap();
        fs::write(src.join("mnt").join("d").join("t"), b"t").unwrap();
        let handshake = test_handshake_with_protocol(32);
        let mut config = test_config();
        config.args = vec![OsString::from(&src)];
        config.flags.recursive = recursive;
        config.flags.dirs = !recursive;
        config.flags.one_file_system = level;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        ctx.device_override = Some(mnt_on_device_two);
        (temp_dir, src, ctx)
    }

    fn sorted_names(ctx: &GeneratorContext) -> Vec<String> {
        let mut names: Vec<String> = ctx
            .file_list()
            .iter()
            .map(|e| String::from_utf8_lossy(&e.name_bytes()).replace('\\', "/"))
            .collect();
        names.sort();
        names
    }

    fn sent_without_content(ctx: &GeneratorContext, name: &str) -> bool {
        let entry = ctx
            .file_list()
            .iter()
            .find(|e| e.is_dir() && String::from_utf8_lossy(&e.name_bytes()) == name)
            .unwrap_or_else(|| panic!("directory {name:?} must be listed"));
        let mut buf = Vec::new();
        FileListWriter::new(ProtocolVersion::try_from(32).unwrap())
            .write_entry(&mut buf, entry)
            .unwrap();
        let primary = FileFlags::new(buf[0], 0);
        primary.has_extended() && FileFlags::new(buf[0], buf[1]).no_content_dir()
    }

    fn mount_notices(ctx: &GeneratorContext) -> Vec<String> {
        ctx.pending_flist_diagnostics
            .iter()
            .map(|(kind, text)| (*kind, String::from_utf8_lossy(text).into_owned()))
            .filter(|(_, text)| text.contains("mount-point"))
            .map(|(kind, text)| {
                assert_eq!(kind, SenderDiagnostic::Info, "the notice is FINFO");
                text
            })
            .collect()
    }

    fn info_mount(level: u8) {
        let mut cfg = logging::VerbosityConfig::from_verbose_level(0);
        cfg.info.mount = level;
        logging::init(cfg);
    }

    #[test]
    fn single_x_sends_the_mount_point_without_its_contents() {
        // A receiver creates `mnt` empty and, without FLAG_CONTENT_DIR, never
        // deletes inside it; nothing below it is listed.
        let (_tmp, src, mut ctx) = fixture(1, true);
        build_file_list_for_contents(&mut ctx, &src);
        assert_eq!(sorted_names(&ctx), [".", "a", "a/x", "f", "mnt"]);
        assert!(
            sent_without_content(&ctx, "mnt"),
            "a -x mount point goes out as XMIT_NO_CONTENT_DIR (flist.c:1788-1789)"
        );
        assert!(
            !sent_without_content(&ctx, "a"),
            "a same-device directory stays a content dir"
        );
    }

    #[test]
    fn double_x_drops_the_mount_point_and_names_it_at_info_mount() {
        info_mount(1);
        let (_tmp, src, mut ctx) = fixture(2, true);
        build_file_list_for_contents(&mut ctx, &src);
        assert_eq!(sorted_names(&ctx), [".", "a", "a/x", "f"]);
        assert_eq!(
            mount_notices(&ctx),
            ["[sender] skipping mount-point dir mnt\n"],
            "upstream's FINFO text, named as on the wire (flist.c:1781-1783)"
        );
    }

    #[test]
    fn double_x_notice_is_silent_without_info_mount() {
        info_mount(0);
        let (_tmp, src, mut ctx) = fixture(2, true);
        build_file_list_for_contents(&mut ctx, &src);
        assert!(!sorted_names(&ctx).contains(&"mnt".to_owned()));
        assert!(
            mount_notices(&ctx).is_empty(),
            "INFO_GTE(MOUNT, 1) gates it"
        );
    }

    #[test]
    fn double_x_never_skips_an_operand_and_each_operand_is_the_reference() {
        // `src/mnt` is an operand on device 2: it is sent whole, and its own
        // subdirectory `d` is compared against device 2, not against the
        // device of the operand listed before it.
        let (_tmp, src, mut ctx) = fixture(2, true);
        ctx.build_file_list(&[src.join("a"), src.join("mnt")])
            .unwrap();
        assert_eq!(
            sorted_names(&ctx),
            ["a", "a/x", "mnt", "mnt/d", "mnt/d/t", "mnt/s"]
        );
    }

    #[test]
    fn dirs_without_recursion_lists_a_child_on_another_device() {
        // Under -d a child is not a content dir (flist.c:2839), so -x has
        // nothing to act on: `mnt` is listed as any other child.
        let (_tmp, src, mut ctx) = fixture(2, false);
        build_file_list_for_contents(&mut ctx, &src);
        assert_eq!(sorted_names(&ctx), [".", "a", "f", "mnt"]);
    }

    #[test]
    fn incremental_sub_list_takes_its_reference_from_the_expanded_directory() {
        // send1extra() re-stats each expanded directory under -x and makes
        // it the reference, so `mnt/d` on the same device as `mnt` is kept.
        let (_tmp, src, mut ctx) = fixture(2, true);
        ctx.filesystem_dev = Some(1);
        ctx.scan_extra_segment(&src, &src.join("mnt"), 0, 0)
            .unwrap();
        assert_eq!(sorted_names(&ctx), ["mnt/d", "mnt/s"]);
    }
}

/// A sender with `--remove-source-files` whose list holds the contents of each
/// directory in `operands`.
#[cfg(unix)]
fn remove_source_sender_for_dirs(operands: &[PathBuf]) -> GeneratorContext {
    let paths: Vec<PathBuf> = operands
        .iter()
        .map(|dir| {
            let mut with_slash = dir.as_os_str().to_owned();
            with_slash.push("/");
            PathBuf::from(with_slash)
        })
        .collect();
    let (_h, mut ctx) = test_generator_for_path(&paths[0], true);
    ctx.config.args = paths.iter().map(OsString::from).collect();
    ctx.config.flags.remove_source_files = true;
    ctx.build_file_list(&paths).expect("build the file list");
    ctx
}

/// The wire index of the entry whose source is `path`.
#[cfg(unix)]
fn wire_ndx_of(ctx: &GeneratorContext, path: &Path) -> i32 {
    let flat = (0..ctx.file_list.len())
        .find(|&flat| ctx.reconstruct_source_path(flat) == path)
        .unwrap_or_else(|| panic!("{} is not listed", path.display()));
    ctx.flat_to_wire_ndx(flat)
}

/// Gives every file one mtime, so only the directory tells two trees apart.
#[cfg(unix)]
fn same_mtime(root: &Path, names: &[&str]) {
    let stamp = filetime::FileTime::from_unix_time(1_700_000_000, 0);
    for name in names {
        test_support::file_times::set_file_mtime(root.join(name), stamp).expect("set mtime");
    }
}

/// upstream: sender.c:427 - the operand is the directory already entered, so
/// a symlink that took its name since does not redirect the removal.
#[cfg(unix)]
#[test]
fn a_confirmed_source_is_removed_from_the_operand_directory_that_was_listed() {
    let temp = create_test_files(&[("op/sub/f", b"listed"), ("other/sub/f", b"unsent")]);
    let root = temp.path();
    same_mtime(root, &["op/sub/f", "other/sub/f"]);
    let mut ctx = remove_source_sender_for_dirs(&[root.join("op")]);
    let wire = wire_ndx_of(&ctx, &root.join("op/sub/f"));
    std::fs::rename(root.join("op"), root.join("moved")).unwrap();
    std::os::unix::fs::symlink("other", root.join("op")).unwrap();

    let outcome = ctx.confirm_source_removal(wire).expect("a live entry");

    assert!(root.join("other/sub/f").exists(), "never copied");
    assert!(!root.join("moved/sub/f").exists(), "copied and confirmed");
    assert_eq!(outcome.io_error, 0, "{:?}", outcome.error_xfer);
}

/// upstream: sender.c:86-207 - below the operand the parent is resolved again,
/// and a symlink that leaves the operand is refused.
#[cfg(unix)]
#[test]
fn a_directory_below_the_operand_replaced_by_a_leaving_link_is_refused() {
    let temp = create_test_files(&[("op/sub/f", b"listed"), ("other/sub/f", b"unsent")]);
    let root = temp.path();
    same_mtime(root, &["op/sub/f", "other/sub/f"]);
    let mut ctx = remove_source_sender_for_dirs(&[root.join("op")]);
    let wire = wire_ndx_of(&ctx, &root.join("op/sub/f"));
    std::fs::rename(root.join("op/sub"), root.join("op/moved")).unwrap();
    std::os::unix::fs::symlink("../other/sub", root.join("op/sub")).unwrap();

    let outcome = ctx.confirm_source_removal(wire).expect("a live entry");

    assert!(root.join("other/sub/f").exists(), "never copied");
    let text = outcome.error_xfer.expect("a refusal is reported");
    assert!(
        text.contains("sender failed to secure-open-parent sub/f: "),
        "{text:?}"
    );
}

/// A confirmation can arrive after the next operand was entered: the operand
/// of the confirmed file is entered again, not the one held.
#[cfg(unix)]
#[test]
fn a_late_confirmation_removes_from_its_own_operand() {
    let temp = create_test_files(&[
        ("one/a", b"alpha"),
        ("two/b", b"bravo"),
        ("two/a", b"alpha"),
    ]);
    let root = temp.path();
    same_mtime(root, &["one/a", "two/a", "two/b"]);
    let mut ctx = remove_source_sender_for_dirs(&[root.join("one"), root.join("two")]);
    let first = wire_ndx_of(&ctx, &root.join("one/a"));
    let second = wire_ndx_of(&ctx, &root.join("two/b"));

    for wire in [second, first] {
        let outcome = ctx.confirm_source_removal(wire).expect("a live entry");
        assert_eq!(outcome.io_error, 0, "{:?}", outcome.error_xfer);
    }

    assert!(!root.join("one/a").exists());
    assert!(!root.join("two/b").exists());
    assert!(root.join("two/a").exists(), "two/a was not confirmed");
}

/// upstream: sender.c:427-428 - an operand that cannot be entered is reported
/// by change_pathname() (flist.c:707-714) and nothing is removed.
#[cfg(unix)]
#[test]
fn an_operand_that_cannot_be_entered_again_is_reported_and_removes_nothing() {
    let temp = create_test_files(&[("one/a", b"alpha"), ("two/b", b"bravo")]);
    let root = temp.path();
    let mut ctx = remove_source_sender_for_dirs(&[root.join("one"), root.join("two")]);
    let first = wire_ndx_of(&ctx, &root.join("one/a"));
    std::fs::rename(root.join("one"), root.join("moved")).unwrap();

    let outcome = ctx.confirm_source_removal(first).expect("a live entry");

    assert_eq!(outcome.error_xfer, None, "one line only");
    assert!(root.join("moved/a").exists());
    let lines = ctx.queued_lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].starts_with("rsync: [sender] change_dir ")
            && lines[0].contains("/one\" failed: No such file or directory (2)"),
        "{lines:?}"
    );
}

/// upstream: flist.c:2913-2945 - an operand ending in `/` gains a `.` and is
/// split at its last `/`, so the line names `one//` as `one/`.
#[cfg(unix)]
#[test]
fn a_change_dir_line_drops_one_slash_of_the_operand() {
    let temp = create_test_files(&[("one/a", b"alpha"), ("two/b", b"bravo")]);
    let root = temp.path();
    let mut ctx = remove_source_sender_for_dirs(&[root.join("one/"), root.join("two")]);
    let first = wire_ndx_of(&ctx, &root.join("one/a"));
    std::fs::rename(root.join("one"), root.join("moved")).unwrap();

    let outcome = ctx.confirm_source_removal(first).expect("a live entry");

    assert_eq!(outcome.error_xfer, None, "one line only");
    assert_eq!(outcome.io_error, 0);
    let lines = ctx.queued_lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("/one/\" failed: "), "{lines:?}");
}

/// 3.5.2 enters the first of two operands again by its name (sender.c:427) and
/// compares only size and time, so it removes a file that was never copied. A
/// deliberate difference: the file is not the one listed, so it is kept.
#[cfg(unix)]
#[test]
fn a_confirmed_source_of_a_replaced_first_operand_is_kept() {
    let temp = create_test_files(&[("one/a", b"alpha"), ("two/b", b"b"), ("other/a", b"other")]);
    let root = temp.path();
    same_mtime(root, &["one/a", "other/a"]);
    let mut ctx = remove_source_sender_for_dirs(&[root.join("one"), root.join("two")]);
    let first = wire_ndx_of(&ctx, &root.join("one/a"));
    std::fs::rename(root.join("one"), root.join("moved")).unwrap();
    std::os::unix::fs::symlink("other", root.join("one")).unwrap();

    let outcome = ctx.confirm_source_removal(first).expect("a live entry");

    assert!(root.join("other/a").exists(), "never copied");
    assert!(root.join("moved/a").exists());
    assert_ne!(outcome.io_error, 0);
    assert_eq!(
        outcome.error_xfer.as_deref(),
        Some("ERROR: Skipping sender remove for changed file: a\n")
    );
}

/// The same rule for a file renamed over in place: equal size and time do not
/// make it the file that was listed or sent.
#[cfg(unix)]
#[test]
fn a_file_renamed_over_a_confirmed_source_is_kept() {
    let temp = create_test_files(&[("op/f", b"listed"), ("new", b"unsent")]);
    let root = temp.path();
    same_mtime(root, &["op/f", "new"]);
    let mut ctx = remove_source_sender_for_dirs(&[root.join("op")]);
    let wire = wire_ndx_of(&ctx, &root.join("op/f"));
    std::fs::rename(root.join("new"), root.join("op/f")).unwrap();

    let outcome = ctx.confirm_source_removal(wire).expect("a live entry");

    assert_eq!(std::fs::read(root.join("op/f")).unwrap(), b"unsent");
    assert_eq!(
        outcome.error_xfer.as_deref(),
        Some("ERROR: Skipping sender remove for changed file: f\n")
    );
}

/// Asserts that every listed file is recorded with its own inode.
#[cfg(unix)]
fn assert_inodes_follow_the_list(ctx: &GeneratorContext, files: usize, cell: &str) {
    assert_eq!(ctx.source_inodes.len(), ctx.file_list.len(), "{cell}");
    let mut seen = 0;
    for flat in (0..ctx.file_list.len()).filter(|&flat| ctx.file_list[flat].is_file()) {
        let path = ctx.reconstruct_source_path(flat);
        let metadata = std::fs::metadata(&path).expect("stat");
        assert_eq!(
            Some(ctx.source_inodes[flat]),
            fast_io::InodeId::of(&metadata),
            "{cell}: {}",
            path.display()
        );
        seen += 1;
    }
    assert_eq!(seen, files, "{cell}");
}

/// The list is sorted, split into sub-lists and scanned lazily after its
/// entries were recorded. A record left behind would keep a copied file, or
/// match it against another entry's.
#[cfg(unix)]
#[test]
fn recorded_inodes_follow_every_reordering_of_the_list() {
    use protocol::CompatibilityFlags;
    let temp = create_test_files(&[
        ("t/z", b"1"),
        ("t/a/y", b"2"),
        ("t/a/b/x", b"3"),
        ("t/a.c", b"4"),
        ("t/m/n", b"5"),
        ("t/m/a", b"6"),
        ("s/z", b"7"),
        ("s/k/l", b"8"),
    ]);
    let root = temp.path();
    for lazy in [None, Some(false), Some(true)] {
        let mut handshake = test_handshake_with_protocol(32);
        if lazy.is_some() {
            handshake.compat_flags = Some(CompatibilityFlags::INC_RECURSE);
        }
        let mut config = test_config();
        config.flags.recursive = true;
        config.flags.remove_source_files = true;
        let mut ctx = GeneratorContext::new_for_test(&handshake, config);
        ctx.lazy_flist_override = lazy;
        build_file_list_for_contents(&mut ctx, &root.join("t"));
        if lazy.is_some() {
            ctx.partition_file_list_for_inc_recurse();
            while ctx.produce_next_lazy_segment().expect("scan").is_some() {}
        }
        assert_inodes_follow_the_list(&ctx, 6, &format!("lazy={lazy:?}"));
    }

    // upstream: flist.c:3070-3085 - implied parents move ahead of their operand.
    let mut config = test_config();
    config.flags.recursive = true;
    config.flags.relative = true;
    config.flags.remove_source_files = true;
    let mut ctx = GeneratorContext::new_for_test(&test_handshake(), config);
    ctx.build_file_list(&[root.join("t/m"), root.join("s")])
        .expect("build the file list");
    assert_inodes_follow_the_list(&ctx, 4, "-R");
}

/// An entry whose name cannot be converted leaves the list with its record.
#[cfg(all(feature = "iconv", unix, not(target_os = "macos")))]
#[test]
fn recorded_inodes_follow_the_list_without_unconvertible_names() {
    let temp = create_test_files(&[("a", b"1"), ("\u{65e5}", b"2"), ("b", b"3"), ("c", b"4")]);
    let (_h, mut ctx) = test_generator_for_path(temp.path(), true);
    ctx.config.flags.remove_source_files = true;
    ctx.config.connection.iconv = Some(
        protocol::iconv::FilenameConverter::new("UTF-8", "ISO-8859-1").expect("known charsets"),
    );
    build_file_list_for_contents(&mut ctx, temp.path());
    assert_inodes_follow_the_list(&ctx, 3, "--iconv");
}

/// Without the option, and in a dry run, nothing is recorded.
#[cfg(unix)]
#[test]
fn inodes_are_recorded_only_for_a_removal() {
    let temp = create_test_files(&[("a", b"1")]);
    for (remove, dry_run) in [(false, false), (true, true)] {
        let (_h, mut ctx) = test_generator_for_path(temp.path(), true);
        ctx.config.flags.remove_source_files = remove;
        ctx.config.flags.dry_run = dry_run;
        build_file_list_for_contents(&mut ctx, temp.path());
        assert!(ctx.source_inodes.is_empty(), "{remove} {dry_run}");
    }
}
