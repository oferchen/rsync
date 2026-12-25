//! Remote-shell trampoline that rewrites one byte pattern in one direction.
//!
//! Same argv model as `capture-rsh`: leading `-*` flags and the host token are
//! dropped and the rest runs as the server command, with this process relaying
//! both directions. In the direction named by `OC_REWRITE_DIR` (`c2s` or
//! `s2c`) the first occurrence of `OC_REWRITE_FROM` is replaced by
//! `OC_REWRITE_TO`, which a test uses to make a well-formed peer send a
//! crafted file list (for example `d/Mxyz` arriving as `dM/xyz`).
//!
//! Both patterns must be the same length, so multiplex frame headers stay
//! valid. A pattern that never appeared is an error (exit 1 after the server
//! exits): a test must not pass on a relay that rewrote nothing.
//!
//! No other name in the source may share a prefix with the part of a name that
//! is replaced. A sender leaves out the bytes a name has in common with the
//! name it wrote before (upstream: flist.c:857-894 send_file_entry()), and it
//! writes names in directory read order, so such a neighbour removes the start
//! of the pattern from the stream on some filesystems only. Entries below a
//! replaced directory are harmless: they are written after it.

fn main() {
    use std::env;
    use std::ffi::OsString;
    use std::process::{Command, Stdio, exit};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use test_support::stream_rewrite::relay;

    fn var(name: &str) -> Vec<u8> {
        if let Some(value) = env::var_os(name) {
            value.into_encoded_bytes()
        } else {
            eprintln!("rewrite-rsh: {name} is not set");
            exit(1);
        }
    }

    if let Err(error) = fast_io::force_blocking_stdio() {
        eprintln!("rewrite-rsh: cannot clear O_NONBLOCK on stdio: {error}");
        exit(1);
    }
    let pattern = var("OC_REWRITE_FROM");
    let replacement = var("OC_REWRITE_TO");
    if pattern.is_empty() || pattern.len() != replacement.len() {
        eprintln!(
            "rewrite-rsh: OC_REWRITE_FROM and OC_REWRITE_TO must be non-empty and the same length"
        );
        exit(1);
    }
    let client_to_server = match var("OC_REWRITE_DIR").as_slice() {
        b"c2s" => true,
        b"s2c" => false,
        _ => {
            eprintln!("rewrite-rsh: OC_REWRITE_DIR must be c2s or s2c");
            exit(1);
        }
    };
    let (c2s, s2c) = if client_to_server {
        ((pattern, replacement), (Vec::new(), Vec::new()))
    } else {
        ((Vec::new(), Vec::new()), (pattern, replacement))
    };

    let argv: Vec<OsString> = env::args_os().skip(1).collect();
    let mut i = argv
        .iter()
        .position(|arg| !arg.to_string_lossy().starts_with('-'))
        .unwrap_or(argv.len());
    // The host token itself.
    i += 1;
    if i >= argv.len() {
        eprintln!("rewrite-rsh: no server command after the host token");
        exit(1);
    }
    let mut child = match Command::new(&argv[i])
        .args(&argv[i + 1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            eprintln!(
                "rewrite-rsh: failed to spawn {}: {error}",
                argv[i].to_string_lossy()
            );
            exit(1);
        }
    };
    let child_in = child.stdin.take().expect("stdin was piped");
    let child_out = child.stdout.take().expect("stdout was piped");
    let rewrote = Arc::new(AtomicBool::new(false));
    let (up, down) = (Arc::clone(&rewrote), Arc::clone(&rewrote));
    // The client->server pump ends with the client, after the server exits,
    // so only the server->client pump is joined.
    thread::spawn(move || relay(std::io::stdin(), child_in, &c2s.0, &c2s.1, &up));
    let to_client =
        thread::spawn(move || relay(child_out, std::io::stdout().lock(), &s2c.0, &s2c.1, &down));
    let status = child.wait().expect("wait on server child");
    let _ = to_client.join();
    if !rewrote.load(Ordering::SeqCst) {
        eprintln!("rewrite-rsh: the pattern never appeared");
        exit(1);
    }
    exit(status.code().unwrap_or(1));
}
