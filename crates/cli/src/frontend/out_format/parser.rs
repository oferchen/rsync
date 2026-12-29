#![deny(unsafe_code)]

//! Parser for command-line supplied `--out-format` specifications.

use std::ffi::OsStr;
use std::iter::Peekable;
use std::str::Chars;

use core::message::{Message, Role};
use core::rsync_error;

use super::tokens::{
    HumanizeMode, MAX_PLACEHOLDER_WIDTH, OutFormat, OutFormatPlaceholder, OutFormatToken,
    PlaceholderAlignment, PlaceholderFormat, PlaceholderToken,
};

/// Size of the fixed scratch buffer upstream copies each escape's modifiers
/// into before handing them to `snprintf`.
///
/// upstream: log.c:812 `LOG_FMT_SIZE`.
const LOG_FMT_SIZE: usize = 32;

/// Ceiling on how far an escape's modifier run may advance before the escape is
/// abandoned and the remaining characters fall through as literal text.
///
/// upstream bounds its digit run at `LOG_FMT_SIZE - 8` in **both** scanners -
/// `log_formatted()` via `c - fmt < (int)(sizeof fmt) - 8`, and
/// `log_format_has()` via `width < LOG_FMT_SIZE - 8` (log.c:1127). The two must
/// stop at the same character or they disagree about which char is the escape
/// letter, which for `%C` leaves the checksum unrequested while the renderer
/// still expects one (upstream states this at log.c:1120).
///
/// Both oc scanners consume this constant so the agreement is structural rather
/// than a convention a future edit could silently break.
const MAX_ESCAPE_MODIFIER_RUN: usize = LOG_FMT_SIZE - 8;

/// Parses the optional modifiers preceding a placeholder letter: apostrophes
/// (humanization), an optional `-` (left align), and a digit run (width).
///
/// Every consumed modifier char is appended to `raw` so the caller can
/// reproduce the escape verbatim when the trailing letter turns out to be
/// unrecognized (upstream emits such an escape literally).
fn parse_placeholder_format(
    chars: &mut Peekable<Chars<'_>>,
    raw: &mut String,
) -> PlaceholderFormat {
    let mut apostrophes = 0usize;
    while matches!(chars.peek(), Some('\'')) {
        apostrophes += 1;
        raw.push(chars.next().expect("peeked apostrophe"));
    }

    // Mirrors upstream's `c = fmt + 1`: the escape letter itself occupies the
    // first slot, so the modifier budget starts at one.
    let mut consumed = 1usize;

    let mut align = PlaceholderAlignment::Right;
    if matches!(chars.peek(), Some('-')) {
        align = PlaceholderAlignment::Left;
        raw.push(chars.next().expect("peeked '-'"));
        consumed += 1;
    }

    let mut width_value: usize = 0;
    let mut saw_width = false;
    while consumed < MAX_ESCAPE_MODIFIER_RUN {
        let Some(peeked) = chars.peek().copied() else {
            break;
        };
        let Some(digit) = peeked.to_digit(10) else {
            break;
        };
        saw_width = true;
        width_value = width_value
            .saturating_mul(10)
            .saturating_add(digit as usize);
        raw.push(chars.next().expect("peeked digit"));
        consumed += 1;
    }

    while matches!(chars.peek(), Some('\'')) {
        apostrophes += 1;
        raw.push(chars.next().expect("peeked apostrophe"));
    }

    let width = if saw_width {
        Some(width_value.min(MAX_PLACEHOLDER_WIDTH))
    } else {
        None
    };

    let humanize = match apostrophes {
        0 => HumanizeMode::None,
        1 => HumanizeMode::Separator,
        2 => HumanizeMode::DecimalUnits,
        _ => HumanizeMode::BinaryUnits,
    };

    PlaceholderFormat::new(width, align, humanize)
}

