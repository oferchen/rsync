//! Counting a command's file opens and descriptor stats with `strace`.
//!
//! For tests that pin how many times a file is opened, such as the sender's
//! one open per source file (upstream `sender.c:664-808`), or how many times
//! an open descriptor is stat'd, such as the sender's one `do_fstat` per
//! source (`sender.c:738`). The trace follows every thread and child of the
//! command (`-f`), so the command under trace must be the only process making
//! the calls being counted - a daemon on the other end of the transfer runs
//! untraced.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// The open calls recorded, as an strace regex because the set differs by
/// target: glibc reaches `openat`, musl on x86_64 the plain `open` (which
/// aarch64 does not have), and the confined resolvers `openat2`.
const OPEN_CALLS: &str = "trace=/^open(at2?)?$";

/// Every stat-family call, by strace's own classes: the descriptor forms are
/// picked out of these by [`is_descriptor_stat`].
const STAT_CALLS: &str = "trace=%stat,%lstat,%fstat";

/// The paths a traced command passed to its open calls, one per call.
#[derive(Debug)]
pub struct OpenTrace {
    paths: Vec<PathBuf>,
}

impl OpenTrace {
    /// Runs `program` with `args` under `strace -f`, writing the raw trace to
    /// `log`, and returns the command's output with its recorded opens.
    ///
    /// # Errors
    ///
    /// Returns an error if `strace` cannot be spawned or `log` cannot be read.
    pub fn record<I, S>(
        strace: &Path,
        log: &Path,
        program: &Path,
        args: I,
    ) -> io::Result<(Output, Self)>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let (output, trace) = run_traced(strace, OPEN_CALLS, log, program, args)?;
        let paths = trace.lines().filter_map(opened_path).collect();
        Ok((output, Self { paths }))
    }

    /// How many opens named a file whose final component is `name`, by full
    /// path or relative to a directory descriptor.
    #[must_use]
    pub fn opens_of(&self, name: &OsStr) -> usize {
        self.paths
            .iter()
            .filter(|path| path.file_name() == Some(name))
            .count()
    }
}

/// The number of stat calls a traced command made on an open descriptor.
#[derive(Debug)]
pub struct FdStatTrace {
    calls: usize,
}

impl FdStatTrace {
    /// Runs `program` with `args` under `strace -f`, writing the raw trace to
    /// `log`, and returns the command's output with its descriptor stats.
    ///
    /// # Errors
    ///
    /// Returns an error if `strace` cannot be spawned or `log` cannot be read.
    pub fn record<I, S>(
        strace: &Path,
        log: &Path,
        program: &Path,
        args: I,
    ) -> io::Result<(Output, Self)>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let (output, trace) = run_traced(strace, STAT_CALLS, log, program, args)?;
        let calls = trace
            .lines()
            .filter(|line| is_descriptor_stat(line))
            .count();
        Ok((output, Self { calls }))
    }

    /// How many stat calls named an open descriptor rather than a path.
    #[must_use]
    pub const fn calls(&self) -> usize {
        self.calls
    }
}

/// Runs `program` under `strace -f -e <filter>` and returns its output with the
/// raw trace text.
fn run_traced<I, S>(
    strace: &Path,
    filter: &str,
    log: &Path,
    program: &Path,
    args: I,
) -> io::Result<(Output, String)>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = Command::new(strace)
        .args(["-f", "-qq", "-e", filter, "-o"])
        .arg(log)
        .arg("--")
        .arg(program)
        .args(args)
        .stdin(Stdio::null())
        .output()?;
    Ok((output, fs::read_to_string(log)?))
}

/// Whether one trace line is a stat of an open descriptor: `fstat`/`fstat64`,
/// or an `*at`/`statx` call with an empty path and `AT_EMPTY_PATH`, which is
/// how glibc and Rust's std issue `fstat`. A `<... resumed>` line carries no
/// arguments, so an interrupted call counts once, on its first line.
fn is_descriptor_stat(line: &str) -> bool {
    let Some(call) = line.split_whitespace().nth(1) else {
        return false;
    };
    call.starts_with("fstat(")
        || call.starts_with("fstat64(")
        || (line.contains(", \"\",") && line.contains("AT_EMPTY_PATH"))
}

/// The path argument of one `open`/`openat`/`openat2` trace line: the first quoted
/// string. An interrupted call (`<unfinished ...>`) carries its path on the
/// first line and none on the `<... resumed>` line, so each call counts once.
fn opened_path(line: &str) -> Option<PathBuf> {
    let call = line.find("open")?;
    let quoted = &line[call..];
    let start = quoted.find('"')? + 1;
    let len = quoted[start..].find('"')?;
    Some(PathBuf::from(OsString::from(&quoted[start..start + len])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_absolute_and_a_relative_open_both_name_the_file() {
        let trace = OpenTrace {
            paths: [
                "12 openat(AT_FDCWD, \"/src/a.bin\", O_RDONLY|O_CLOEXEC) = 5",
                "12 openat(4, \"a.bin\", O_RDONLY|O_NOFOLLOW|O_CLOEXEC) = 6",
                "13 openat(AT_FDCWD, \"/src/b.bin\", O_RDONLY <unfinished ...>",
                "13 <... openat resumed>) = 7",
                "14 open(\"/src/b.bin\", O_RDONLY|O_LARGEFILE|O_CLOEXEC) = 8",
            ]
            .into_iter()
            .filter_map(opened_path)
            .collect(),
        };
        assert_eq!(trace.opens_of(OsStr::new("a.bin")), 2);
        assert_eq!(trace.opens_of(OsStr::new("b.bin")), 2);
        assert_eq!(trace.opens_of(OsStr::new("src")), 0);
    }

    #[test]
    fn only_stats_of_an_open_descriptor_count() {
        let lines = [
            "7 statx(9, \"\", AT_STATX_SYNC_AS_STAT|AT_EMPTY_PATH, STATX_ALL, {}) = 0",
            "7 newfstatat(9, \"\", {st_mode=S_IFREG|0644}, AT_EMPTY_PATH) = 0",
            "7 fstat(3, {st_mode=S_IFREG|0644, st_size=2}) = 0",
            "7 statx(9, \"\", AT_STATX_SYNC_AS_STAT|AT_EMPTY_PATH, STATX_ALL <unfinished ...>",
            "7 <... statx resumed>{}) = 0",
            "7 newfstatat(5, \"a/f1\", {st_mode=S_IFREG|0644}, 0) = 0",
            "7 statx(AT_FDCWD, \"src/f1\", AT_STATX_SYNC_AS_STAT|AT_SYMLINK_NOFOLLOW, STATX_ALL, {}) = 0",
            "7 newfstatat(13, \"f1\", 0x7ffe, AT_SYMLINK_NOFOLLOW) = -1 ENOENT (No such file)",
        ];
        assert_eq!(lines.iter().filter(|l| is_descriptor_stat(l)).count(), 4);
    }
}
