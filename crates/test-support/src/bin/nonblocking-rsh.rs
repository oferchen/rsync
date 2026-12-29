//! Remote-shell trampoline that hands the server non-blocking descriptors.
//!
//! rsync's own client gives a remote shell a non-blocking standard output, and
//! a shell that only execs passes it on. This drops the host token, sets
//! standard input and output to non-blocking mode and then becomes the server
//! command. A mode that cannot be set is an error: a test that asked for these
//! descriptors must not run with others.

#[cfg(unix)]
fn main() {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, exit};

    let mut args = std::env::args_os().skip(2);
    let Some(program) = args.next() else {
        eprintln!("nonblocking-rsh: no server command");
        exit(1);
    };
    if let Err(error) = fast_io::force_nonblocking_stdio() {
        eprintln!("nonblocking-rsh: {error}");
        exit(1);
    }
    let error = Command::new(program).args(args).exec();
    eprintln!("nonblocking-rsh: exec: {error}");
    exit(127);
}

#[cfg(not(unix))]
fn main() {
    eprintln!("nonblocking-rsh: only Unix descriptors have a non-blocking mode");
    std::process::exit(1);
}
