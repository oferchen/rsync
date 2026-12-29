//! The remote-shell data wire: the kernel primitive carrying the child's
//! stdin and stdout.
//!
//! upstream: pipe.c:57 `piped_child()` creates two `fd_pair()`s - one per
//! direction - and util1.c:85 `fd_pair()` is `socketpair(AF_UNIX,
//! SOCK_STREAM, 0)` wherever `HAVE_SOCKETPAIR` is defined. On Unix the wire
//! is therefore two socketpairs, exactly as upstream; if the kernel refuses
//! either pair the spawn falls back to `Stdio::piped()` anonymous pipes and
//! says so at `--debug=connect`. Windows has no `socketpair(2)` and always
//! uses pipes.
//!
//! The transfer polls both parent ends together. A blocking io_uring call cannot
//! be polled, so `--io-uring` and `--zero-copy` do not apply to the wire.

use std::io;
use std::process::{Child, Command, Stdio};

use logging::debug_log;

#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(unix)]
use std::os::unix::net::UnixStream;

/// Kernel primitive carrying the remote-shell child's stdin and stdout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WirePrimitive {
    /// Two `AF_UNIX` `SOCK_STREAM` socketpairs, one per direction, as
    /// upstream `fd_pair()` creates them.
    Socketpair,
    /// Two anonymous pipes. The fallback when socketpair creation fails, and
    /// the only primitive on Windows.
    Pipe,
}

/// Parent end the client reads the child's stdout from.
#[cfg(unix)]
pub(super) type WireReadEnd = std::fs::File;
/// Parent end the client reads the child's stdout from.
#[cfg(not(unix))]
pub(super) type WireReadEnd = std::process::ChildStdout;

/// Parent end the client writes the child's stdin through.
#[cfg(unix)]
pub(super) type WireWriteEnd = std::fs::File;
/// Parent end the client writes the child's stdin through.
#[cfg(not(unix))]
pub(super) type WireWriteEnd = std::process::ChildStdin;

/// Spawn-time wiring decided before `Command::spawn`.
///
/// Holds the parent ends of the two socketpairs when they were installed, or
/// nothing when the command was configured with `Stdio::piped()` and the
/// parent ends will come from the spawned `Child`.
pub(super) struct WireSetup {
    /// `(to_child, from_child)` parent ends of the socketpairs.
    #[cfg(unix)]
    sockets: Option<(UnixStream, UnixStream)>,
}

/// Installs the child's stdin/stdout wire on `command`.
///
/// `child_stdout_blocking` is the resolved `--blocking-io` mode: upstream's
/// `fd_pair()` leaves every end non-blocking and pipe.c:80-82 then sets the
/// child's stdin blocking, and its stdout blocking only when `blocking_io`.
/// The parent ends stay blocking for the version exchange. The transfer makes
/// them non-blocking for its time; each end has a mode of its own, so the child
/// does not notice.
pub(super) fn configure_wire(command: &mut Command, child_stdout_blocking: bool) -> WireSetup {
    #[cfg(unix)]
    {
        configure_wire_with(command, child_stdout_blocking, UnixStream::pair)
    }
    #[cfg(not(unix))]
    {
        let _ = child_stdout_blocking;
        install_pipes(command);
        debug_log!(
            Pipeline,
            2,
            "remote-shell wire: pipes (socketpair unavailable on this platform)"
        );
        WireSetup {}
    }
}

