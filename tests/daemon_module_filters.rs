//! A daemon module's own filter directives, as 3.5.2 applies them.
//!
//! upstream: clientserver.c:933-958 builds `daemon_filter_list` from `filter`,
//! `include from`, `include`, `exclude from` and `exclude` through the same
//! parse_filter_str()/parse_filter_file() as every other rule, with
//! `XFLG_ABS_IF_SLASH | XFLG_DIR2WILD3`. A directive the parser refuses ends
//! the session before `@RSYNCD: OK` with the cause in the daemon log only
//! (exclude.c:133-137, :1714-1719). Every cell pulls the same module from a
//! 3.5.2 daemon and from oc's, with the 3.5.2 client under a deadline, and
//! compares the exit, the served files and the logged cause.

#![cfg(unix)]

use std::fmt::Write as _;
use std::fs;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use test_support::inetd_server::{InetdCommand, InetdServer};
use test_support::{
    Deadlined, UpstreamVersion, bind_test_listener, require_upstream_rsync, run_deadlined,
};

const BUDGET: Duration = Duration::from_secs(30);

/// The module's files: bait and control names, a directory both at the root
/// and one level down, and a temp file.
const MODULE_FILES: &[&str] = &["a", "bait", "keep", "x.tmp", "d/x", "sub/a", "sub/d/x"];

fn oc_rsync() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_oc-rsync"))
}

fn upstream() -> Option<PathBuf> {
    require_upstream_rsync(UpstreamVersion::V3_5_2).map(|u| u.binary().to_path_buf())
}

#[derive(Debug, PartialEq, Eq)]
struct Served {
    status: Option<i32>,
    /// Every file the receiving side holds after the transfer, sorted.
    files: Vec<String>,
    /// The cause the daemon logged for a refused module, if any.
    cause: Option<String>,
}

/// One transfer through module `m`.
#[derive(Clone, Copy, Debug)]
enum Transfer {
    /// Pulls `path` of a module holding `files` into an empty directory.
    Pull {
        files: &'static [&'static str],
        path: &'static str,
    },
    /// Pushes `files` into `path` of an empty, writable module.
    Push {
        files: &'static [&'static str],
        path: &'static str,
    },
}
/// The pull every older cell makes: the whole module of [`MODULE_FILES`].
const ROOT_PULL: Transfer = Transfer::Pull {
    files: MODULE_FILES,
    path: "",
};
fn seed(dir: &Path, files: &[&str]) {
    for name in files {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, format!("{name}\n")).unwrap();
    }
}
/// Runs `transfer` against `daemon`, configured with `params` (one directive
/// per line), with the 3.5.2 client. `{RULES}` in a directive names a file
/// outside the module holding `rules`. `files` in the result is what the
/// receiving side holds afterwards: the destination of a pull, the module
/// after a push.
fn module_transfer(daemon: &Path, params: &[&str], rules: &str, transfer: Transfer) -> Served {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let module = root.join("mod");
    let (files, path, push) = match transfer {
        Transfer::Pull { files, path } => (files, path, false),
        Transfer::Push { files, path } => (files, path, true),
    };
    let (src, dst) = if push {
        (root.join("src"), module.clone())
    } else {
        (module.clone(), root.join("dst"))
    };
    seed(&src, files);
    fs::create_dir_all(module.join(path)).unwrap();
    fs::create_dir_all(&dst).unwrap();
    let rules_path = root.join("rules");
    fs::write(&rules_path, rules).unwrap();
    let log = root.join("log");
    let mut config = format!(
        "use chroot = no\nlog file = {}\n[m]\n    path = {}\n",
        log.display(),
        module.display()
    );
    if push {
        config.push_str("    read only = no\n");
    }
    for param in params {
        let param = param.replace("{RULES}", &rules_path.display().to_string());
        let _ = writeln!(config, "    {param}");
    }
    let config_path = root.join("rsyncd.conf");
    fs::write(&config_path, config).unwrap();
    let listener =
        bind_test_listener(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).expect("bind daemon");
    let command = InetdCommand::discarding_stderr(daemon)
        .expect("open /dev/null")
        .arg("--config")
        .arg(&config_path);
    let process = InetdServer::start(listener, command).expect("spawn daemon");
    let url = format!("rsync://127.0.0.1:{}/m/{path}", process.port());
    let mut command = Command::new(upstream().unwrap());
    command.arg("-r");
    if push {
        command.arg(format!("{}/", src.display())).arg(url);
    } else {
        command.arg(url).arg(format!("{}/", dst.display()));
    }
    let status = match run_deadlined(&mut command, BUDGET).unwrap() {
        Deadlined::Finished { status, .. } => status.code(),
        Deadlined::Expired { budget, stderr, .. } => panic!(
            "TIMEOUT: {transfer:?} with {params:?} on {} still running after {budget:?}: {}",
            daemon.display(),
            String::from_utf8_lossy(&stderr)
        ),
    };
    process.finish().expect("finish daemon");
    Served {
        status,
        files: files_under(&dst),
        cause: logged_cause(&fs::read_to_string(&log).unwrap_or_default(), &root),
    }
}

