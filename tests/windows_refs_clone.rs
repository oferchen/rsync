//! A local copy on a ReFS volume shares the blocks of a new file with its
//! source.
//!
//! The volume is a virtual disk that the test makes, so it needs an
//! administrator and `diskpart`; it fails without them.
#![cfg(windows)]

use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A ReFS volume mounted at a folder until the value is dropped.
struct Volume {
    disk: PathBuf,
    script: PathBuf,
    mount: PathBuf,
}

impl Volume {
    fn new(dir: &Path) -> Self {
        let volume = Self {
            disk: dir.join("refs.vhdx"),
            script: dir.join("diskpart.txt"),
            mount: dir.join("mount"),
        };
        fs::create_dir(&volume.mount).expect("mount folder");
        let (disk, mount) = (volume.disk.display(), volume.mount.display());
        volume.diskpart(&format!(
            "create vdisk file=\"{disk}\" maximum=4096 type=expandable\n\
             attach vdisk\n\
             create partition primary\n\
             format fs=refs quick\n\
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
    let volume = Volume::new(temp.path());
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
