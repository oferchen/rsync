//! A local copy on volumes that are not NTFS: on ReFS a new file shares the
//! blocks of its source, and FAT has no named streams for `-X`.
//!
//! Each volume is a virtual disk that the test makes, so it needs an
//! administrator and `diskpart`; it fails without them.
#![cfg(windows)]

use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A volume mounted at a folder until the value is dropped.
struct Volume {
    disk: PathBuf,
    script: PathBuf,
    mount: PathBuf,
}

impl Volume {
    fn new(dir: &Path, file_system: &str) -> Self {
        let volume = Self {
            disk: dir.join("volume.vhdx"),
            script: dir.join("diskpart.txt"),
            mount: dir.join("mount"),
        };
        fs::create_dir(&volume.mount).expect("mount folder");
        let (disk, mount) = (volume.disk.display(), volume.mount.display());
        volume.diskpart(&format!(
            "create vdisk file=\"{disk}\" maximum=4096 type=expandable\n\
             attach vdisk\n\
             create partition primary\n\
             format fs={file_system} quick\n\
             assign mount=\"{mount}\"\n"
        ));
        volume
    }

    fn diskpart(&self, commands: &str) {
        fs::write(&self.script, commands).expect("write the diskpart script");
        let output = Command::new("diskpart")
            .arg("/s")
            .arg(&self.script)
            .stdin(Stdio::null())
            .output()
            .expect("run diskpart");
        assert!(
            output.status.success(),
            "diskpart: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

impl Drop for Volume {
    fn drop(&mut self) {
        let disk = self.disk.display();
        let commands = format!("select vdisk file=\"{disk}\"\ndetach vdisk\n");
        if fs::write(&self.script, commands).is_ok() {
            let _ = Command::new("diskpart")
                .arg("/s")
                .arg(&self.script)
                .stdin(Stdio::null())
                .output();
        }
    }
}

/// Copies `src/` to `dest/` in `dir` and returns the statistics.
fn copy(dir: &Path, options: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_oc-rsync"))
        .args(["-r", "--stats", "--info=copy"])
        .args(options)
        .args(["src/", "dest/"])
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .expect("run oc-rsync");
    let shown = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "{options:?}: {shown}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    shown
}

#[test]
fn a_new_file_on_refs_is_a_clone() {
    let temp = tempfile::tempdir().expect("tempdir");
    let volume = Volume::new(temp.path(), "refs");
    let dir = &volume.mount;
    fs::create_dir(dir.join("src")).expect("source");
    // Not a multiple of a cluster, which is what the clone works in.
    let content: Vec<u8> = (0..300_001u32).map(|at| (at % 251) as u8).collect();
    let (source, copied) = (dir.join("src/f"), dir.join("dest/f"));
    fs::write(&source, &content).expect("write source");
    fs::write(dir.join("src/f:note"), b"stream").expect("write stream");

    let shown = copy(dir, &["-X"]);
    assert!(shown.contains("ReFS reflink"), "{shown}");
    assert_eq!(fs::read(&copied).expect("read copy"), content);
    assert_eq!(
        fs::read(dir.join("dest/f:note")).expect("read stream"),
        b"stream"
    );

    // The two share blocks, not their later changes.
    let mut file = fs::OpenOptions::new()
        .write(true)
        .open(&source)
        .expect("open source");
    file.seek(SeekFrom::Start(100_000)).expect("seek");
    file.write_all(b"changed").expect("change source");
    drop(file);
    assert_eq!(fs::read(&copied).expect("read copy"), content);

    fs::remove_file(&copied).expect("remove copy");
    let shown = copy(dir, &["--no-cow"]);
    assert!(!shown.contains("ReFS reflink"), "{shown}");
    assert_eq!(
        fs::read(&copied).expect("read copy"),
        fs::read(&source).expect("read source")
    );
}

/// No streams at the destination is no error for a file that has none; one
/// that has some is delivered, and the loss is reported.
///
/// upstream: xattrs.c:166 `get_xattr_names()`, xattrs.c:1063-1068
/// `rsync_xal_set()`.
#[test]
fn a_volume_without_streams_loses_only_streams() {
    for file_system in ["fat32", "exfat"] {
        let temp = tempfile::tempdir().expect("tempdir");
        let volume = Volume::new(temp.path(), file_system);
        let source = temp.path().join("src");
        fs::create_dir(&source).expect("source");
        fs::write(source.join("plain"), b"data").expect("plain");
        let run = || {
            let output = Command::new(env!("CARGO_BIN_EXE_oc-rsync"))
                .args(["-rXI", "src/", "mount/dest/"])
                .current_dir(temp.path())
                .stdin(Stdio::null())
                .output()
                .expect("run oc-rsync");
            let said = String::from_utf8_lossy(&output.stderr).into_owned();
            (output.status.code(), said)
        };
        // The second run updates an existing file.
        for turn in ["new", "existing"] {
            let (code, said) = run();
            assert_eq!(code, Some(0), "{file_system}, {turn}: {said}");
        }

        fs::write(source.join("noted"), b"more").expect("noted");
        fs::write(source.join("noted:note"), b"stream").expect("stream");
        let (code, said) = run();
        assert_eq!(code, Some(23), "{file_system}: {said}");
        assert!(said.contains("noted"), "{file_system}: {said}");
        assert!(!said.contains("plain"), "{file_system}: {said}");
        assert!(!said.contains("vanished"), "{file_system}: {said}");
        for (name, data) in [("plain", b"data"), ("noted", b"more")] {
            let copied = volume.mount.join("dest").join(name);
            assert_eq!(fs::read(copied).expect(name), data, "{file_system}");
        }
    }
}
