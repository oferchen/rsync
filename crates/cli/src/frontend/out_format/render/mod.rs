#![deny(unsafe_code)]

//! Rendering helpers for parsed `--out-format` specifications.

mod checksum;
mod format;
mod itemize;
mod placeholder;
#[cfg(test)]
mod tests;

use std::io::{self, Write};

use core::client::{ClientEntryKind, ClientEntryMetadata, ClientEvent, ClientEventKind};
use logging::{InfoFlag, info_gte};

use crate::frontend::escape::escape_name;

use super::tokens::{OutFormat, OutFormatContext, OutFormatToken};

use format::apply_placeholder_format;
use placeholder::render_placeholder_value;

impl OutFormat {
    /// Renders an event according to the parsed `--out-format` tokens.
    pub(crate) fn render<W: Write + ?Sized>(
        &self,
        event: &ClientEvent,
        context: &OutFormatContext,
        writer: &mut W,
    ) -> io::Result<()> {
        // The buffer is raw bytes, not a String: `%n`/`%f`/`%L` render filename
        // bytes verbatim (see `escape_path`), so a lone invalid-UTF-8 byte under
        // `--8-bit-output` must reach the writer unmodified. Interpolating
        // through a String would replace it with U+FFFD.
        let mut buffer: Vec<u8> = Vec::new();
        for token in self.tokens() {
            match token {
                OutFormatToken::Literal(text) => buffer.extend_from_slice(text.as_bytes()),
                OutFormatToken::Placeholder(spec) => {
                    if let Some(rendered) = render_placeholder_value(event, context, spec) {
                        let formatted = apply_placeholder_format(rendered, &spec.format);
                        buffer.extend_from_slice(&formatted);
                    }
                }
            }
        }

        if buffer.last() == Some(&b'\n') {
            writer.write_all(&buffer)
        } else {
            writer.write_all(&buffer)?;
            writer.write_all(b"\n")
        }
    }
}

/// Returns `true` when the event should be suppressed from `--out-format` output.
///
/// Mirrors the upstream emit gate in `generator.c:671-672`: when `iflags == 0`
/// (no significant attribute changes and the file was not transferred), the
/// itemize line is suppressed UNLESS `INFO_GTE(NAME, 2)` is in effect (`-vv`
/// or `--info=name2`). In the local-copy path the unchanged case corresponds
/// to `MetadataReused` events whose `change_set` reports no changes and that
/// were not newly created.
///
/// upstream: generator.c:671-672 - emit when `iflags & (SIGNIFICANT_ITEM_FLAGS
/// | ITEM_REPORT_XATTR) || INFO_GTE(NAME, 2) || stdout_format_has_i > 1
/// || (xname && *xname)`.
fn should_suppress_event(
    event: &ClientEvent,
    context: &OutFormatContext,
    format_itemizes: bool,
) -> bool {
    if event.itemize_override().is_some() {
        // A remote transfer supplies a row only when the sender's own emit gate
        // fired (generator.c:671-672 on the remote side), and it has no local
        // `change_set` to re-derive the gate from - so never re-suppress it.
        return false;
    }
    if context.emit_unchanged() || context.itemize_repeated() {
        // upstream: generator.c:671-672 - two separate arms force the itemize
        // line for unchanged entries: `INFO_GTE(NAME, 2)` (`-vv`, threaded as
        // `emit_unchanged`) and `stdout_format_has_i > 1` (`-ii`, threaded as
        // `itemize_repeated`). Either one surfaces dirs, files, and symlinks
        // that match the source exactly as all-dot rows.
        return false;
    }
    if matches!(event.kind(), ClientEventKind::MetadataReused)
        && !event.was_created()
        && !event.change_set().has_any_change()
    {
        return true;
    }

    // upstream: log.c:1155-1170 `maybe_log_item()` - `see_item` is gated on
    // `itemizing`, so a format without `%i` reports only entries that actually
    // moved data. An attribute-only change (a chmod against an otherwise
    // up-to-date file) is announced solely when the format itemizes.
    //
    // Measured against rsync 3.5.0 on a chmod-only second run:
    //   --out-format='%n'      -> silent      (oc printed `a`)
    //   --out-format='%%i %n'  -> silent      (oc printed `%i a`)
    //   --out-format='%i %n'   -> `.f...p..... a`  (oc already matched)
    // The new-file and content-change rows print under every one of those
    // formats, which is why this narrows to `MetadataReused` rather than
    // gating the whole emit on `format_itemizes`.
    //
    // Placed below the `-vv` / `-ii` arms above so their existing
    // force-emission precedence is unchanged.
    //
    // upstream: log.c:1165-1166 `maybe_log_item()` - the client-side emit gate is
    // `see_item || local_change || *buf || (S_ISDIR(file->mode) && significant_flags)`.
    // `see_item` needs `itemizing`, so a non-`%i` format drops attribute-only
    // FILE changes (the chmod case above), but the `S_ISDIR && significant_flags`
    // clause logs a directory that carries any significant change regardless of
    // the format. A pre-existing destination root or subdirectory whose mtime
    // (or perms/owner/...) drifts from the source is exactly such a dir, so it
    // must render under `--out-format` even without `%i`. Its unchanged twin was
    // already dropped by the `!has_any_change()` arm above.
    let is_changed_directory = event.change_set().has_any_change()
        && event
            .metadata()
            .map(ClientEntryMetadata::kind)
            .is_some_and(|kind| matches!(kind, ClientEntryKind::Directory));
    if !format_itemizes
        && matches!(event.kind(), ClientEventKind::MetadataReused)
        && !event.was_created()
        && !is_changed_directory
    {
        return true;
    }

    // upstream: generator.c:671-672 + rsync.h:270 - a `--copy-dest`
    // reconstruction that exactly matches the basis is itemized with only
    // ITEM_LOCAL_CHANGE, which is excluded from `SIGNIFICANT_ITEM_FLAGS`. At
    // plain `-i` (NAME < 2, no `-ii`) the emit gate therefore drops the row.
    // A directory, symlink, fifo, device, or regular-file copy reconstructed
    // from the basis with no attribute drift and no creation is suppressed;
    // only the `-vv` path (`emit_unchanged`, handled above) surfaces it. The
    // symlink's own `-> target` is the `%L` field, not an xname, so it does NOT
    // force emission - only a hardlink alias's `=> leader` xname does, which the
    // dedicated HardLink rule below preserves.
    if matches!(
        event.kind(),
        ClientEventKind::ReferenceCopied
            | ClientEventKind::DirectoryCreated
            | ClientEventKind::SymlinkCopied
            | ClientEventKind::FifoCopied
            | ClientEventKind::DeviceCopied
    ) && !event.was_created()
        && !event.change_set().has_any_change()
    {
        return true;
    }

    // upstream: generator.c:1612-1618 try_dests_non() - a `--link-dest` symlink hard-linked
    // from the basis (`hL`) carries only ITEM_LOCAL_CHANGE and no `=> leader`
    // xname, so it is suppressed at plain `-i`. Its `-> target` is the `%L`
    // field, not an xname, so it does not force emission.
    if matches!(event.kind(), ClientEventKind::HardLink)
        && !event.was_created()
        && !event.change_set().has_any_change()
        && event
            .metadata()
            .map(ClientEntryMetadata::kind)
            .is_some_and(|kind| matches!(kind, ClientEntryKind::Symlink))
    {
        return true;
    }

    // upstream: hlink.c:224-252 + generator.c:671-672 - a hardlink alias is
    // itemized via `itemize(..., ITEM_LOCAL_CHANGE | ITEM_XNAME_FOLLOWS, 0,
    // xname)`. The generator writes the row only when a significant attribute
    // flag is set, `INFO_GTE(NAME, 2)` (handled above via `emit_unchanged`),
    // `-ii`, or the alias was freshly atomic_create'd with a non-empty xname.
    // Two blank cases are suppressed at plain `-i`:
    //   1. An alias with no attribute change and no `=> leader` trailer (empty
    //      xname) - a fresh `--link-dest`/basis hardlink.
    //   2. An already-shared-inode cluster alias (`is_hardlink_uptodate`): even
    //      though it carries a `=> leader` trailer for the `-vv` view, upstream
    //      itemizes it with an EMPTY xname (hlink.c:232-235), so the plain-`-i`
    //      gate drops it.
    // A hard-linked symlink's `-> target` is handled by the earlier Symlink rule.
    if !matches!(event.kind(), ClientEventKind::HardLink)
        || event.was_created()
        || event.change_set().has_any_change()
    {
        return false;
    }
    event.is_hardlink_uptodate()
        || event
            .metadata()
            .and_then(ClientEntryMetadata::symlink_target)
            .is_none()
}

