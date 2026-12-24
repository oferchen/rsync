//! What a new file takes over from its source without an option, on Windows,
//! and what an existing file keeps.
//!
//! A local copy made new files with `CopyFileExW` before, which keeps hidden,
//! system and read-only files as they are and an encrypted file encrypted. No
//! upstream counterpart but for read-only: `rsync.c:464-486` `dest_mode()`.
#![cfg(windows)]

use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, Stdio};

const READ_ONLY: u32 = 0x1;
const HIDDEN: u32 = 0x2;
const SYSTEM: u32 = 0x4;
const ENCRYPTED: u32 = 0x4000;

fn attributes(path: &Path) -> u32 {
    let found = fs::metadata(path).expect("metadata").file_attributes();
    found & (READ_ONLY | HIDDEN | SYSTEM | ENCRYPTED)
}

fn run(program: &str, args: &[&str], dir: &Path) -> std::process::Output {
    let output = Command::new(program)
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .expect(program);
    assert!(output.status.success(), "{program} {args:?}: {output:?}");
    output
}

#[test]
fn a_new_file_is_like_its_source_on_every_write_path() {
    let sources = [
        ("hidden", HIDDEN, "+h"),
        ("system", SYSTEM, "+s"),
        ("readonly", READ_ONLY, "+r"),
    ];
    let mut wrong = Vec::new();
    for options in [
        &["-r"][..],
        &["-rtp"],
        &["-rS"],
        &["-r", "--partial"],
        &["-r", "--delay-updates"],
        &["-r", "--no-whole-file"],
    ] {
        let temp = tempfile::tempdir().expect("tempdir");
        let src = temp.path().join("src");
        fs::create_dir(&src).expect("src");
        for name in ["hidden", "system", "readonly", "encrypted", "plain"] {
            fs::write(src.join(name), "data").expect(name);
        }
        for (name, _, flag) in sources {
            run("attrib", &[flag, name], &src);
        }
        run("cipher", &["/e", "/a", "encrypted"], &src);

        let mut args = options.to_vec();
        args.extend(["src/", "dest/"]);
        let output = run(env!("CARGO_BIN_EXE_oc-rsync"), &args, temp.path());
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("not encrypted") {
            wrong.push(format!("{options:?}: {stderr}"));
        }
        let expected = sources
            .map(|(name, kept, _)| (name, kept))
            .into_iter()
            .chain([("encrypted", ENCRYPTED), ("plain", 0)]);
        for (name, kept) in expected {
            let copied = temp.path().join("dest").join(name);
            let found = attributes(&copied);
            if found != kept || fs::read(&copied).expect(name) != b"data" {
                wrong.push(format!("{options:?} {name}: {found:#x}, not {kept:#x}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// An existing file keeps its own attributes when only its data is updated.
#[test]
fn an_updated_file_does_not_become_hidden() {
    let temp = tempfile::tempdir().expect("tempdir");
    for (side, data) in [("src", "new data"), ("dest", "old")] {
        fs::create_dir(temp.path().join(side)).expect(side);
        fs::write(temp.path().join(side).join("f"), data).expect(side);
    }
    run("attrib", &["+h", "f"], &temp.path().join("src"));
    run(
        env!("CARGO_BIN_EXE_oc-rsync"),
        &["-r", "src/", "dest/"],
        temp.path(),
    );
    let updated = temp.path().join("dest").join("f");
    assert_eq!(fs::read(&updated).expect("f"), b"new data");
    assert_eq!(attributes(&updated), 0);
}

/// The read-only attribute protects the content of a file, not its name, so an
/// update replaces the file, as rsync does under Unix and Cygwin.
#[test]
fn a_read_only_file_is_updated() {
    for options in [
        &["-rtp"][..],
        &["-rtp", "--backup"],
        &["-rtp", "--delay-updates"],
        &["-rtp", "--no-whole-file"],
    ] {
        let temp = tempfile::tempdir().expect("tempdir");
        let source = temp.path().join("src");
        fs::create_dir(&source).expect("src");
        for data in ["old", "new data"] {
            if source.join("f").exists() {
                run("attrib", &["-r", "f"], &source);
            }
            fs::write(source.join("f"), data).expect("f");
            run("attrib", &["+r", "f"], &source);
            let mut args = options.to_vec();
            args.extend(["src/", "dest/"]);
            run(env!("CARGO_BIN_EXE_oc-rsync"), &args, temp.path());
        }
        let updated = temp.path().join("dest").join("f");
        assert_eq!(fs::read(&updated).expect("f"), b"new data", "{options:?}");
        assert_eq!(attributes(&updated), READ_ONLY, "{options:?}");
        if options.contains(&"--backup") {
            let backup = temp.path().join("dest").join("f~");
            assert_eq!(fs::read(backup).expect("f~"), b"old");
        }
    }
}