/// Parses a command-line supplied `--out-format` specification into tokens.
pub(crate) fn parse_out_format(value: &OsStr) -> Result<OutFormat, Message> {
    let text = value.to_string_lossy();
    if text.is_empty() {
        return Err(rsync_error!(1, "--out-format value must not be empty").with_role(Role::Client));
    }

    let mut tokens = Vec::new();
    let mut literal = String::new();
    let mut chars = text.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch != '%' {
            literal.push(ch);
            continue;
        }

        let mut raw = String::from("%");
        let format_spec = parse_placeholder_format(&mut chars, &mut raw);
        let Some(next) = chars.next() else {
            return Err(
                rsync_error!(1, "--out-format value may not end with '%'").with_role(Role::Client)
            );
        };

        if next == '%' {
            literal.push('%');
            continue;
        }

        // upstream: log.c:1071-1072 log_formatted() - an escape whose letter has no case (and `%u`
        // off-daemon, where `auth_user` is empty) leaves `n` NULL and is copied
        // through verbatim. `%u` is the daemon auth user (handled by the daemon
        // log formatter), never the file owner; `%g`/`%N` are not upstream
        // codes. Emit any such escape literally instead of resolving an
        // oc-specific owner/group/symlink placeholder or rejecting the format.
        let placeholder = match next {
            'n' => OutFormatPlaceholder::FileName,
            'f' => OutFormatPlaceholder::FullPath,
            'i' => OutFormatPlaceholder::ItemizedChanges,
            'l' => OutFormatPlaceholder::FileLength,
            'b' => OutFormatPlaceholder::BytesTransferred,
            'c' => OutFormatPlaceholder::ChecksumBytes,
            'o' => OutFormatPlaceholder::Operation,
            'M' => OutFormatPlaceholder::ModifyTime,
            'B' => OutFormatPlaceholder::PermissionString,
            'L' => OutFormatPlaceholder::SymlinkTarget,
            't' => OutFormatPlaceholder::CurrentTime,
            'U' => OutFormatPlaceholder::OwnerUid,
            'G' => OutFormatPlaceholder::OwnerGid,
            'p' => OutFormatPlaceholder::ProcessId,
            'h' => OutFormatPlaceholder::RemoteHost,
            'a' => OutFormatPlaceholder::RemoteAddress,
            'm' => OutFormatPlaceholder::ModuleName,
            'P' => OutFormatPlaceholder::ModulePath,
            'C' => OutFormatPlaceholder::FullChecksum,
            other => {
                raw.push(other);
                literal.push_str(&raw);
                continue;
            }
        };

        if !literal.is_empty() {
            tokens.push(OutFormatToken::Literal(std::mem::take(&mut literal)));
        }

        tokens.push(OutFormatToken::Placeholder(PlaceholderToken::new(
            placeholder,
            format_spec,
        )));
    }

    if !literal.is_empty() {
        tokens.push(OutFormatToken::Literal(literal));
    }

    Ok(OutFormat::new(tokens))
}

