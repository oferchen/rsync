// The daemon's per-request log line and the `request` value it names.
//
// upstream: clientserver.c:1248-1259 emits exactly one line per served
// request, gated on a non-empty `request`, once the argv is parsed and the
// pre-xfer hooks have run.

/// Ceiling upstream tests *before* appending each operand (`io.c:1622`).
///
/// The guard is `request_len < 1024`, evaluated before the append rather than
/// after it, so the assembled value can exceed 1024 by the length of the
/// operand that crossed the boundary. Truncating the result to 1024 would not
/// reproduce upstream's bytes.
const DAEMON_REQUEST_LEN_CAP: usize = 1024;

/// Assembles upstream's `request` from the client's argument vector.
///
/// `request` is *not* the module name. It is an out-param of `read_args()`
/// (`clientserver.c:1194`) built at `io.c:1621-1629` from the argv entries
/// that follow the `.` cwd marker, joined with single spaces:
///
/// - entries before the marker are options and never contribute;
/// - the marker itself never contributes, and only the first one switches
///   modes (`io.c:1642-1643` sets `dot_pos` from the *else* branch, which
///   stops running once `dot_pos` is set);
/// - the operands are the raw wire lines, before `glob_expand_module()`.
///
/// `None` when no operand followed the marker, which is upstream's `NULL`
/// `request` and suppresses the log line entirely.
fn daemon_request(client_args: &[String]) -> Option<String> {
    let mut past_marker = false;
    let mut request: Option<String> = None;
    let mut request_len = 0usize;

    for arg in client_args {
        if !past_marker {
            past_marker = arg == ".";
            continue;
        }
        if request_len >= DAEMON_REQUEST_LEN_CAP {
            continue;
        }
        let assembled = request.get_or_insert_with(String::new);
        if request_len != 0 {
            assembled.push(' ');
            request_len += 1;
        }
        assembled.push_str(arg);
        request_len += arg.len();
    }

    request
}

/// A list of arguments as the client sent it, and the paths that it names
/// ([`expand_request_paths`]).
type RequestList<'a> = (&'a [String], &'a RequestPaths);

/// What `pre-xfer exec` and the name converter learn about a request: the
/// values of `RSYNC_REQUEST` and `RSYNC_ARG<n>`.
#[derive(Debug, Default)]
struct HookRequest {
    request: String,
    /// A name found by a wildcard need not be valid UTF-8.
    arguments: Vec<OsString>,
}

impl HookRequest {
    /// Builds both values from the last list that the client sent, and
    /// `arguments` also from the `early` list of a client that used `-s`.
    ///
    /// `sanitize` says whether paths are taken relative to the module, as
    /// opposed to a module that is the root of a chroot.
    ///
    /// upstream: io.c:1601-1633 `read_args()` puts `rsyncd` first and passes
    /// each line after the `.` through `glob_expand_module()`
    /// (util1.c:1017-1050), which removes the module's name.
    /// clientserver.c:653-654 names a missing request, and :657-665 writes the
    /// words of both lists.
    fn new(early: RequestList<'_>, last: RequestList<'_>, sanitize: bool) -> Self {
        let mut arguments = vec![OsString::from("rsyncd")];
        for (words, paths) in [early, last] {
            let options = words.iter().position(|arg| arg == ".");
            let options = options.map_or(words.len(), |dot| dot + 1);
            arguments.extend(words[..options].iter().map(OsString::from));
            for (place, path) in paths.words.iter().enumerate() {
                // Only an operand loses the module's name, which leaves a `/`.
                if sanitize || place < paths.first_operand {
                    arguments.push(path.clone());
                    continue;
                }
                let mut rooted = OsString::from("/");
                if path != "." {
                    rooted.push(path);
                }
                arguments.push(rooted);
            }
        }
        Self {
            request: daemon_request(last.0).unwrap_or_else(|| EARLY_EXEC_REQUEST.to_owned()),
            arguments,
        }
    }
}

