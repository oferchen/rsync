//! The diagnostics a sender prints when it cannot re-read an abbreviated
//! xattr value a generator asked for.
//!
//! upstream: xattrs.c:197-240 `get_xattr_data()`, xattrs.c:686-697
//! `send_xattr_request()`.

use metadata::{StagedRead, reread_query_is_silent};

use super::upstream_io_error;

/// The line `get_xattr_data()` prints for a failed re-read of `local_name`.
///
/// `full_name` is the entry as `full_fname()` renders it. A value, and an
/// unsupported-attribute query, which upstream returns without a message,
/// give `None`.
///
/// upstream: xattrs.c:205-206 (`ENOTSUP` silent), :208-210 (query),
/// :226-229 (read), :231-234 (short read, printed without the `rsync:`
/// prefix by rprintf).
#[must_use]
pub fn reread_failure_line(
    read: &StagedRead,
    full_name: &str,
    local_name: &[u8],
) -> Option<String> {
    let name = String::from_utf8_lossy(local_name);
    match read {
        StagedRead::Value(_) => None,
        StagedRead::Query(error) if reread_query_is_silent(error) => None,
        StagedRead::Query(error) => Some(format!(
            "rsync: [sender] get_xattr_data: lgetxattr({full_name},\"{name}\",0) failed: {}\n",
            upstream_io_error(error),
        )),
        StagedRead::Read { len, error } => Some(format!(
            "rsync: [sender] get_xattr_data: lgetxattr({full_name},\"{name}\",{len}) failed: {}\n",
            upstream_io_error(error),
        )),
        StagedRead::Short { len, got } => Some(format!(
            "get_xattr_data: lgetxattr({full_name},\"{name}\",{len}) returned {got}\n"
        )),
    }
}

/// The line `send_xattr_request()` prints after any failed re-read, naming
/// the attribute by its local name and the file by its file-list name.
///
/// upstream: xattrs.c:690-692.
#[must_use]
pub fn reread_failed_line(local_name: &[u8], fname: &str) -> String {
    format!(
        "failed to re-read xattr {} for {fname}\n",
        String::from_utf8_lossy(local_name)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    fn errno(code: i32) -> io::Error {
        io::Error::from_raw_os_error(code)
    }

    #[test]
    fn each_failed_stage_prints_its_own_upstream_line() {
        let full = "\"/src/f\"";
        let query = reread_failure_line(
            &StagedRead::Query(errno(fast_io::errno::EACCES)),
            full,
            b"user.a",
        );
        assert_eq!(
            query.as_deref(),
            Some(
                "rsync: [sender] get_xattr_data: lgetxattr(\"/src/f\",\"user.a\",0) failed: Permission denied (13)\n"
            )
        );
        let read = reread_failure_line(
            &StagedRead::Read {
                len: 40,
                error: errno(fast_io::errno::EACCES),
            },
            full,
            b"user.a",
        );
        assert_eq!(
            read.as_deref(),
            Some(
                "rsync: [sender] get_xattr_data: lgetxattr(\"/src/f\",\"user.a\",40) failed: Permission denied (13)\n"
            )
        );
        let short = reread_failure_line(&StagedRead::Short { len: 40, got: 12 }, full, b"user.a");
        assert_eq!(
            short.as_deref(),
            Some("get_xattr_data: lgetxattr(\"/src/f\",\"user.a\",40) returned 12\n")
        );
    }

    #[test]
    fn a_value_and_an_unsupported_query_print_nothing() {
        assert_eq!(
            reread_failure_line(&StagedRead::Value(vec![1]), "\"f\"", b"user.a"),
            None
        );
        let unsupported = StagedRead::Query(errno(fast_io::errno::ENOTSUP));
        assert_eq!(reread_failure_line(&unsupported, "\"f\"", b"user.a"), None);
    }

    #[test]
    fn the_closing_line_names_the_local_attribute_and_the_list_name() {
        assert_eq!(
            reread_failed_line(b"user.a", "d/f"),
            "failed to re-read xattr user.a for d/f\n"
        );
    }
}
