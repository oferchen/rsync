//! A pull under `--debug=FILTER3` prints one `add_implied_include` line per
//! implied-include rule, as rsync 3.5.2 does.
//!
//! upstream: exclude.c:589, 619 and 664 print the name, parent and `/**`
//! rules from `add_implied_include()`; exclude.c:444 prints each
//! literal-bracket twin. `io.c:549` records every forwarded `--files-from`
//! entry before the receiving side forks, so the tag is `Receiver`.
//!
//! The cell asserts the lines measured with a 3.5.2 client. When the 3.5.2
//! oracle resolves (`OC_RSYNC_UPSTREAM_BIN_3_5_2`, required under
//! `OC_RSYNC_UPSTREAM_COMPAT=1`), it runs the same pull and must match.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;
use test_support::{UpstreamVersion, oc_rsync_bin, require_upstream_rsync};

/// Leaf files of the source tree; the list below names them or their dirs.
const TREE: [&str; 5] = ["a/b/c/f", "a/b/d/g", "w[x]y/h", "back\\sl/m", "v[1]\\e/u/o"];

/// A nested path, a sibling under the same parents, a name with a live `[`,
/// a name with a backslash, and a wild name with a backslash.
const LIST: &str = "a/b/c/f\na/b/d\nw[x]y/h\nback\\sl\nv[1]\\e/u/o\n";

/// Measured with `rsync -r --debug=FILTER3 --files-from=list -e lsh
/// localhost:src/ dst/`, rsync 3.5.2 as client and server.
const EXPECTED: [&str; 23] = [
    "[Receiver] add_implied_include(/a/b/c/f)",
    "[Receiver] add_implied_include(/a/b/c/)",
    "[Receiver] add_implied_include(/a/b/)",
    "[Receiver] add_implied_include(/a/)",
    "[Receiver] add_implied_include(/a/b/c/f/**)",
    "[Receiver] add_implied_include(/a/b/d)",
    "[Receiver] add_implied_include(/a/b/d/**)",
    "[Receiver] add_implied_include(/w[x]y/h)",
    "[Receiver] add_implied_include(/w\\[x]y/h)",
    "[Receiver] add_implied_include(/w[x]y/)",
    "[Receiver] add_implied_include(/w\\[x]y/)",
    "[Receiver] add_implied_include(/w[x]y/h/**)",
    "[Receiver] add_implied_include(/w\\[x]y/h/**)",
    "[Receiver] add_implied_include(/back\\sl)",
    "[Receiver] add_implied_include(/back\\\\sl/**)",
    "[Receiver] add_implied_include(/v[1]\\\\e/u/o)",
    "[Receiver] add_implied_include(/v\\[1]\\\\e/u/o)",
    "[Receiver] add_implied_include(/v[1]\\\\e/u/)",
    "[Receiver] add_implied_include(/v\\[1]\\\\e/u/)",
    "[Receiver] add_implied_include(/v[1]\\\\e/)",
    "[Receiver] add_implied_include(/v\\[1]\\\\e/)",
    "[Receiver] add_implied_include(/v[1]\\\\e/u/o/**)",
    "[Receiver] add_implied_include(/v\\[1]\\\\e/u/o/**)",
];

struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().expect("tempdir");
        let src = dir.path().join("src");
        for leaf in TREE {
            let path = src.join(leaf);
            fs::create_dir_all(path.parent().expect("leaf parent")).expect("mkdir leaf parent");
            fs::write(&path, "x\n").expect("write leaf");
        }
        fs::write(dir.path().join("list"), LIST).expect("write list");
        // The client runs `<rsh> <host> <command...>`; drop the host.
        let rsh = dir.path().join("lsh");
        fs::write(&rsh, "#!/bin/sh\nshift\nexec \"$@\"\n").expect("write rsh");
        fs::set_permissions(&rsh, fs::Permissions::from_mode(0o755)).expect("chmod rsh");
        Self { dir }
    }

    /// Pulls with `client` (also used as the server) into a fresh destination
    /// and returns the run with its `add_implied_include` stdout lines.
    fn pull(&self, client: &Path) -> (Output, Vec<String>) {
        let dest = self.dir.path().join("dst");
        if dest.exists() {
            fs::remove_dir_all(&dest).expect("clear destination");
        }
        fs::create_dir(&dest).expect("mkdir destination");
        let output = Command::new(client)
            .args(["-r", "--debug=FILTER3"])
            .arg(format!(
                "--files-from={}",
                self.dir.path().join("list").display()
            ))
            .arg("-e")
            .arg(self.dir.path().join("lsh"))
            .arg(format!("--rsync-path={}", client.display()))
            .arg(format!(
                "localhost:{}/",
                self.dir.path().join("src").display()
            ))
            .arg(format!("{}/", dest.display()))
            .output()
            .expect("run client");
        let lines = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| line.contains("add_implied_include("))
            .map(str::to_owned)
            .collect();
        (output, lines)
    }
}

/// WHY: the trace shows which names the receiver will accept from the
/// sender, and is the only way to see the rules a wildcard or backslash name
/// turned into. Each rule prints once, in upstream's order, on stdout.
#[test]
fn files_from_pull_prints_upstreams_implied_include_lines() {
    let fixture = Fixture::new();
    let (oc, oc_lines) = fixture.pull(&oc_rsync_bin());
    assert_eq!(oc.status.code(), Some(0), "{oc:?}");
    assert_eq!(oc_lines, EXPECTED, "{oc:?}");
    if let Some(upstream) = require_upstream_rsync(UpstreamVersion::V3_5_2) {
        let (reference, reference_lines) = fixture.pull(upstream.binary());
        assert_eq!(
            (reference.status.code(), reference_lines),
            (oc.status.code(), oc_lines),
            "oc differs from rsync 3.5.2: {reference:?}"
        );
    }
}