/// Renders upstream's per-request daemon log line.
///
/// upstream: clientserver.c:1248-1259 - two arms keyed on whether the session
/// authenticated, and a verb keyed on the daemon's role:
///
/// ```c
/// rprintf(FLOG, "rsync %s %s from %s@%s (%s)\n", am_sender ? "on" : "to", request, auth_user, host, addr);
/// rprintf(FLOG, "rsync %s %s from %s (%s)\n",    am_sender ? "on" : "to", request, host, addr);
/// ```
///
/// `am_sender` is the daemon serving a pull, which is [`ServerRole::Generator`]
/// here. The `[pid]` prefix the operator sees comes from the log-file stamp
/// (`log.c:200`, `logit()`), not from this format string.
///
/// An empty `auth_user` takes the anonymous arm: upstream branches on
/// `*auth_user`, and an unauthenticated session leaves that buffer empty.
fn daemon_request_log_line(
    request: &str,
    role: ServerRole,
    auth_user: Option<&str>,
    host_display: &str,
    peer_ip: impl std::fmt::Display,
) -> String {
    let verb = match role {
        ServerRole::Generator => "on",
        ServerRole::Receiver => "to",
    };
    match auth_user.filter(|user| !user.is_empty()) {
        Some(user) => format!("rsync {verb} {request} from {user}@{host_display} ({peer_ip})"),
        None => format!("rsync {verb} {request} from {host_display} ({peer_ip})"),
    }
}

/// Emits the per-request line when the client named at least one operand.
///
/// upstream: clientserver.c:1248 - `if (request)`. A client that sent no
/// operand after the `.` marker produces no line at all.
fn log_daemon_request(
    ctx: &ModuleRequestContext<'_>,
    client_args: &[String],
    role: ServerRole,
    auth_user: Option<&str>,
) {
    let (Some(log), Some(request)) = (ctx.log_sink, daemon_request(client_args)) else {
        return;
    };
    let text = daemon_request_log_line(&request, role, auth_user, ctx.host_display(), ctx.peer);
    log_message(log, &rsync_info!(text).with_role(Role::Daemon));
}

#[cfg(test)]
mod daemon_request_line_tests {
    //! Upstream parity for the per-request daemon log line
    //! (`clientserver.c:1248-1259`) and its `request` operand
    //! (`io.c:1621-1629`).

    use super::*;