/// [`configure_wire`] with an injectable socketpair constructor, so tests
/// can force the pipe fallback.
#[cfg(unix)]
pub(super) fn configure_wire_with(
    command: &mut Command,
    child_stdout_blocking: bool,
    mut make_pair: impl FnMut() -> io::Result<(UnixStream, UnixStream)>,
) -> WireSetup {
    // upstream: pipe.c:57-60 - `fd_pair(to_child_pipe)` and
    // `fd_pair(from_child_pipe)`; either failing is fatal there. Here the
    // spawn degrades to pipes instead, which carry the same byte stream.
    let pairs = make_pair().and_then(|to_child| Ok((to_child, make_pair()?)));
    match pairs {
        Ok(((to_child_parent, to_child_child), (from_child_parent, from_child_child))) => {
            // upstream: pipe.c:80-82 - the child's stdin is blocking; its
            // stdout is blocking only under `blocking_io`.
            if !child_stdout_blocking && let Err(error) = from_child_child.set_nonblocking(true) {
                debug_log!(
                    Pipeline,
                    1,
                    "remote-shell wire: cannot make child stdout non-blocking ({error})"
                );
            }
            command.stdin(Stdio::from(OwnedFd::from(to_child_child)));
            command.stdout(Stdio::from(OwnedFd::from(from_child_child)));
            debug_log!(
                Pipeline,
                2,
                "remote-shell wire: socketpair (child stdout {})",
                if child_stdout_blocking {
                    "blocking"
                } else {
                    "non-blocking"
                }
            );
            WireSetup {
                sockets: Some((to_child_parent, from_child_parent)),
            }
        }
        Err(error) => {
            install_pipes(command);
            debug_log!(
                Pipeline,
                1,
                "remote-shell wire: socketpair unavailable ({error}); falling back to pipes"
            );
            WireSetup { sockets: None }
        }
    }
}

fn install_pipes(command: &mut Command) {
    command.stdin(Stdio::piped());
    command.stdout(Stdio::piped());
}

/// The parent's ends of a spawned child's wire.
#[derive(Debug)]
pub(super) struct WireEnds {
    /// Kernel primitive behind both ends.
    pub(super) primitive: WirePrimitive,
    /// Writes reach the child's stdin.
    pub(super) stdin: WireWriteEnd,
    /// Reads drain the child's stdout.
    pub(super) stdout: WireReadEnd,
}

