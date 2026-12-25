//! The failure of a `--read-batch` replay to read the recorded stream.
//!
//! Under `--dry-run` or `--list-only` the receiver skips parts of a recorded
//! row that the batch still holds, so the leftover bytes are read as the next
//! row. How far the stream was read decides which upstream process reports the
//! failure and which exit code the run ends with, so the error carries both.

use std::error::Error;
use std::fmt;
use std::io;

use protocol::{ProtocolViolation, VarintOverflow};

/// How far a replay that writes nothing has read the recorded stream.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::receiver) enum ReplayStage {
    /// Not started: errors keep their own form.
    #[default]
    Setup,
    /// The file list. upstream: main.c:1396 reads it before do_recv() forks.
    FileList,
    /// The recorded rows, in a replay that writes them. Only the end of the
    /// batch is reported from here; other errors keep their own form.
    WrittenRows,
    /// The recorded rows and the statistics that follow them, in a replay that
    /// writes nothing.
    Rows,
    /// The generator was handed a sub-list after it had freed all its lists.
    ListForwardedTooLate,
    /// The end of run. upstream: main.c:927 sets `shutting_down`.
    Goodbye,
}

impl ReplayStage {
    /// Whether a replay that writes nothing has got to the recorded rows.
    pub(in crate::receiver) const fn past_file_list(self) -> bool {
        !matches!(self, Self::Setup | Self::FileList | Self::WrittenRows)
    }
}

/// What stopped the read of the recorded stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplayStreamFault {
    /// The receiver's `exit_cleanup(RERR_PROTOCOL)`, with the line before it.
    Protocol(String),
    /// The same exit taken by the generator, which decodes every file list the
    /// receiver forwards to it.
    GeneratorProtocol(String),
    /// The receiver's `exit_cleanup(RERR_STREAMIO)`, with the line before it.
    Stream(String),
    /// The batch ended in the middle of a row.
    Eof,
    /// The batch ended in the file list, which one process reads.
    EofInFileList,
}

/// A recorded stream that a replay could not read to its end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplayStreamError {
    fault: ReplayStreamFault,
    at_goodbye: bool,
    protocol: u8,
    bytes_read: u64,
}

impl ReplayStreamError {
    /// Tags `error` with where the replay stood, or hands it back when it did
    /// not come from the recorded rows.
    pub(in crate::receiver) fn wrap(
        error: io::Error,
        stage: ReplayStage,
        protocol: u8,
        bytes_read: u64,
    ) -> io::Error {
        if stage == ReplayStage::Setup {
            return error;
        }
        let Some(fault) = classify(&error, stage) else {
            return error;
        };
        io::Error::new(
            io::ErrorKind::InvalidData,
            Self {
                fault,
                at_goodbye: stage == ReplayStage::Goodbye,
                protocol,
                bytes_read,
            },
        )
    }

    /// The replay failure inside `error`, if it is one.
    #[must_use]
    pub fn from_io(error: &io::Error) -> Option<&Self> {
        error.get_ref()?.downcast_ref()
    }

    /// What stopped the read.
    #[must_use]
    pub const fn fault(&self) -> &ReplayStreamFault {
        &self.fault
    }

    /// Whether the failure is in the read after the recorded statistics, where
    /// upstream's receiver no longer tells its generator how it exits
    /// (cleanup.c, `shutting_down`).
    #[must_use]
    pub const fn at_goodbye(&self) -> bool {
        self.at_goodbye
    }

    /// The protocol the batch was recorded at.
    #[must_use]
    pub const fn protocol(&self) -> u8 {
        self.protocol
    }

    /// How many bytes of the recorded stream were read, the batch header not
    /// included.
    #[must_use]
    pub const fn bytes_read(&self) -> u64 {
        self.bytes_read
    }
}

/// Sorts a read failure by the exit upstream takes for it. `None` is a failure
/// outside the stream itself: a signal, or a local I/O error.
fn classify(error: &io::Error, stage: ReplayStage) -> Option<ReplayStreamFault> {
    let at_end = error.kind() == io::ErrorKind::UnexpectedEof;
    match stage {
        ReplayStage::FileList => return at_end.then_some(ReplayStreamFault::EofInFileList),
        ReplayStage::WrittenRows => return at_end.then_some(ReplayStreamFault::Eof),
        _ => {}
    }
    match error.kind() {
        io::ErrorKind::UnexpectedEof => return Some(ReplayStreamFault::Eof),
        io::ErrorKind::InvalidData => {}
        _ => return None,
    }
    let inner = error.get_ref()?;
    if inner.is::<ProtocolViolation>() {
        let line = error.to_string();
        return Some(if stage == ReplayStage::ListForwardedTooLate {
            ReplayStreamFault::GeneratorProtocol(line)
        } else {
            ReplayStreamFault::Protocol(line)
        });
    }
    Some(ReplayStreamFault::Stream(
        inner
            .downcast_ref::<VarintOverflow>()
            .map_or_else(|| error.to_string(), VarintOverflow::cause_line),
    ))
}

