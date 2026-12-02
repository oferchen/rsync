use std::io::Write;

use core::message::{Message, Role, strings};
use logging_sink::MessageSink;

use crate::frontend::{execution::exit_trailer, write_message};

/// Reports an option-value refusal the way upstream's `option_error()` does
/// and returns the exit code.
///
/// upstream: options.c:933 option_error() - `RSYNC_NAME ": %s"` on its own
/// line, then main.c:1916-1917 `exit_cleanup(RERR_SYNTAX)` prints the
/// trailer, so the cause is never folded into the trailer text.
pub(super) fn fail_with_option_error<Err>(cause: Message, stderr: &mut MessageSink<Err>) -> i32
where
    Err: Write,
{
    let line = format!("{}: {}", stderr.brand().client_program_name(), cause.text());
    fail_with_cause_line(&line, &cause, Role::Client, stderr)
}

/// Reports a parse refusal printed with a bare `rprintf(FERROR, ...)` before
/// `exit_cleanup()`, and returns the exit code.
///
/// upstream: options.c:484-487 parse_output_words() - the cause line carries
/// no program-name prefix, then the syntax trailer follows on its own line.
pub(super) fn fail_with_ferror_line<Err>(cause: Message, stderr: &mut MessageSink<Err>) -> i32
where
    Err: Write,
{
    let line = cause.text().to_owned();
    fail_with_cause_line(&line, &cause, Role::Client, stderr)
}

/// Reports a transfer-setup refusal - a bare `rprintf(FERROR, ...)` cause line
/// followed by a trailer tagged with the role the client has already taken -
/// and returns the exit code.
///
/// upstream: rsync.c:132-134 setup_iconv() - the cause line has no prefix and
/// `exit_cleanup(RERR_UNSUPPORTED)` tags the trailer with who_am_i(), which is
/// the sender on a push or local copy and the Receiver on a pull.
pub(super) fn fail_with_setup_error<Err>(
    cause: Message,
    role: Role,
    stderr: &mut MessageSink<Err>,
) -> i32
where
    Err: Write,
{
    let line = cause.text().to_owned();
    fail_with_cause_line(&line, &cause, role, stderr)
}

fn fail_with_cause_line<Err>(
    line: &str,
    cause: &Message,
    role: Role,
    stderr: &mut MessageSink<Err>,
) -> i32
where
    Err: Write,
{
    let _ = stderr.write_escaped_line(line);
    let code = cause.code().unwrap_or(1);
    if let Some(template) = strings::exit_code_message(code) {
        let trailer = exit_trailer(template, role);
        if write_message(&trailer, stderr).is_err() {
            let _ = writeln!(stderr.writer_mut(), "{trailer}");
        }
    }
    code
}

/// Writes a message to stderr, falling back to a plain string on failure.
pub(super) fn emit_message_with_fallback<Err>(
    message: &Message,
    fallback: &str,
    stderr: &mut MessageSink<Err>,
) where
    Err: Write,
{
    if write_message(message, stderr).is_err() {
        let _ = writeln!(stderr.writer_mut(), "{fallback}");
    }
}

/// Emits an error message to stderr and returns the associated exit code.
pub(super) fn fail_with_message<Err>(message: Message, stderr: &mut MessageSink<Err>) -> i32
where
    Err: Write,
{
    let brand = stderr.brand();
    let fallback = message.clone().with_brand(brand).to_string();
    emit_message_with_fallback(&message, &fallback, stderr);
    message.code().unwrap_or(1)
}

#[cfg(any(
    not(all(any(unix, windows), feature = "acl")),
    not(all(any(unix, windows), feature = "xattr"))
))]
/// Emits an error message with a caller-supplied fallback string and returns the exit code.
pub(super) fn fail_with_custom_fallback<Err>(
    message: Message,
    fallback: String,
    stderr: &mut MessageSink<Err>,
) -> i32
where
    Err: Write,
{
    emit_message_with_fallback(&message, &fallback, stderr);
    message.code().unwrap_or(1)
}