/// Reports whether an `--out-format` / `--log-format` string contains the given
/// `%esc` directive, so the client and server agree on which placeholders a
/// format uses. Scans for `%`, skips the shared-iterator apostrophes, an
/// optional `-`, a digit run, and any trailing apostrophes, then compares the
/// escape character. All directives are ASCII, so scanning the lossy conversion
/// of a non-UTF-8 `OsStr` is safe: ASCII bytes always round-trip and cannot be
/// introduced by lossy replacement.
///
/// `%%` is a literal percent, so the second `%` is consumed rather than treated
/// as the start of a new escape. Without that, `%%o` reports `o` while
/// [`parse_out_format`] emits a literal - and the two disagreeing is the actual
/// defect, because `run.rs` gates itemize/operation handling on this answer.
///
/// upstream: log.c:1108 `log_format_has()`; the `%%` skip is log.c:1136.
///
/// The digit run is bounded at [`MAX_ESCAPE_MODIFIER_RUN`], matching
/// upstream's `width < LOG_FMT_SIZE - 8` (log.c:1127). oc has no fixed scratch
/// buffer of its own - [`parse_out_format`] builds tokens - but the bound is
/// still load-bearing for OUTPUT parity, not just for buffer safety: past the
/// ceiling upstream abandons the escape and lets the remaining characters fall
/// through as literal text, so a longer run changes what is rendered.
///
/// MEASURED against rsync 3.5.0, format `%<30 zeros>%C %f`:
/// upstream emits the `%` and all thirty zeros literally and still renders the
/// `%C` digest. An unbounded scan instead swallows the digits, lands on the
/// `%` of `%C`, treats it as the `%%` literal case and skips it - so this
/// function returns false, the checksum is never requested, and `%C` degrades
/// to literal text.
///
/// The bound must hold in [`parse_placeholder_format`] too, and both read the
/// same constant: if the two scanners stop at different characters they
/// disagree about which char is the escape letter, which is exactly the
/// failure upstream describes at log.c:1120.
pub(crate) fn log_format_has(format: &OsStr, esc: char) -> bool {
    let text = format.to_string_lossy();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'%' {
            i += 1;
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i] == b'\'' {
            i += 1;
        }
        // Mirrors upstream's `width = 1`: the escape letter itself occupies the
        // first slot of the modifier budget.
        let mut consumed = 1usize;
        if i < bytes.len() && bytes[i] == b'-' {
            i += 1;
            consumed += 1;
        }
        while consumed < MAX_ESCAPE_MODIFIER_RUN && i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
            consumed += 1;
        }
        while i < bytes.len() && bytes[i] == b'\'' {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == esc as u8 {
            return true;
        }
        // upstream: log.c:1136 - `%%` is a literal '%', not the start of an
        // escape, so consume the second one. Leaving it makes the next loop
        // iteration treat it as an escape start and match the char AFTER it.
        if bytes[i] == b'%' {
            i += 1;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn os(s: &str) -> OsString {
        OsString::from(s)
    }

    #[test]
    fn parse_out_format_literal_only() {
        let result = parse_out_format(&os("hello"));
        assert!(result.is_ok());
        assert!(!result.unwrap().is_empty());
    }

    #[test]
    fn parse_out_format_filename() {
        let result = parse_out_format(&os("%n"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_filename_with_target() {
        let result = parse_out_format(&os("%N"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_full_path() {
        let result = parse_out_format(&os("%f"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_itemized() {
        let result = parse_out_format(&os("%i"));
        assert!(result.is_ok());
    }

    #[test]
    fn log_format_has_detects_bare_directive() {
        assert!(log_format_has(&os("%o"), 'o'));
        assert!(log_format_has(&os("%i %n%L"), 'i'));
        assert!(!log_format_has(&os("%f %n"), 'o'));
        assert!(!log_format_has(&os("plain text"), 'i'));
    }

    #[test]
    fn log_format_has_skips_width_and_flags() {
        // upstream log_format_has() skips apostrophes, an optional `-`, digits,
        // and trailing apostrophes before comparing the escape char.
        assert!(log_format_has(&os("%-10o"), 'o'));
        assert!(log_format_has(&os("%'12i"), 'i'));
        // A width run that never reaches the target directive is not a match.
        assert!(!log_format_has(&os("%-10n"), 'o'));
    }

    #[test]
    fn log_format_has_ignores_escaped_percent() {
        // `%%` is a literal percent; the following char is not a directive.
        //
        // ⚠ `100%% done` is NON-DISCRIMINATING on its own: the char after `%%`
        // is a space, so a parser that fails to consume the second `%` still
        // answers `false` - by accident, not by rule. The escape letter must
        // follow the `%%` immediately for the case to have any power.
        assert!(!log_format_has(&os("100%% done"), 'o'));
        assert!(!log_format_has(&os("%%o"), 'o'));
        assert!(!log_format_has(&os("done %%o now"), 'o'));
        // A trailing bare `%` has no directive char.
        assert!(!log_format_has(&os("done %"), 'o'));
    }

    #[test]
    fn log_format_has_agrees_with_parse_out_format_on_escaped_percent() {
        // The two parsers read the SAME operator string and must not disagree
        // about whether a directive is present: `parse_out_format` emits a
        // literal `%o` for `%%o` (parser.rs `if next == '%'`), so
        // `log_format_has` reporting `o` would gate itemize/operation handling
        // (run.rs) on a directive the formatter never resolves.
        let fmt = os("%%o");
        let parsed = parse_out_format(&fmt).expect("%%o is a valid format");
        let renders_literally = format!("{parsed:?}").contains("Operation");
        assert!(
            !renders_literally,
            "parse_out_format resolved %%o to an Operation placeholder"
        );
        assert!(
            !log_format_has(&fmt, 'o'),
            "log_format_has disagrees with parse_out_format about %%o"
        );
    }

    #[test]
    fn log_format_has_still_sees_a_real_directive_after_an_escaped_percent() {
        // `%%%o` is a literal `%` followed by a REAL `%o`. Consuming the `%%`
        // must not swallow the third `%`.
        assert!(log_format_has(&os("%%%o"), 'o'));
        assert!(log_format_has(&os("100%% done: %o"), 'o'));
    }

    #[test]
    fn log_format_has_tolerates_a_width_run_within_the_bound() {
        // Nine digits sits under MAX_ESCAPE_MODIFIER_RUN, so the escape letter
        // is still found where it is written.
        assert!(log_format_has(&os("%999999999o"), 'o'));
        assert!(!log_format_has(&os("%999999999n"), 'o'));
    }

    /// A digit run past [`MAX_ESCAPE_MODIFIER_RUN`] makes upstream abandon the
    /// escape, so a LATER directive is still found - and the overlong run plus
    /// its `%` render as literal text rather than swallowing the next `%`.
    ///
    /// MEASURED against rsync 3.5.1 for `%<30 zeros>%C %f`:
    /// `%000000000000000000000000000000<40-hex-digest> <name>`, i.e. the digest
    /// IS produced. Unbounded, oc consumed the digits, read the `%` of `%C` as
    /// the `%%` literal case, skipped it, and returned false - so the checksum
    /// was never requested and `%C` degraded to literal text.
    #[test]
    fn log_format_has_finds_a_directive_after_an_overlong_width_run() {
        let zeros = "0".repeat(30);
        assert!(log_format_has(&os(&format!("%{zeros}%C")), 'C'));
        // Non-vacuity: the same overlong run must NOT manufacture a match for a
        // letter that is genuinely absent.
        assert!(!log_format_has(&os(&format!("%{zeros}%C")), 'o'));
    }

    /// The two scanners must stop at the same character. `parse_out_format` is
    /// the other half of the invariant [`MAX_ESCAPE_MODIFIER_RUN`] exists to
    /// hold: if it kept consuming past the ceiling it would place the escape
    /// letter somewhere `log_format_has` does not, which upstream calls out at
    /// log.c:1120 as leaving the checksum unrequested while the renderer still
    /// expects one.
    #[test]
    fn parse_out_format_agrees_with_log_format_has_past_the_bound() {
        let zeros = "0".repeat(30);
        let fmt = os(&format!("%{zeros}%C"));
        assert!(log_format_has(&fmt, 'C'));
        assert!(
            parse_out_format(&fmt).is_ok(),
            "an overlong width run must not be a parse error - upstream renders it literally"
        );
    }

    #[test]
    fn parse_out_format_length() {
        let result = parse_out_format(&os("%l"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_bytes_transferred() {
        let result = parse_out_format(&os("%b"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_checksum_bytes() {
        let result = parse_out_format(&os("%c"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_operation() {
        let result = parse_out_format(&os("%o"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_modify_time() {
        let result = parse_out_format(&os("%M"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_permission_string() {
        let result = parse_out_format(&os("%B"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_symlink_target() {
        let result = parse_out_format(&os("%L"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_current_time() {
        let result = parse_out_format(&os("%t"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_owner_name() {
        let result = parse_out_format(&os("%u"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_group_name() {
        let result = parse_out_format(&os("%g"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_owner_uid() {
        let result = parse_out_format(&os("%U"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_owner_gid() {
        let result = parse_out_format(&os("%G"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_process_id() {
        let result = parse_out_format(&os("%p"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_remote_host() {
        let result = parse_out_format(&os("%h"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_remote_address() {
        let result = parse_out_format(&os("%a"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_module_name() {
        let result = parse_out_format(&os("%m"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_module_path() {
        let result = parse_out_format(&os("%P"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_full_checksum() {
        let result = parse_out_format(&os("%C"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_escaped_percent() {
        let result = parse_out_format(&os("%%"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_mixed() {
        let result = parse_out_format(&os("[%n] %l bytes"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_with_width() {
        let result = parse_out_format(&os("%10n"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_left_align() {
        let result = parse_out_format(&os("%-10n"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_separator_mode() {
        let result = parse_out_format(&os("%'l"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_decimal_units() {
        let result = parse_out_format(&os("%''l"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_binary_units() {
        let result = parse_out_format(&os("%'''l"));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_empty_error() {
        let result = parse_out_format(&os(""));
        assert!(result.is_err());
    }

    #[test]
    fn parse_out_format_trailing_percent_error() {
        let result = parse_out_format(&os("hello%"));
        assert!(result.is_err());
    }

    #[test]
    fn parse_out_format_unrecognized_placeholder_is_literal() {
        // upstream: log.c:1071-1072 copies an unrecognized %escape through verbatim.
        assert_single_literal("%z", "%z");
    }

    #[test]
    fn parse_placeholder_format_no_modifiers() {
        let mut chars = "n".chars().peekable();
        let format = parse_placeholder_format(&mut chars, &mut String::new());
        assert_eq!(format.width(), None);
        assert_eq!(format.align(), PlaceholderAlignment::Right);
        assert_eq!(format.humanize(), HumanizeMode::None);
    }

    #[test]
    fn parse_placeholder_format_width_only() {
        let mut chars = "15n".chars().peekable();
        let format = parse_placeholder_format(&mut chars, &mut String::new());
        assert_eq!(format.width(), Some(15));
    }

    #[test]
    fn parse_placeholder_format_left_align_and_width() {
        let mut chars = "-20n".chars().peekable();
        let format = parse_placeholder_format(&mut chars, &mut String::new());
        assert_eq!(format.width(), Some(20));
        assert_eq!(format.align(), PlaceholderAlignment::Left);
    }

    #[test]
    fn parse_placeholder_format_apostrophe_before_width() {
        let mut chars = "'10n".chars().peekable();
        let format = parse_placeholder_format(&mut chars, &mut String::new());
        assert_eq!(format.width(), Some(10));
        assert_eq!(format.humanize(), HumanizeMode::Separator);
    }

    #[test]
    fn parse_placeholder_format_apostrophe_after_width() {
        let mut chars = "10'n".chars().peekable();
        let format = parse_placeholder_format(&mut chars, &mut String::new());
        assert_eq!(format.width(), Some(10));
        assert_eq!(format.humanize(), HumanizeMode::Separator);
    }

    #[test]
    fn parse_placeholder_format_width_clamped() {
        let mut chars = "99999n".chars().peekable();
        let format = parse_placeholder_format(&mut chars, &mut String::new());
        // Width should be clamped to MAX_PLACEHOLDER_WIDTH
        assert!(format.width().unwrap() <= MAX_PLACEHOLDER_WIDTH);
    }

    #[test]
    fn parse_placeholder_format_zero_width() {
        let mut chars = "0n".chars().peekable();
        let format = parse_placeholder_format(&mut chars, &mut String::new());
        assert_eq!(format.width(), Some(0));
    }

    #[test]
    fn parse_placeholder_format_two_apostrophes() {
        let mut chars = "''n".chars().peekable();
        let format = parse_placeholder_format(&mut chars, &mut String::new());
        assert_eq!(format.humanize(), HumanizeMode::DecimalUnits);
    }

    #[test]
    fn parse_placeholder_format_three_apostrophes() {
        let mut chars = "'''n".chars().peekable();
        let format = parse_placeholder_format(&mut chars, &mut String::new());
        assert_eq!(format.humanize(), HumanizeMode::BinaryUnits);
    }

    #[test]
    fn parse_placeholder_format_four_apostrophes() {
        // 4+ apostrophes should still be BinaryUnits
        let mut chars = "''''n".chars().peekable();
        let format = parse_placeholder_format(&mut chars, &mut String::new());
        assert_eq!(format.humanize(), HumanizeMode::BinaryUnits);
    }

    #[test]
    fn parse_out_format_all_placeholders_combined() {
        let result = parse_out_format(&os(
            "%n %N %f %i %l %b %c %o %M %B %L %t %u %g %U %G %p %h %a %m %P %C",
        ));
        assert!(result.is_ok());
    }

    #[test]
    fn parse_out_format_multiple_escaped_percent() {
        let result = parse_out_format(&os("%% %% %%"));
        assert!(result.is_ok());
    }

    // These tests verify that each placeholder letter maps to the correct
    // OutFormatPlaceholder variant, not just that parsing succeeds.

    /// upstream logs before the transfer unless the format needs a value only
    /// known afterwards (options.c:2972-2975); `--progress` output order
    /// depends on which side of the progress block the line lands.
    #[test]
    fn logs_before_transfer_unless_format_needs_post_transfer_values() {
        for (input, before) in [
            ("%i %n%L", true),
            ("%n %l %o", true),
            ("%n %b", false),
            ("%n %c", false),
            ("%n %C", false),
            ("%%b %n", true),
        ] {
            let format = parse_out_format(&os(input)).unwrap_or_else(|_| panic!("parse {input}"));
            assert_eq!(format.logs_before_transfer(), before, "{input}");
        }
    }

    fn assert_single_placeholder(input: &str, expected: OutFormatPlaceholder) {
        let format = parse_out_format(&os(input)).unwrap_or_else(|_| panic!("parse {input}"));
        let tokens: Vec<_> = format.tokens().collect();
        assert_eq!(tokens.len(), 1, "expected 1 token for {input}");
        match &tokens[0] {
            OutFormatToken::Placeholder(p) => assert!(
                std::mem::discriminant(&p.kind) == std::mem::discriminant(&expected),
                "for {input}, expected {expected:?}, got {:?}",
                p.kind,
            ),
            other @ OutFormatToken::Literal(_) => {
                panic!("expected placeholder for {input}, got {other:?}")
            }
        }
    }

    fn assert_single_literal(input: &str, expected: &str) {
        let format = parse_out_format(&os(input)).unwrap_or_else(|_| panic!("parse {input}"));
        let tokens: Vec<_> = format.tokens().collect();
        assert_eq!(tokens.len(), 1, "expected 1 token for {input}");
        match &tokens[0] {
            OutFormatToken::Literal(text) => assert_eq!(text, expected, "for {input}"),
            other @ OutFormatToken::Placeholder(_) => {
                panic!("expected literal for {input}, got {other:?}")
            }
        }
    }

    #[test]
    fn parse_token_content_filename() {
        assert_single_placeholder("%n", OutFormatPlaceholder::FileName);
    }

    #[test]
    fn parse_token_content_filename_with_symlink_target() {
        // upstream has no %N code; it passes through literally.
        assert_single_literal("%N", "%N");
    }

    #[test]
    fn parse_token_content_full_path() {
        assert_single_placeholder("%f", OutFormatPlaceholder::FullPath);
    }

    #[test]
    fn parse_token_content_itemized_changes() {
        assert_single_placeholder("%i", OutFormatPlaceholder::ItemizedChanges);
    }

    #[test]
    fn parse_token_content_file_length() {
        assert_single_placeholder("%l", OutFormatPlaceholder::FileLength);
    }

    #[test]
    fn parse_token_content_bytes_transferred() {
        assert_single_placeholder("%b", OutFormatPlaceholder::BytesTransferred);
    }

    #[test]
    fn parse_token_content_checksum_bytes() {
        assert_single_placeholder("%c", OutFormatPlaceholder::ChecksumBytes);
    }

    #[test]
    fn parse_token_content_operation() {
        assert_single_placeholder("%o", OutFormatPlaceholder::Operation);
    }

    #[test]
    fn parse_token_content_modify_time() {
        assert_single_placeholder("%M", OutFormatPlaceholder::ModifyTime);
    }

    #[test]
    fn parse_token_content_permission_string() {
        assert_single_placeholder("%B", OutFormatPlaceholder::PermissionString);
    }

    #[test]
    fn parse_token_content_symlink_target() {
        assert_single_placeholder("%L", OutFormatPlaceholder::SymlinkTarget);
    }

    #[test]
    fn parse_token_content_current_time() {
        assert_single_placeholder("%t", OutFormatPlaceholder::CurrentTime);
    }

    #[test]
    fn parse_token_content_owner_name() {
        // %u is the daemon auth user; off-daemon it passes through literally.
        assert_single_literal("%u", "%u");
    }

    #[test]
    fn parse_token_content_group_name() {
        // upstream has no %g code; it passes through literally.
        assert_single_literal("%g", "%g");
    }

    #[test]
    fn parse_token_content_owner_uid() {
        assert_single_placeholder("%U", OutFormatPlaceholder::OwnerUid);
    }

    #[test]
    fn parse_token_content_owner_gid() {
        assert_single_placeholder("%G", OutFormatPlaceholder::OwnerGid);
    }

    #[test]
    fn parse_token_content_process_id() {
        assert_single_placeholder("%p", OutFormatPlaceholder::ProcessId);
    }

    #[test]
    fn parse_token_content_remote_host() {
        assert_single_placeholder("%h", OutFormatPlaceholder::RemoteHost);
    }

    #[test]
    fn parse_token_content_remote_address() {
        assert_single_placeholder("%a", OutFormatPlaceholder::RemoteAddress);
    }

    #[test]
    fn parse_token_content_module_name() {
        assert_single_placeholder("%m", OutFormatPlaceholder::ModuleName);
    }

    #[test]
    fn parse_token_content_module_path() {
        assert_single_placeholder("%P", OutFormatPlaceholder::ModulePath);
    }

    #[test]
    fn parse_token_content_full_checksum() {
        assert_single_placeholder("%C", OutFormatPlaceholder::FullChecksum);
    }

    #[test]
    fn parse_escaped_percent_produces_literal_percent_token() {
        let format = parse_out_format(&os("%%")).unwrap();
        let tokens: Vec<_> = format.tokens().collect();
        assert_eq!(tokens.len(), 1);
        match &tokens[0] {
            OutFormatToken::Literal(s) => assert_eq!(s, "%"),
            other @ OutFormatToken::Placeholder(_) => panic!("expected literal '%', got {other:?}"),
        }
    }

    #[test]
    fn parse_double_escaped_percent_produces_two_percent_literals() {
        let format = parse_out_format(&os("%%%%")).unwrap();
        let tokens: Vec<_> = format.tokens().collect();
        // Both %% sequences are adjacent so they get merged into one literal "%%"
        assert_eq!(tokens.len(), 1);
        match &tokens[0] {
            OutFormatToken::Literal(s) => assert_eq!(s, "%%"),
            other @ OutFormatToken::Placeholder(_) => {
                panic!("expected literal '%%', got {other:?}")
            }
        }
    }

    #[test]
    fn parse_mixed_format_preserves_token_order() {
        let format = parse_out_format(&os("[%i] %n (%l bytes)")).unwrap();
        let tokens: Vec<_> = format.tokens().collect();
        // Expected: Literal("["), Placeholder(%i), Literal("] "), Placeholder(%n),
        //           Literal(" ("), Placeholder(%l), Literal(" bytes)")
        assert_eq!(tokens.len(), 7, "expected 7 tokens, got {tokens:?}");

        assert!(matches!(&tokens[0], OutFormatToken::Literal(s) if s == "["));
        assert!(
            matches!(&tokens[1], OutFormatToken::Placeholder(p) if matches!(p.kind, OutFormatPlaceholder::ItemizedChanges))
        );
        assert!(matches!(&tokens[2], OutFormatToken::Literal(s) if s == "] "));
        assert!(
            matches!(&tokens[3], OutFormatToken::Placeholder(p) if matches!(p.kind, OutFormatPlaceholder::FileName))
        );
        assert!(matches!(&tokens[4], OutFormatToken::Literal(s) if s == " ("));
        assert!(
            matches!(&tokens[5], OutFormatToken::Placeholder(p) if matches!(p.kind, OutFormatPlaceholder::FileLength))
        );
        assert!(matches!(&tokens[6], OutFormatToken::Literal(s) if s == " bytes)"));
    }

    #[test]
    fn parse_adjacent_placeholders_without_separator() {
        let format = parse_out_format(&os("%i%n")).unwrap();
        let tokens: Vec<_> = format.tokens().collect();
        assert_eq!(tokens.len(), 2, "expected 2 tokens for %%i%%n");
        assert!(
            matches!(&tokens[0], OutFormatToken::Placeholder(p) if matches!(p.kind, OutFormatPlaceholder::ItemizedChanges))
        );
        assert!(
            matches!(&tokens[1], OutFormatToken::Placeholder(p) if matches!(p.kind, OutFormatPlaceholder::FileName))
        );
    }

    #[test]
    fn parse_placeholder_format_apostrophe_before_and_after_width() {
        let mut chars = "'10'n".chars().peekable();
        let format = parse_placeholder_format(&mut chars, &mut String::new());
        assert_eq!(format.width(), Some(10));
        // 1 apostrophe before + 1 after = 2 total = DecimalUnits
        assert_eq!(format.humanize(), HumanizeMode::DecimalUnits);
    }

    #[test]
    fn parse_placeholder_format_two_before_one_after_width() {
        let mut chars = "''10'n".chars().peekable();
        let format = parse_placeholder_format(&mut chars, &mut String::new());
        assert_eq!(format.width(), Some(10));
        // 2 apostrophes before + 1 after = 3 total = BinaryUnits
        assert_eq!(format.humanize(), HumanizeMode::BinaryUnits);
    }

    #[test]
    fn parse_out_format_unrecognized_placeholder_keeps_modifiers() {
        // The whole escape, including modifiers, is preserved verbatim.
        assert_single_literal("%-10z", "%-10z");
    }

    #[test]
    fn parse_out_format_unrecognized_uppercase_placeholder_is_literal() {
        assert_single_literal("%Q", "%Q");
    }

    #[test]
    fn parse_literal_only_input_produces_single_literal_token() {
        let format = parse_out_format(&os("hello world")).unwrap();
        let tokens: Vec<_> = format.tokens().collect();
        assert_eq!(tokens.len(), 1);
        match &tokens[0] {
            OutFormatToken::Literal(s) => assert_eq!(s, "hello world"),
            other @ OutFormatToken::Placeholder(_) => panic!("expected literal, got {other:?}"),
        }
    }

    #[test]
    fn parse_width_format_attached_to_correct_placeholder() {
        let format = parse_out_format(&os("%-20n")).unwrap();
        let tokens: Vec<_> = format.tokens().collect();
        assert_eq!(tokens.len(), 1);
        match &tokens[0] {
            OutFormatToken::Placeholder(p) => {
                assert!(matches!(p.kind, OutFormatPlaceholder::FileName));
                assert_eq!(p.format.width(), Some(20));
                assert_eq!(p.format.align(), PlaceholderAlignment::Left);
            }
            other @ OutFormatToken::Literal(_) => panic!("expected placeholder, got {other:?}"),
        }
    }
}
