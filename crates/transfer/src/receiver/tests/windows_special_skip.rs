//! Devices, FIFOs and sockets on Windows, which has no call to make them.
//!
//! upstream: rsync 3.5.3 generator.c recv_generator() decides per type whether
//! the node is tried, and atomic_create() reports one that cannot be made.

use std::io::{self, Write};

use protocol::ProtocolVersion;
use protocol::flist::FileEntry;

use super::super::ReceiverContext;
use super::support::test_handshake;
use crate::config::ServerConfig;
use crate::flags::ParsedServerFlags;
use crate::role::ServerRole;
use crate::writer::MsgInfoSender;

/// What a server sends its client about the entries.
#[derive(Default)]
struct Reports {
    warnings: Vec<String>,
    errors: Vec<String>,
}

impl Write for Reports {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MsgInfoSender for Reports {
    fn send_msg_warning(&mut self, data: &[u8]) -> io::Result<()> {
        self.warnings
            .push(String::from_utf8_lossy(data).into_owned());
        Ok(())
    }
    fn send_msg_error_xfer(&mut self, data: &[u8]) -> io::Result<()> {
        self.errors.push(String::from_utf8_lossy(data).into_owned());
        Ok(())
    }
}

/// A receiver of `rsync -rpD`: `-D` implies `--devices` and `--specials`.
fn receiver_config() -> ServerConfig {
    ServerConfig {
        role: ServerRole::Receiver,
        protocol: ProtocolVersion::try_from(32u8).unwrap(),
        flag_string: "-Dpre.".to_owned(),
        flags: ParsedServerFlags {
            devices: true,
            specials: true,
            perms: true,
            ..Default::default()
        },
        args: vec![std::ffi::OsString::from(".")],
        ..Default::default()
    }
}

/// Runs the pass over a FIFO, a device and a socket, each with an old file of
/// its name. Returns the names of the errors and of the warnings, and whether
/// the exit code becomes 23. Every old file must stay.
fn run(change: impl FnOnce(&mut ServerConfig)) -> (Vec<&'static str>, Vec<&'static str>, bool) {
    const NAMES: [&str; 3] = ["pipe", "device", "socket"];
    let tmp = tempfile::tempdir().expect("tempdir");
    let dest = tmp.path();
    for name in NAMES {
        std::fs::write(dest.join(name), "old").expect("old file");
    }
    let mut config = receiver_config();
    change(&mut config);
    let handshake = test_handshake();
    let mut ctx = ReceiverContext::new_for_test(&handshake, config);
    ctx.file_list = vec![
        FileEntry::new_fifo("pipe".into(), 0o640),
        FileEntry::new_char_device("device".into(), 0o600, 1, 3),
        FileEntry::new_socket("socket".into(), 0o755),
    ]
    .into();
    let mut reports = Reports::default();
    ctx.create_specials(dest, &mut reports)
        .expect("an entry that cannot be created does not stop the run");

    for name in NAMES {
        let old = std::fs::read(dest.join(name)).expect("old file");
        assert_eq!(old, b"old", "{name}");
    }
    let named = |lines: &[String], start: &str, end: &str| -> Vec<&'static str> {
        lines
            .iter()
            .map(|line| {
                assert!(line.starts_with(start) && line.ends_with(end), "{line}");
                NAMES
                    .into_iter()
                    .find(|name| line.contains(&format!("{name}\"")))
                    .expect("the line names the entry")
            })
            .collect()
    };
    let errors = named(
        &reports.errors,
        "rsync: [generator] mknod \"",
        "\" failed: Function not implemented (88)\n",
    );
    let warnings = named(
        &reports.warnings,
        "skipping socket (creation unsupported here): \"",
        "\"\n",
    );
    (errors, warnings, ctx.got_xfer_error.get())
}

/// A FIFO that was asked for and is missing must show in the exit code. A
/// device of an ordinary user is not tried, and a socket is only a placeholder.
#[test]
fn only_the_fifo_is_an_error_for_an_ordinary_user() {
    assert_eq!(run(|_| {}), (vec!["pipe"], vec!["socket"], true));
}

/// With `--super` the device is asked for as well.
#[test]
fn super_makes_the_device_an_error() {
    let result = run(|config| config.super_mode = Some(true));
    assert_eq!(result, (vec!["pipe", "device"], vec!["socket"], true));
}

/// `--fake-super` promises a placeholder with a record of the type. Windows has
/// no place for the record, so no type may be left out without an error.
#[test]
fn fake_super_reports_every_entry() {
    let result = run(|config| config.fake_super = true);
    assert_eq!(result, (vec!["pipe", "device", "socket"], vec![], true));
}

/// Nothing was asked for, so nothing is missing.
#[test]
fn without_the_options_nothing_is_an_error() {
    let result = run(|config| {
        config.flags.devices = false;
        config.flags.specials = false;
    });
    assert_eq!(result, (vec![], vec![], false));
}

/// A dry run does not try to create anything, so it cannot fail at it.
///
/// upstream: rsync 3.5.3 syscall.c do_mknod() - `if (dry_run) return 0;`
#[test]
fn a_dry_run_reports_no_error() {
    let result = run(|config| config.flags.dry_run = true);
    assert_eq!(result, (vec![], vec![], false));
}