/// Emits each event using the supplied `--out-format` specification.
pub(crate) fn emit_out_format<W: Write + ?Sized>(
    events: &[ClientEvent],
    format: &OutFormat,
    context: &OutFormatContext,
    writer: &mut W,
) -> io::Result<()> {
    for event in events {
        // upstream: generator.c:2579-2582 - a file skipped by `--update`
        // because the destination is newer never reaches the itemize call.
        // The generator emits `"%s is newer"` only at INFO_GTE(SKIP, 1) and
        // then `goto cleanup`, so the itemized row is suppressed regardless
        // of `-i`/`-ii`.
        if matches!(event.kind(), ClientEventKind::SkippedNewerDestination) {
            if info_gte(InfoFlag::Skip, 1) {
                writer.write_all(&escape_name(event.relative_path(), context.escape))?;
                writer.write_all(b" is newer\n")?;
            }
            continue;
        }
        // upstream: generator.c:2562-2577 - a file skipped by `--max-size` /
        // `--min-size` never reaches the itemize call. The generator emits the
        // notice only at INFO_GTE(SKIP, 1) and then `goto cleanup`, so the
        // itemized row is suppressed regardless of `-i`/`-ii`.
        if let Some(suffix) = match event.kind() {
            ClientEventKind::SkippedOverMaxSize => Some(&b" is over max-size\n"[..]),
            ClientEventKind::SkippedUnderMinSize => Some(&b" is under min-size\n"[..]),
            _ => None,
        } {
            if info_gte(InfoFlag::Skip, 1) {
                writer.write_all(&escape_name(event.relative_path(), context.escape))?;
                writer.write_all(suffix)?;
            }
            continue;
        }
        // upstream: generator.c:2553-2559 - a non-regular entry the receiver
        // cannot create gets only the `skipping non-regular file` notice and
        // `goto cleanup`, never an itemized row.
        if matches!(event.kind(), ClientEventKind::SkippedNonRegular) {
            continue;
        }
        if should_suppress_event(event, context, format.itemizes()) {
            continue;
        }
        format.render(event, context, writer)?;
    }
    Ok(())
}
