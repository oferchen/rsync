// Which directories a recorded batch marks as listed without their contents.
//
// A replay with `--delete` empties every directory that lacks the mark of what
// the batch does not list (generator.c:417), so a missing mark loses files.

/// Records a copy of `operand` (below the source) and returns
/// `(name, top_dir, content_dir)` for every directory of the batch. The source
/// holds `mnt/f`, on another device, and `sub/f`.
fn recorded_directory_flags(
    protocol: i32,
    operand: &str,
    options: LocalCopyOptions,
) -> Vec<(String, bool, bool)> {
    let temp = create_tempdir();
    let source = temp.path().join("src");
    for dir in ["mnt", "sub"] {
        fs::create_dir_all(source.join(dir)).expect("create source");
        fs::write(source.join(dir).join("f"), b"data").expect("write source");
    }
    let dest = temp.path().join("dst");
    fs::create_dir(&dest).expect("create destination");
    let config = |mode| {
        let path = temp.path().join("batch").to_string_lossy().into_owned();
        let config = crate::batch::BatchConfig::new(mode, path, protocol);
        if protocol < 30 {
            return config;
        }
        let flags = protocol::CompatibilityFlags::SAFE_FILE_LIST
            | protocol::CompatibilityFlags::VARINT_FLIST_FLAGS;
        config.with_compat_flags(flags.bits() as i32)
    };

    let mut writer = crate::batch::BatchWriter::new(config(crate::batch::BatchMode::Write))
        .expect("create batch writer");
    writer
        .write_header(crate::batch::BatchFlags {
            recurse: options.recursive_enabled(),
            ..Default::default()
        })
        .expect("write batch header");
    let writer = std::sync::Arc::new(std::sync::Mutex::new(writer));
    let mut named = source.into_os_string();
    named.push(operand);
    let plan = LocalCopyPlan::from_operands_with_relative(
        &[named, dest.into_os_string()],
        options.relative_paths_enabled(),
    )
    .expect("plan");
    with_device_id_override(
        |path, _| Some(if path.ends_with("mnt") { 2 } else { 1 }),
        || {
            plan.execute_with_options(
                LocalCopyExecution::Apply,
                options.batch_writer(Some(std::sync::Arc::clone(&writer))),
            )
        },
    )
    .expect("recording copy succeeds");
    std::sync::Arc::try_unwrap(writer)
        .expect("writer uniquely owned")
        .into_inner()
        .expect("writer mutex not poisoned")
        .finalize()
        .expect("finalize batch writer");

    let mut reader = crate::batch::BatchReader::new(config(crate::batch::BatchMode::Read))
        .expect("open batch reader");
    reader.read_header().expect("read batch header");
    let mut dirs: Vec<_> = reader
        .read_protocol_flist()
        .expect("decode file list")
        .iter()
        .filter(|entry| entry.is_dir())
        .map(|entry| {
            let name = entry.name().to_string();
            (name, entry.top_dir(), entry.content_dir())
        })
        .collect();
    dirs.sort();
    dirs
}

fn directory_flags(name: &str, top_dir: bool, content_dir: bool) -> (String, bool, bool) {
    (name.to_string(), top_dir, content_dir)
}

/// Without `-r` only an operand that ends in a slash is entered (flist.c:2762,
/// :3003-3024).
#[test]
fn a_batch_marks_directories_that_dirs_does_not_enter() {
    let options = || LocalCopyOptions::default().recursive(false).dirs(true);
    for protocol in [30, 32] {
        assert_eq!(
            recorded_directory_flags(protocol, "/", options()),
            [
                directory_flags(".", true, true),
                directory_flags("mnt", false, false),
                directory_flags("sub", false, false),
            ],
            "protocol {protocol}"
        );
        assert_eq!(
            recorded_directory_flags(protocol, "/sub", options()),
            [directory_flags("sub", false, false)],
            "protocol {protocol}"
        );
    }
    // With `--relative` a slash at the end keeps the name (SLASH_ENDING_NAME),
    // and the contents are listed all the same.
    let relative = || options().relative_paths(true);
    for protocol in [29, 30, 32] {
        assert_eq!(
            recorded_directory_flags(protocol, "/./sub/", relative()),
            [directory_flags("sub", true, true)],
            "protocol {protocol}"
        );
    }
    // Below protocol 30 there is no such mark: the directory is just not a top
    // directory, which is where a replay starts to delete (flist.c:1486-1505).
    assert!(!recorded_directory_flags(29, "/sub", options())[0].1);
}

/// A single `-x` lists a mount point without its contents (flist.c:1727-1730).
#[test]
fn a_batch_marks_a_mount_point_that_one_file_system_does_not_enter() {
    let options = LocalCopyOptions::default().one_file_system(true);
    assert_eq!(
        recorded_directory_flags(32, "/", options),
        [
            directory_flags(".", true, true),
            directory_flags("mnt", false, false),
            directory_flags("sub", false, true),
        ]
    );
}