    /// What the hooks learn, with the paths sorted: they come in the order of
    /// the directory.
    fn hook_request(client_args: &[String], root: &std::path::Path, sanitize: bool) -> HookRequest {
        let mut paths = expand_request_paths(client_args, "m", root, None);
        paths.words[paths.first_operand..].sort();
        HookRequest::new(
            (&[], &RequestPaths::default()),
            (client_args, &paths),
            sanitize,
        )
    }
    use std::net::{IpAddr, Ipv4Addr};

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    fn peer() -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 7))
    }

    // WHY: a hook decides by these values which paths a client may have. Each
    // row was measured with rsync 3.5.2, without a chroot and with one.
    #[test]
    fn a_hook_learns_the_request_and_the_paths_below_the_module() {
        let dir = tempfile::tempdir().expect("tempdir");
        for name in ["a", "b"] {
            std::fs::create_dir_all(dir.path().join(name).join("d")).expect("mkdir");
            std::fs::write(dir.path().join(name).join("x"), "").expect("file");
            std::fs::write(dir.path().join(name).join("d/y"), "").expect("file");
        }
        // A file is no match where the pattern goes on.
        std::fs::write(dir.path().join("plain"), "").expect("file");
        for (operands, plain, chrooted) in [
            (&["m/a/x"][..], &["a/x"][..], &["/a/x"][..]),
            (&["m/"], &["."], &["/"]),
            (&["m/a/"], &["a/"], &["/a/"]),
            (&["m/a/x", "m/b"], &["a/x", "b"], &["/a/x", "/b"]),
            (&["m/*/x"], &["a/x", "b/x"], &["/a/x", "/b/x"]),
            (&["m/no*"], &["no*"], &["/no*"]),
            (&["m/*/"], &["a/", "b/"], &["/a/", "/b/"]),
            (&["m/*/."], &["a/.", "b/."], &["/a/.", "/b/."]),
            (&["m/*/d/"], &["a/d/", "b/d/"], &["/a/d/", "/b/d/"]),
            (&["m/a/./d/*"], &["a/./d/y"], &["/a/./d/y"]),
            (&["m/./*/x"], &["./a/x", "./b/x"], &["/./a/x", "/./b/x"]),
            (&["m/a/./*"], &["a/./d", "a/./x"], &["/a/./d", "/a/./x"]),
            (&["m/a/*"], &["a/d", "a/x"], &["/a/d", "/a/x"]),
            (&["m/a/./x"], &["a/./x"], &["/a/./x"]),
            (&["m/./a//x"], &["./a/x"], &["/./a/x"]),
            (&["m/a/../b"], &["b"], &["/b"]),
            (&["m/../b"], &["b"], &["/b"]),
            (&["m/mm"], &["mm"], &["/mm"]),
        ] {
            let options = ["--server", "--sender", "-r", "."];
            let argv = args(&[&options, operands].concat());
            for (sanitize, paths) in [(true, plain), (false, chrooted)] {
                let seen = hook_request(&argv, dir.path(), sanitize);
                assert_eq!(seen.request, operands.join(" "));
                let expected = [&["rsyncd"], &options[..], paths].concat();
                assert_eq!(seen.arguments, expected, "{operands:?} {sanitize}");
            }
        }
        // On Unix a backslash is part of a name, and a name is only bytes. APFS
        // refuses a name that is not valid UTF-8.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;

            std::fs::write(dir.path().join("a/p\\q"), "").expect("file");
            let mut names = ["a/d", "a/p\\q", "a/x"].map(OsString::from).to_vec();
            if !cfg!(target_vendor = "apple") {
                let name = std::ffi::OsStr::from_bytes(b"a/\xe9");
                std::fs::write(dir.path().join(name), "").expect("file");
                names.push(name.to_owned());
            }
            let argv = args(&["--server", ".", "m/a/*"]);
            let seen = hook_request(&argv, dir.path(), true);
            assert_eq!(seen.arguments[3..], names);
        }
        let seen = hook_request(&args(&["--server", "."]), dir.path(), true);
        assert_eq!(seen.request, "(NONE)");
        assert_eq!(seen.arguments, ["rsyncd", "--server", "."]);
    }

    /// WHY: what rsync 3.5.2 tells a hook about `-T .` in a push to `m/d*/`.
    #[test]
    fn a_hook_learns_the_words_behind_a_value_of_dot() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("d1")).expect("mkdir");
        let sent = ["--server", "-r", "--temp-dir", ".", "--delete", "."];
        let argv = args(&[&sent[..], &["m/d*/"]].concat());
        for (sanitize, path) in [(true, "d1/"), (false, "/d1/")] {
            let seen = hook_request(&argv, dir.path(), sanitize);
            assert_eq!(seen.request, "--delete . m/d*/");
            let expected = [&["rsyncd"], &sent[..], &[path]].concat();
            assert_eq!(seen.arguments, expected, "{sanitize}");
        }
    }

    /// Below protocol 30 a client with `-s` names its paths in both lists.
    #[test]
    fn a_hook_learns_the_paths_of_both_lists() {
        let early = args(&["--server", "--sender", "-sr", "(null)", ".", "m/*/x"]);
        let last = args(&[".", "m/*/x"]);
        let paths = RequestPaths {
            words: ["a/x", "b/x"].map(OsString::from).to_vec(),
            first_operand: 0,
        };
        let seen = HookRequest::new((&early, &paths), (&last, &paths), true);
        assert_eq!(seen.request, "m/*/x");
        let first = ["rsyncd", "--server", "--sender", "-sr", "(null)", "."];
        assert_eq!(seen.arguments[..6], first);
        assert_eq!(seen.arguments[6..], ["a/x", "b/x", ".", "a/x", "b/x"]);
    }

    /// The shape every `daemon-*` testsuite cell drives: options, the `.`
    /// marker, then one module-qualified operand.
    #[test]
    fn the_request_is_the_operand_after_the_dot_marker() {
        let argv = args(&["rsyncd", "--server", "--sender", "-e.LsfxCIu", ".", "mod/f"]);
        assert_eq!(daemon_request(&argv).as_deref(), Some("mod/f"));
    }

    /// upstream joins multiple operands with a single space (`io.c:1624-1625`).
    #[test]
    fn multiple_operands_join_with_single_spaces() {
        let argv = args(&["--server", ".", "mod/a", "mod/b", "mod/c"]);
        assert_eq!(daemon_request(&argv).as_deref(), Some("mod/a mod/b mod/c"));
    }

    /// A client that names no operand leaves upstream's `request` NULL, and
    /// `clientserver.c:1248` then writes nothing at all.
    #[test]
    fn no_operand_after_the_marker_yields_no_request() {
        assert_eq!(daemon_request(&args(&["--server", "--sender", "."])), None);
        assert_eq!(daemon_request(&args(&["--server", "--sender"])), None);
    }

    /// Only the first `.` switches modes; a later one is an ordinary operand.
    #[test]
    fn a_later_dot_is_an_operand_not_a_second_marker() {
        let argv = args(&["--server", ".", "mod/a", ".", "mod/b"]);
        assert_eq!(daemon_request(&argv).as_deref(), Some("mod/a . mod/b"));
    }

    /// The cap is tested BEFORE each append (`io.c:1622`), so the assembled
    /// value overshoots 1024 by the operand that crossed the boundary. A
    /// `truncate(1024)` would produce different bytes than upstream.
    #[test]
    fn the_cap_is_tested_before_the_append_so_the_result_overshoots() {
        let first = "a".repeat(DAEMON_REQUEST_LEN_CAP - 1);
        let second = "b".repeat(64);
        let third = "c".repeat(64);
        let argv = args(&["--server", ".", &first, &second, &third]);
        let request = daemon_request(&argv).expect("operands follow the marker");

        // first (1023) + separator (1) + second (64) = 1088; `third` is refused
        // because the cursor has reached the cap by the time it is considered.
        assert_eq!(request.len(), DAEMON_REQUEST_LEN_CAP - 1 + 1 + 64);
        assert!(request.ends_with(&second));
        assert!(!request.contains('c'));
    }

    /// upstream: clientserver.c:1253-1257 - the anonymous arm, `on` because a
    /// daemon serving a pull is `am_sender`.
    #[test]
    fn an_unauthenticated_pull_renders_upstreams_anonymous_arm() {
        assert_eq!(
            daemon_request_log_line(
                "mod/f",
                ServerRole::Generator,
                None,
                "client.example",
                peer()
            ),
            "rsync on mod/f from client.example (10.0.0.7)",
        );
    }

    /// upstream: clientserver.c:1249-1252 - the authenticated arm, `to` because
    /// a daemon serving a push is not `am_sender`.
    #[test]
    fn an_authenticated_push_renders_upstreams_user_arm() {
        assert_eq!(
            daemon_request_log_line(
                "mod/f",
                ServerRole::Receiver,
                Some("alice"),
                "client.example",
                peer()
            ),
            "rsync to mod/f from alice@client.example (10.0.0.7)",
        );
    }

    /// upstream branches on `*auth_user`, so an empty buffer takes the
    /// anonymous arm rather than emitting a bare `@`.
    #[test]
    fn an_empty_auth_user_takes_the_anonymous_arm() {
        assert_eq!(
            daemon_request_log_line("mod/f", ServerRole::Generator, Some(""), "host", peer()),
            "rsync on mod/f from host (10.0.0.7)",
        );
    }
}