impl fmt::Display for ReplayStreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.fault {
            ReplayStreamFault::Protocol(line)
            | ReplayStreamFault::GeneratorProtocol(line)
            | ReplayStreamFault::Stream(line) => f.write_str(line),
            ReplayStreamFault::Eof => f.write_str("the batch ends in the middle of a row"),
            ReplayStreamFault::EofInFileList => f.write_str("the batch ends in the file list"),
        }
    }
}

impl Error for ReplayStreamError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn wrap(error: io::Error, stage: ReplayStage) -> io::Error {
        ReplayStreamError::wrap(error, stage, 32, 7)
    }

    /// The exit code follows from the kind of failure, so each kind keeps its
    /// own variant and the text upstream prints for it.
    #[test]
    fn each_failure_keeps_the_exit_upstream_takes() {
        let overflow = protocol::read_varint(&mut [0xf8u8, 0, 0, 0, 0, 0].as_slice()).unwrap_err();
        let cases = [
            (
                protocol::protocol_violation("Invalid checksum count -5 [receiver]"),
                ReplayStreamFault::Protocol("Invalid checksum count -5 [receiver]".to_owned()),
            ),
            (
                overflow,
                ReplayStreamFault::Stream("Overflow in read_varint()".to_owned()),
            ),
            (
                io::Error::from(io::ErrorKind::UnexpectedEof),
                ReplayStreamFault::Eof,
            ),
        ];
        for (error, fault) in cases {
            let wrapped = wrap(error, ReplayStage::Rows);
            let replay = ReplayStreamError::from_io(&wrapped).expect("tagged");
            assert_eq!(*replay.fault(), fault);
            assert!(!replay.at_goodbye());
            assert_eq!((replay.protocol(), replay.bytes_read()), (32, 7));
        }
    }

    /// A sub-list both processes hold no list for is refused by the receiver;
    /// one only the generator is too late for ends the run from there.
    #[test]
    fn the_process_that_refuses_a_late_sub_list_reports_it() {
        let line = "rsync: refusing sub-flist after final flist was freed".to_owned();
        for (stage, fault) in [
            (ReplayStage::Rows, ReplayStreamFault::Protocol(line.clone())),
            (
                ReplayStage::ListForwardedTooLate,
                ReplayStreamFault::GeneratorProtocol(line),
            ),
        ] {
            let refused = super::super::ndx_stream::subflist_after_final_flist_freed();
            let wrapped = wrap(refused, stage);
            let replay = ReplayStreamError::from_io(&wrapped).expect("tagged");
            assert_eq!(*replay.fault(), fault);
        }
    }

    /// A signal or a local I/O failure is not a damaged stream, and a replay
    /// that has not reached the rows keeps its error untouched.
    #[test]
    fn other_failures_are_handed_back() {
        let denied = wrap(
            io::Error::from(io::ErrorKind::PermissionDenied),
            ReplayStage::Goodbye,
        );
        assert!(ReplayStreamError::from_io(&denied).is_none());
        for stage in [ReplayStage::Setup, ReplayStage::FileList] {
            let early = wrap(protocol::protocol_violation("x"), stage);
            assert!(ReplayStreamError::from_io(&early).is_none());
        }
        let writing = wrap(
            io::Error::from(io::ErrorKind::UnexpectedEof),
            ReplayStage::Setup,
        );
        assert!(ReplayStreamError::from_io(&writing).is_none());
    }

    /// The file list is read before upstream forks, so its end is reported by
    /// the one process there is.
    #[test]
    fn an_end_inside_the_file_list_is_told_from_one_inside_a_row() {
        let cut = wrap(
            io::Error::from(io::ErrorKind::UnexpectedEof),
            ReplayStage::FileList,
        );
        let replay = ReplayStreamError::from_io(&cut).expect("tagged");
        assert_eq!(*replay.fault(), ReplayStreamFault::EofInFileList);
    }

    /// A replay that writes its rows reports the end of the batch too, but
    /// keeps the form of every other error.
    #[test]
    fn a_writing_replay_reports_only_the_end_of_the_batch() {
        let cut = wrap(
            io::Error::from(io::ErrorKind::UnexpectedEof),
            ReplayStage::WrittenRows,
        );
        let replay = ReplayStreamError::from_io(&cut).expect("tagged");
        assert_eq!(*replay.fault(), ReplayStreamFault::Eof);
        let refused = wrap(protocol::protocol_violation("x"), ReplayStage::WrittenRows);
        assert!(ReplayStreamError::from_io(&refused).is_none());
    }
}
