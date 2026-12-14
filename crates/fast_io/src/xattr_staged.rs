//! The size-query-then-read of one extended-attribute value, reported stage
//! by stage as upstream's `get_xattr_data()` reports it.
//!
//! upstream: xattrs.c:197-240 `get_xattr_data()`.

use std::io;

/// How one size-query-then-read of an attribute value ended, stage by stage,
/// as upstream's `get_xattr_data()` reports it.
#[derive(Debug)]
pub enum StagedRead {
    /// The whole value.
    Value(Vec<u8>),
    /// The size query failed (`lgetxattr(name, NULL, 0)`).
    Query(io::Error),
    /// The read of the `len` bytes the query announced failed.
    Read {
        /// The length the size query returned.
        len: usize,
        /// The read's error.
        error: io::Error,
    },
    /// The read returned `got` bytes where the query announced `len`.
    Short {
        /// The length the size query returned.
        len: usize,
        /// The length the read returned.
        got: usize,
    },
}

/// Runs `query`, then `read` into a buffer of the length it returned,
/// classifying the result. Neither call is retried.
pub(crate) fn staged(
    query: impl FnOnce() -> io::Result<usize>,
    read: impl FnOnce(&mut [u8]) -> io::Result<usize>,
) -> StagedRead {
    let len = match query() {
        Ok(len) => len,
        Err(error) => return StagedRead::Query(error),
    };
    let mut buf = vec![0; len];
    // upstream: xattrs.c:216 - an empty value is not read a second time.
    if len == 0 {
        return StagedRead::Value(buf);
    }
    match read(&mut buf) {
        Ok(got) if got == len => StagedRead::Value(buf),
        Ok(got) => StagedRead::Short { len, got },
        Err(error) => StagedRead::Read { len, error },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A value that grows between the calls fails the read (`ERANGE`) and
    /// one that shrinks returns short; neither is read again, because
    /// upstream reports both (xattrs.c:222-236).
    #[test]
    fn staged_read_reports_a_value_that_changed_between_the_calls() {
        match staged(
            || Ok(40),
            |_| Err(io::Error::from_raw_os_error(libc::ERANGE)),
        ) {
            StagedRead::Read { len, error } => {
                assert_eq!(len, 40);
                assert_eq!(error.raw_os_error(), Some(libc::ERANGE));
            }
            other => panic!("expected a read failure, got {other:?}"),
        }
        match staged(|| Ok(40), |_| Ok(12)) {
            StagedRead::Short { len, got } => assert_eq!((len, got), (40, 12)),
            other => panic!("expected a short read, got {other:?}"),
        }
    }

    #[test]
    fn staged_read_of_an_empty_value_skips_the_read() {
        match staged(|| Ok(0), |_| panic!("an empty value is not read")) {
            StagedRead::Value(value) => assert!(value.is_empty()),
            other => panic!("expected an empty value, got {other:?}"),
        }
    }
}
