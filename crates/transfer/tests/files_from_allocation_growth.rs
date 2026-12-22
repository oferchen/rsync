//! Building a `--files-from` list costs the same per line however long the
//! list is.
//!
//! rsync 3.5.2 carries one path from line to line, the `lastpath` of
//! `send_implied_dirs()` (flist.c:2455-2540). A sender that copied the set of
//! every directory sent so far for each line did quadratic work, and a
//! 20,000-line list ran for minutes. Allocated bytes grow with that work and
//! do not depend on the speed or load of the machine, so they are measured
//! instead of time.

use std::fs;
use std::io::Cursor;

use protocol::ProtocolVersion;
use transfer::{
    GeneratorContext, HandshakeResult, ServerConfig, ServerRole, TransferPhase, TransferPipeline,
};

#[global_allocator]
static ALLOCATOR: dhat::Alloc = dhat::Alloc;

/// Bytes allocated while building the list of `lines` files, each in its own
/// directory.
fn bytes_to_build(lines: usize) -> u64 {
    let scratch = tempfile::TempDir::new().expect("tempdir");
    let src = scratch.path().join("src");
    let mut list = String::new();
    for i in 0..lines {
        let dir = format!("d{i:05}");
        fs::create_dir_all(src.join(&dir)).expect("mkdir");
        fs::write(src.join(&dir).join("f"), b"f").expect("write");
        list.push_str(&dir);
        list.push_str("/f\n");
    }
    let list_path = scratch.path().join("list");
    fs::write(&list_path, list).expect("write list");

    let mut config = ServerConfig::from_flag_string_and_args(
        ServerRole::Generator,
        "-logDtpR.iLsfxCIvu".to_owned(),
        vec![src.clone().into_os_string()],
    )
    .expect("server config");
    config.file_selection.files_from_path = Some(list_path.to_string_lossy().into_owned());
    config.connection.client_mode = true;
    let handshake = HandshakeResult {
        protocol: ProtocolVersion::try_from(32u8).expect("protocol"),
        buffered: Vec::new(),
        compat_exchanged: true,
        client_args: None,
        io_timeout: None,
        negotiated_algorithms: None,
        compat_flags: None,
        checksum_seed: 0,
    };
    let mut pipeline = TransferPipeline::new(ServerRole::Generator);
    pipeline
        .advance_to(TransferPhase::FilterExchange)
        .and_then(|()| pipeline.advance_to(TransferPhase::FileListTransfer))
        .expect("advance to FileListTransfer");
    let mut ctx = GeneratorContext::new(&handshake, config, pipeline);
    let entries = ctx
        .resolve_files_from_paths(std::slice::from_ref(&src), &mut Cursor::new(Vec::new()))
        .expect("resolve lines")
        .expect("the list is active");
    assert_eq!(entries.len(), lines);

    let before = dhat::HeapStats::get().total_bytes;
    ctx.build_file_list_with_base(&src, &entries)
        .expect("build list");
    let after = dhat::HeapStats::get().total_bytes;
    assert_eq!(
        ctx.file_list().len(),
        2 * lines,
        "each file and its directory"
    );
    after - before
}

/// Four times the lines may allocate about four times the bytes. The set
/// copied per line allocated about sixteen times as many.
#[test]
fn allocated_bytes_grow_linearly_with_the_line_count() {
    let _profiler = dhat::Profiler::builder().testing().build();
    let small = bytes_to_build(500);
    let large = bytes_to_build(2000);
    assert!(
        large < 6 * small,
        "500 lines allocated {small} bytes, 2000 lines {large}"
    );
}