impl WireSetup {
    /// Returns the parent ends once the child has been spawned.
    ///
    /// The child's own ends live in the `Command` that spawned it; the caller
    /// drops that `Command` so the parent keeps only these two descriptors
    /// and the child's exit is observable as EOF.
    pub(super) fn into_parent_ends(self, child: &mut Child) -> io::Result<WireEnds> {
        #[cfg(unix)]
        if let Some((to_child, from_child)) = self.sockets {
            return Ok(WireEnds {
                primitive: WirePrimitive::Socketpair,
                stdin: std::fs::File::from(OwnedFd::from(to_child)),
                stdout: std::fs::File::from(OwnedFd::from(from_child)),
            });
        }

        let stdin = child.stdin.take().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::BrokenPipe,
                "ssh command did not expose a writable stdin",
            )
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::BrokenPipe,
                "ssh command did not expose a readable stdout",
            )
        })?;
        #[cfg(unix)]
        let (stdin, stdout) = (
            std::fs::File::from(OwnedFd::from(stdin)),
            std::fs::File::from(OwnedFd::from(stdout)),
        );
        Ok(WireEnds {
            primitive: WirePrimitive::Pipe,
            stdin,
            stdout,
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::{Read, Write};

    use super::*;

    /// Compares two byte streams without dumping megabytes on failure.
    fn assert_same_stream(got: &[u8], want: &[u8]) {
        let first_diff = got.iter().zip(want).position(|(a, b)| a != b);
        assert_eq!(
            first_diff, None,
            "stream corrupted at the first differing offset"
        );
        assert_eq!(got.len(), want.len(), "stream length differs");
    }

    fn sh_command(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.arg("-c").arg(script);
        command
    }

    fn spawn_with(
        mut command: Command,
        setup: impl FnOnce(&mut Command) -> WireSetup,
    ) -> (WirePrimitive, WireWriteEnd, WireReadEnd, Child) {
        let setup = setup(&mut command);
        let mut child = command.spawn().expect("spawn sh");
        drop(command);
        let ends = setup.into_parent_ends(&mut child).expect("parent ends");
        (ends.primitive, ends.stdin, ends.stdout, child)
    }

    fn echo_round_trip(mut writer: WireWriteEnd, mut reader: WireReadEnd) {
        let payload: Vec<u8> = (0..256 * 1024u32).map(|i| (i % 253) as u8).collect();
        let expected = payload.clone();
        let feeder = std::thread::spawn(move || {
            writer.write_all(&payload).unwrap();
            drop(writer);
        });
        let mut echoed = Vec::new();
        reader.read_to_end(&mut echoed).unwrap();
        feeder.join().unwrap();
        assert_same_stream(&echoed, &expected);
    }

    /// Mirrors upstream `fd_pair()`: with the kernel granting socketpairs the
    /// wire is two of them, and the bytes round-trip through the child.
    ///
    /// `cat` does not retry `EAGAIN` on a non-blocking stdout, so it runs with
    /// blocking I/O - what upstream's `--blocking-io` exists for.
    #[test]
    fn wire_prefers_socketpairs() {
        let (primitive, stdin, stdout, mut child) =
            spawn_with(sh_command("exec cat"), |c| configure_wire(c, true));
        assert_eq!(primitive, WirePrimitive::Socketpair);
        assert!(std::os::unix::fs::FileTypeExt::is_socket(
            &stdin.metadata().unwrap().file_type()
        ));
        echo_round_trip(stdin, stdout);
        assert!(child.wait().unwrap().success());
    }

    /// A kernel that refuses `socketpair(2)` must still yield a working wire
    /// over pipes, and the selection must say so.
    #[test]
    fn wire_falls_back_to_pipes_when_socketpair_fails() {
        let refuse = || -> io::Result<(UnixStream, UnixStream)> {
            Err(io::Error::from_raw_os_error(24)) // EMFILE
        };
        let (primitive, stdin, stdout, mut child) = spawn_with(sh_command("exec cat"), |c| {
            configure_wire_with(c, false, refuse)
        });
        assert_eq!(primitive, WirePrimitive::Pipe);
        assert!(std::os::unix::fs::FileTypeExt::is_fifo(
            &stdin.metadata().unwrap().file_type()
        ));
        echo_round_trip(stdin, stdout);
        assert!(child.wait().unwrap().success());
    }

    /// If only the second pair fails, the first must not leak into the
    /// command: both directions fall back together.
    #[test]
    fn wire_falls_back_when_only_the_second_pair_fails() {
        let mut calls = 0;
        let second_fails = || {
            calls += 1;
            if calls == 1 {
                UnixStream::pair()
            } else {
                Err(io::Error::from_raw_os_error(23)) // ENFILE
            }
        };
        let (primitive, stdin, stdout, mut child) = spawn_with(sh_command("exec cat"), |c| {
            configure_wire_with(c, false, second_fails)
        });
        assert_eq!(primitive, WirePrimitive::Pipe);
        echo_round_trip(stdin, stdout);
        assert!(child.wait().unwrap().success());
    }

    /// The child sees sockets on fds 0 and 1 - what upstream's `piped_child()`
    /// hands `ssh` - and stdout is non-blocking unless `--blocking-io`.
    #[cfg(target_os = "linux")]
    #[test]
    fn child_stdio_are_sockets_with_upstream_blocking_modes() {
        // The flags go through `$(...)` and are printed afterwards: dash applies
        // a command's redirections in the shell itself before forking, so
        // `grep ... >&2` would read the shell's fd 1 while it is stderr.
        let script = "for fd in 0 1; do [ -S /proc/self/fd/$fd ] && printf 'sock%s ' $fd; done; \
                      flags=$(grep -h '^flags' /proc/$$/fdinfo/0 /proc/$$/fdinfo/1); \
                      printf '%s\\n' \"$flags\" >&2";
        for blocking in [false, true] {
            let mut command = sh_command(script);
            command.stderr(Stdio::piped());
            let (primitive, stdin, mut stdout, child) =
                spawn_with(command, |c| configure_wire(c, blocking));
            assert_eq!(primitive, WirePrimitive::Socketpair);
            drop(stdin);
            let mut seen = String::new();
            stdout.read_to_string(&mut seen).unwrap();
            let output = child.wait_with_output().unwrap();
            assert_eq!(seen, "sock0 sock1 ");
            // fdinfo `flags` is octal; O_NONBLOCK is 04000.
            let flags: Vec<u32> = String::from_utf8(output.stderr)
                .unwrap()
                .lines()
                .map(|l| u32::from_str_radix(l.split_whitespace().nth(1).unwrap(), 8).unwrap())
                .collect();
            assert_eq!(flags.len(), 2);
            assert_eq!(flags[0] & 0o4000, 0, "child stdin must be blocking");
            assert_eq!(
                flags[1] & 0o4000 != 0,
                !blocking,
                "child stdout non-blocking iff blocking_io is off"
            );
        }
    }
}
