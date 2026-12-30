//! A signal that ends a local copy keeps the rows of what was done and starts
//! nothing new.
//!
//! upstream: rsync.c:896 sig_int(); log.c:545 rwrite() has printed each row
//! by the time the run ends.

use std::fs;
use std::path::Path;

use core::client::{
    ClientConfig, ClientProgressObserver, ClientProgressUpdate, run_client_with_observer,
};

/// Raises the shutdown flag when the entry `at` is reported, or before the
/// first entry when `at` is `None`.
struct SignalAt {
    at: Option<&'static str>,
}

impl ClientProgressObserver for SignalAt {
    fn on_start(&mut self, _created_destination_root: Option<&Path>) {
        if self.at.is_none() {
            fast_io::signal::mark_shutdown();
        }
    }

    fn on_progress(&mut self, update: &ClientProgressUpdate) {
        if self.at.map(Path::new) == Some(update.event().relative_path()) {
            fast_io::signal::mark_shutdown();
        }
    }
}

fn interrupted_copy(at: Option<&'static str>) -> (tempfile::TempDir, core::client::ClientError) {
    let temp = tempfile::tempdir().expect("tempdir");
    let source = temp.path().join("src");
    fs::create_dir(&source).expect("mkdir");
    fs::write(source.join("a"), b"first").expect("write a");
    fs::write(source.join("b"), b"second").expect("write b");
    let mut operand = source.into_os_string();
    operand.push(std::path::MAIN_SEPARATOR.to_string());
    let config = ClientConfig::builder()
        .transfer_args([operand, temp.path().join("dst").into_os_string()])
        .recursive(true)
        .verbosity(1)
        .build();

    let result = run_client_with_observer(config, Some(&mut SignalAt { at }));
    fast_io::signal::reset_shutdown_for_testing();
    let error = result.expect_err("a signal ends the run");
    assert_eq!(error.exit_code(), 20);
    (temp, error)
}

#[test]
fn an_interrupted_copy_hands_over_the_rows_it_made() {
    let (temp, mut error) = interrupted_copy(Some("a"));

    let summary = error.take_completed_summary().expect("rows");
    assert!(summary.interrupted());
    let names: Vec<_> = summary
        .events()
        .iter()
        .map(|event| event.relative_path())
        .collect();
    assert!(names.contains(&Path::new("a")), "{names:?}");
    assert!(!names.contains(&Path::new("b")), "{names:?}");
    assert!(temp.path().join("dst/a").exists());
    assert!(!temp.path().join("dst/b").exists());
}

#[test]
fn a_signal_before_the_first_entry_copies_nothing() {
    let (temp, _error) = interrupted_copy(None);
    assert!(!temp.path().join("dst/a").exists());
    assert!(!temp.path().join("dst/b").exists());
}

/// Records whether the real run was announced.
#[derive(Default)]
struct Announced(bool);

impl ClientProgressObserver for Announced {
    fn on_start(&mut self, _created_destination_root: Option<&Path>) {
        self.0 = true;
    }

    fn on_progress(&mut self, _update: &ClientProgressUpdate) {}
}

/// The preview that counts the entries must not lead into the copy.
#[test]
fn a_signal_during_the_preview_announces_no_copy() {
    let temp = tempfile::tempdir().expect("tempdir");
    let source = temp.path().join("a");
    fs::write(&source, b"first").expect("write a");
    let config = ClientConfig::builder()
        .transfer_args([
            source.into_os_string(),
            temp.path().join("dst").into_os_string(),
        ])
        .verbosity(1)
        .build();
    let mut observer = Announced::default();

    fast_io::signal::mark_shutdown();
    let result = run_client_with_observer(config, Some(&mut observer));
    fast_io::signal::reset_shutdown_for_testing();

    assert_eq!(result.expect_err("a signal ends the run").exit_code(), 20);
    assert!(!observer.0, "the copy was announced after the signal");
    assert!(!temp.path().join("dst").exists());
}