fn files_under(dir: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.push(path.strip_prefix(dir).unwrap().display().to_string());
            }
        }
    }
    files.sort();
    files
}

/// The refusal's cause from the daemon log, with the run's own tree and each
/// implementation's framing removed: upstream logs the cause bare (an
/// `rsyserr()` one behind `rsync: [Receiver] `) and then an `rsync error:`
/// trailer, oc logs it inside its error line. The log line's framing is the
/// daemon logging's own concern; the cause is what the parser decides.
fn logged_cause(log: &str, root: &Path) -> Option<String> {
    let tree = root.display().to_string();
    log.lines()
        .filter_map(|line| line.split_once("] ").map(|(_, text)| text))
        .find_map(|text| {
            if let Some(rest) = text.strip_prefix("oc-rsync error: ") {
                return rest
                    .rsplit_once(" (code ")
                    .map(|(cause, _)| cause.to_owned());
            }
            let cause = text.contains("filter rule")
                || text.contains("failed to open")
                || text.contains("trailing characters");
            let text = text.strip_prefix("rsync: [Receiver] ").unwrap_or(text);
            (cause && !text.starts_with("rsync error")).then(|| text.to_owned())
        })
        .map(|cause| cause.replace(&tree, "<tree>"))
}

/// Asserts both daemons serve `params` alike, returning what they agree on.
fn assert_parity(params: &[&str], rules: &str) -> Option<Served> {
    assert_transfer_parity(params, rules, ROOT_PULL)
}
/// Asserts both daemons end `transfer` alike under `params`.
fn assert_transfer_parity(params: &[&str], rules: &str, transfer: Transfer) -> Option<Served> {
    let upstream = upstream()?;
    let expected = module_transfer(&upstream, params, rules, transfer);
    let actual = module_transfer(&oc_rsync(), params, rules, transfer);
    assert_eq!(
        actual, expected,
        "oc vs upstream 3.5.2 for {params:?} / {rules:?} / {transfer:?}"
    );
    Some(actual)
}

/// Rows A and B: the `!` (negate) and `/` (absolute-path) modifiers on a
/// module's own rule. The daemon's old parser dropped `!` and anchored `/`,
/// serving files 3.5.2 hides.
#[test]
fn negate_and_abs_path_modifiers_match_upstream() {
    for rule in [
        "filter = -! *.tmp",
        "filter = exclude,! *.tmp",
        "filter = -/ a",
    ] {
        if let Some(served) = assert_parity(&[rule], "") {
            assert_eq!(served.status, Some(0), "{rule}");
        }
    }
}

/// Row C: `-sr` names both sides, so XFLG_ABS_IF_SLASH's add-time drop of a
/// sender-only rule (exclude.c:279-285) keeps it, and `-s` alone drops it.
#[test]
fn a_rule_naming_both_sides_is_kept_and_a_sender_rule_dropped() {
    for rule in ["filter = -sr bait", "filter = -s bait", "filter = -r bait"] {
        assert_parity(&[rule], "");
    }
}

/// XFLG_ABS_IF_SLASH counts the slashes of the pattern without its trailing
/// one (exclude.c:287-306), so `d/` is a name rule and hides `sub/d` too,
/// while `sub/d/` is an absolute-path rule, still unanchored. XFLG_DIR2WILD3
/// turns both into `.../***`.
#[test]
fn a_trailing_slash_does_not_anchor_a_module_rule() {
    for rule in ["exclude = d/", "exclude = sub/d/", "filter = - d/"] {
        assert_parity(&[rule], "");
    }
}

/// The `include`/`exclude` directives are word-split with XFLG_OLD_PREFIXES:
/// `- ` and `+ ` prefix one word, and a bare `!` empties the list.
#[test]
fn old_prefix_directives_split_into_words() {
    for rule in [
        "exclude = - bait keep",
        "exclude = bait ! keep",
        "include = + bait - keep",
    ] {
        assert_parity(&[rule, "exclude = *"], "");
    }
}

/// A `!` read from a merge file empties the module's whole list, the rules
/// ahead of the merge included (exclude.c:1542-1551).
#[test]
fn a_clear_inside_a_merge_file_empties_the_module_list() {
    let rules = "!\n- keep\n";
    for rule in ["filter = - bait merge {RULES}", "filter = - bait . {RULES}"] {
        if let Some(served) = assert_parity(&[rule], rules) {
            assert!(
                served.files.iter().any(|f| f == "bait"),
                "{rule}: {served:?}"
            );
        }
    }
}

/// `.e` excludes the merge file's basename before the file is read, and the
/// open is gated on the list built so far (exclude.c:1558-1572, :1639-1664).
/// The gate skips the module root's length from an absolute name whatever it
/// is, so an operator file outside the module is still read.
#[test]
fn a_self_excluding_merge_gates_its_own_open() {
    assert_parity(&["filter = .e {RULES}"], "- bait\n");
    assert_parity(&["filter = dir-merge,e rules"], "");
}

/// A refused directive ends the session before `@RSYNCD: OK` with the cause in
/// the daemon log only: a bad rule (exclude.c:133-137, the rest of the string
/// from the rule on), a bad record in a merge file (reported by where it came
/// from, exclude.c:71-136) and a missing file (exclude.c:1714-1719).
#[test]
fn a_refused_directive_is_logged_and_sends_nothing() {
    let cells: [(&[&str], &str); 4] = [
        (&["filter = - foo clear,- keep"], ""),
        (&["filter = merge {RULES}"], "bait\n"),
        (&["filter = merge,w {RULES}"], "#note\n"),
        (&["exclude from = /nonexistent/excludes"], ""),
    ];
    for (params, rules) in cells {
        if let Some(served) = assert_parity(params, rules) {
            assert_ne!(served.status, Some(0), "{params:?}");
            assert!(served.files.is_empty(), "{params:?}");
            assert!(served.cause.is_some(), "{params:?}: no logged cause");
        }
    }
}
/// The same name at the module root, one and two directories down.
const DEPTHS: &[&str] = &["hid/f", "x/hid/f", "x/y/hid/f"];
/// What `mod/x/` holds of [`DEPTHS`], for a transfer of that directory.
const BELOW_X: &[&str] = &["hid/f", "y/hid/f"];
/// Runs `params` over `transfer` on both daemons and asserts, beyond their
/// parity, what the receiving side ends with.
fn assert_served(params: &[&str], transfer: Transfer, files: &[&str]) {
    if let Some(served) = assert_transfer_parity(params, "", transfer) {
        assert_eq!(served.files, files, "{params:?} / {transfer:?}: {served:?}");
    }
}
/// XFLG_ABS_IF_SLASH only sets FILTRULE_ABS_PATH on a rule with an interior
/// slash (exclude.c:297-306); the rule stays unanchored and matches the last
/// `slash_cnt + 1` elements of the module-relative path (exclude.c:1022-1027,
/// :1046-1050). So `hid/f` hides and refuses `hid/f` at every depth, and an
/// include of it beats a later, broader exclude at every depth.
#[test]
fn a_slashed_module_rule_matches_at_every_depth() {
    let pull = Transfer::Pull {
        files: DEPTHS,
        path: "",
    };
    let push = Transfer::Push {
        files: DEPTHS,
        path: "",
    };
    for rule in [
        "exclude = hid/f",
        "exclude = hid/*",
        "exclude = hid/**",
        "filter = - hid/f",
    ] {
        assert_served(&[rule], pull, &[]);
        assert_served(&[rule], push, &[]);
    }
    assert_served(&["exclude = y/hid/"], pull, &["hid/f", "x/hid/f"]);
    assert_served(&["exclude = y/hid/"], push, &["hid/f", "x/hid/f"]);
    assert_served(&["include = hid/f", "exclude = f"], pull, DEPTHS);
}
/// The rows that already matched 3.5.2: a leading `/` anchors at the module
/// root (exclude.c:1041-1044), a slashless rule matches the name, `**/`
/// matches at any depth and `x/hid/f` needs its three elements.
#[test]
fn anchored_and_slashless_module_rules_keep_their_reach() {
    let pull = Transfer::Pull {
        files: DEPTHS,
        path: "",
    };
    assert_served(&["exclude = /hid/f"], pull, &["x/hid/f", "x/y/hid/f"]);
    assert_served(&["exclude = x/hid/f"], pull, &["hid/f", "x/y/hid/f"]);
    for rule in ["exclude = f", "exclude = **/hid/f", "exclude = hid/"] {
        assert_served(&[rule], pull, &[]);
    }
}
/// A transfer of `mod/x/` judges each name joined to `x`, the directory's
/// module-relative path (exclude.c:1022-1027): `hid/f` still matches both
/// files below it and `y/hid/f` the deeper one, while `/hid/f` names only the
/// module root's file and `/x/hid/f` names `x/hid/f`.
#[test]
fn a_module_rule_judges_a_subdirectory_transfer_by_the_module_path() {
    let pull = Transfer::Pull {
        files: DEPTHS,
        path: "x/",
    };
    let push = Transfer::Push {
        files: BELOW_X,
        path: "x/",
    };
    assert_served(&["exclude = hid/f"], pull, &[]);
    assert_served(&["exclude = hid/f"], push, &[]);
    assert_served(&["exclude = y/hid/f"], pull, &["hid/f"]);
    assert_served(&["exclude = y/hid/f"], push, &["x/hid/f"]);
    assert_served(&["exclude = /hid/f"], pull, BELOW_X);
    assert_served(&["exclude = /x/hid/f"], pull, &["y/hid/f"]);
    assert_served(&["exclude = /x/hid/f"], push, &["x/y/hid/f"]);
}
