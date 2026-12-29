#![deny(unsafe_code)]

//! Token definitions backing `--out-format` parsing and rendering.

use core::client::StrongChecksumAlgorithm;

use crate::frontend::escape::EscapeStyle;

/// Maximum width accepted for placeholder formatting.
pub(super) const MAX_PLACEHOLDER_WIDTH: usize = 4096;

/// Parsed representation of an `--out-format` specification.
#[derive(Clone, Debug)]
pub(crate) struct OutFormat {
    tokens: Vec<OutFormatToken>,
}

impl OutFormat {
    /// Constructs a new [`OutFormat`] from parsed tokens.
    pub(super) const fn new(tokens: Vec<OutFormatToken>) -> Self {
        Self { tokens }
    }

    /// Returns an iterator over the parsed tokens.
    pub(super) fn tokens(&self) -> impl Iterator<Item = &OutFormatToken> {
        self.tokens.iter()
    }

    /// Returns `true` when the format renders the itemized-changes string.
    ///
    /// upstream: options.c:2970-2971 - `stdout_format_has_i` is derived from the
    /// resolved format string, and it is what puts the client into itemizing
    /// mode. Read it from the parsed tokens rather than re-scanning the raw
    /// text so the emit gate and the renderer cannot disagree about whether a
    /// given `%i` is a real directive or the literal produced by `%%i`.
    pub(super) fn itemizes(&self) -> bool {
        self.tokens().any(|token| {
            matches!(
                token,
                OutFormatToken::Placeholder(placeholder)
                    if matches!(placeholder.kind, OutFormatPlaceholder::ItemizedChanges)
            )
        })
    }

    /// Returns `true` when upstream logs each entry before transferring it.
    ///
    /// upstream: options.c:2972-2975 - `log_before_transfer` holds unless the
    /// format asks for a value only known afterwards: `%b`, `%c` or `%C`.
    pub(crate) fn logs_before_transfer(&self) -> bool {
        !self.tokens().any(|token| {
            matches!(
                token,
                OutFormatToken::Placeholder(placeholder)
                    if matches!(
                        placeholder.kind,
                        OutFormatPlaceholder::BytesTransferred
                            | OutFormatPlaceholder::ChecksumBytes
                            | OutFormatPlaceholder::FullChecksum
                    )
            )
        })
    }

    /// Returns `true` when no tokens were parsed from the format string.
    #[cfg(test)]
    pub(crate) const fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }
}

/// A single element of a parsed `--out-format` specification.
#[derive(Clone, Debug)]
pub(super) enum OutFormatToken {
    /// Literal text copied to the output verbatim.
    Literal(String),
    /// A `%`-placeholder resolved at render time.
    Placeholder(PlaceholderToken),
}

/// Parsed placeholder together with formatting metadata.
#[derive(Clone, Copy, Debug)]
pub(super) struct PlaceholderToken {
    /// Kind of placeholder rendered by the format specification.
    pub(super) kind: OutFormatPlaceholder,
    /// Formatting controls applied to the rendered value.
    pub(super) format: PlaceholderFormat,
}

impl PlaceholderToken {
    /// Creates a new [`PlaceholderToken`] from the supplied components.
    pub(super) const fn new(kind: OutFormatPlaceholder, format: PlaceholderFormat) -> Self {
        Self { kind, format }
    }
}

/// Placeholder kinds supported by `--out-format`.
#[derive(Clone, Copy, Debug)]
pub(super) enum OutFormatPlaceholder {
    /// `%n`: the file name, with a trailing `/` for a directory.
    FileName,
    /// `%f`: the full path, leading `/` stripped.
    FullPath,
    /// `%i`: the itemized-changes string.
    ItemizedChanges,
    /// `%l`: the file length in bytes.
    FileLength,
    /// `%b`: bytes transferred for this file.
    BytesTransferred,
    /// `%c`: the opposite-direction byte count for this file.
    ChecksumBytes,
    /// `%o`: the operation word (`send`, `recv` or `del.`).
    Operation,
    /// `%M`: the modification time, with spaces replaced by `-`.
    ModifyTime,
    /// `%B`: the permission bits as an `ls -l` style string.
    PermissionString,
    /// `%t`: the current date and time.
    CurrentTime,
    /// `%L`: ` -> target` for a symlink or ` => leader` for a hard link.
    SymlinkTarget,
    /// `%U`: the numeric owner uid.
    OwnerUid,
    /// `%G`: the numeric group gid, or `DEFAULT`.
    OwnerGid,
    /// `%p`: the process id.
    ProcessId,
    /// `%h`: the remote host name (daemon only).
    RemoteHost,
    /// `%a`: the remote address (daemon only).
    RemoteAddress,
    /// `%m`: the module name (daemon only).
    ModuleName,
    /// `%P`: the module path (daemon only).
    ModulePath,
    /// `%C`: the whole-file checksum as hex.
    FullChecksum,
}

/// Formatting controls associated with a placeholder.
#[derive(Clone, Copy, Debug)]
pub(super) struct PlaceholderFormat {
    width: Option<usize>,
    align: PlaceholderAlignment,
    humanize: HumanizeMode,
}

impl PlaceholderFormat {
    /// Constructs a [`PlaceholderFormat`] from its individual components.
    pub(super) const fn new(
        width: Option<usize>,
        align: PlaceholderAlignment,
        humanize: HumanizeMode,
    ) -> Self {
        Self {
            width,
            align,
            humanize,
        }
    }

    /// Returns the configured width, when provided.
    pub(super) const fn width(&self) -> Option<usize> {
        self.width
    }

    /// Reports whether the rendered value should be left-aligned.
    #[must_use]
    pub(super) const fn align(&self) -> PlaceholderAlignment {
        self.align
    }

    /// Returns the humanisation strategy associated with the placeholder.
    #[must_use]
    pub(super) const fn humanize(&self) -> HumanizeMode {
        self.humanize
    }
}

/// Alignment applied to width-constrained placeholders.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum PlaceholderAlignment {
    /// Right-align the rendered value (default).
    #[default]
    Right,
    /// Left-align the rendered value.
    Left,
}

/// Human-readable formatting applied to numeric placeholders.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum HumanizeMode {
    /// Render the value without any additional formatting.
    #[default]
    None,
    /// Insert locale-style thousands separators.
    Separator,
    /// Render the value using decimal (base-1000) units.
    DecimalUnits,
    /// Render the value using binary (base-1024) units.
    BinaryUnits,
}

/// Context values used when rendering `--out-format` placeholders.
#[derive(Clone, Debug, Default)]
pub(crate) struct OutFormatContext {
    /// Remote host name rendered by `%h`.
    pub(super) remote_host: Option<String>,
    /// Remote address rendered by `%a`.
    pub(super) remote_address: Option<String>,
    /// Module name rendered by `%m`.
    pub(super) module_name: Option<String>,
    /// Module path rendered by `%P`.
    pub(super) module_path: Option<String>,
    /// Whether the local side is the sender (push transfer).
    ///
    /// Controls the direction indicator in itemized output:
    /// `<` for sender (push), `>` for receiver (pull).
    /// (upstream: log.c:1019-1022 - `<` when `!local_server && *op == 's'`)
    pub(super) is_sender: bool,
    /// Whether the transfer is a pull (at least one remote source).
    ///
    /// Drives the `%o` operation word: upstream's `op` is `recv` on the
    /// receiving client (a pull) and `send` otherwise (a push or a local copy),
    /// which is a different split than the `<`/`>` itemize arrow above - a local
    /// copy renders `>` yet reports `send`.
    pub(super) is_pull: bool,
    /// Whether `-o`/`--owner` is active (upstream `uid_ndx`). `%U` renders the
    /// numeric uid only when set, and `0` otherwise (log.c:880-885).
    pub(super) preserve_owner: bool,
    /// Whether `-g`/`--group` is active (upstream `gid_ndx`). `%G` renders the
    /// numeric gid only when set, and the literal `DEFAULT` otherwise
    /// (log.c:886-895).
    pub(super) preserve_group: bool,
    /// Whether `INFO_GTE(NAME, 2)` is in effect (i.e. `-vv` or
    /// `--info=name2`).
    ///
    /// Upstream `generator.c:671` keeps emitting itemize lines for
    /// entries whose `iflags == 0` when this is set, so unchanged dirs,
    /// files, and symlinks still surface as all-dot rows. The render path
    /// uses this to bypass the empty-change-set suppression that mirrors
    /// the default upstream gate.
    pub(super) emit_unchanged: bool,
    /// Whether `-ii` (the `-i` flag repeated) is in effect, i.e. upstream
    /// `stdout_format_has_i > 1`.
    ///
    /// Upstream `generator.c:672` ORs `stdout_format_has_i > 1` into the
    /// itemize emit gate as a term separate from `INFO_GTE(NAME, 2)`. Two
    /// `-i` flags therefore surface unchanged (`iflags == 0`) entries as
    /// all-dot rows even without `-vv`. The render path uses this to bypass
    /// the empty-change-set suppression independently of `emit_unchanged`.
    pub(super) itemize_repeated: bool,
    /// Which `filtered_fwrite` escape rule this render pass writes under -
    /// the terminal pair (honouring `--8-bit-output`) or the log-file pair.
    /// See `crate::frontend::escape::EscapeStyle`.
    pub(super) escape: EscapeStyle,
    /// `--links` / `-l` (also set by `-a`): whether symbolic links are
    /// preserved.
    ///
    /// Controls whether `--list-only` output appends ` -> <target>` to a
    /// symlink row. Upstream `generator.c:1661` `list_file_entry()` only sets the arrow when
    /// `preserve_links && S_ISLNK(f->mode)`; without `-l` the symlink is
    /// still listed (with its target-length size) but no target string.
    pub(super) preserve_links: bool,
    /// Negotiated strong-checksum algorithm applied to the `%C` placeholder.
    ///
    /// Upstream `log.c:997-1011` renders `%C` from the negotiated checksum
    /// (`file_sum_nni` under `--checksum`, otherwise `xfer_sum_nni`). `None`
    /// means the default negotiated algorithm (auto, i.e. xxh128 for a modern
    /// protocol-31+ transfer - `compat.c:negotiate_the_strings()`).
    pub(super) full_checksum_algorithm: Option<StrongChecksumAlgorithm>,
    /// `--checksum` / `-c` (upstream `always_checksum`).
    ///
    /// Upstream `log.c:1000-1001` renders `%C` from the file-list checksum
    /// (`F_SUM`) for every regular file when this is set; otherwise `%C` is
    /// only populated for a transferred file (`ITEM_TRANSFER`).
    pub(super) always_checksum: bool,
    /// `--dry-run` / `-n` (upstream `!do_xfers`).
    ///
    /// Upstream `sender.c:698-699` logs a dry-run item straight after
    /// `remember_initial_stats()`, so `%b` and `%c` are both 0.
    pub(super) dry_run: bool,
}

impl OutFormatContext {
    /// Builds a context with the supplied sender flag, leaving other fields default.
    ///
    /// Used by the transfer driver to thread the sender role from the parsed
    /// `ClientConfig` through to the itemize renderer so the direction arrow
    /// matches upstream `log.c:1019-1022`.
    #[must_use]
    pub(crate) fn with_is_sender(is_sender: bool) -> Self {
        Self {
            is_sender,
            ..Self::default()
        }
    }

    /// Records whether the transfer is a pull, so `%o` reports `recv` (pull) or
    /// `send` (push / local copy), matching upstream `log.c`'s `op`.
    #[must_use]
    pub(crate) fn with_is_pull(mut self, is_pull: bool) -> Self {
        self.is_pull = is_pull;
        self
    }

    /// Records `-o`/`-g` (upstream `uid_ndx`/`gid_ndx`) so `%U`/`%G` render the
    /// numeric id only when the id is being preserved, matching upstream `log.c`.
    #[must_use]
    pub(crate) fn with_id_preservation(
        mut self,
        preserve_owner: bool,
        preserve_group: bool,
    ) -> Self {
        self.preserve_owner = preserve_owner;
        self.preserve_group = preserve_group;
        self
    }

    /// Sets the `INFO_GTE(NAME, 2)` flag (`-vv` / `--info=name2`).
    ///
    /// Upstream `generator.c:671` ORs `INFO_GTE(NAME, 2)` into the
    /// itemize emit gate; mirroring that semantic locally requires the
    /// renderer to skip the "no change set, no creation" suppression so
    /// unchanged entries still print as all-dot rows.
    #[must_use]
    pub(crate) fn with_emit_unchanged(mut self, emit_unchanged: bool) -> Self {
        self.emit_unchanged = emit_unchanged;
        self
    }

    /// Returns whether the renderer should bypass empty-change-set
    /// suppression to mirror upstream `INFO_GTE(NAME, 2)` semantics.
    #[must_use]
    pub(crate) const fn emit_unchanged(&self) -> bool {
        self.emit_unchanged
    }

    /// Sets the `-ii` flag (`stdout_format_has_i > 1`).
    ///
    /// Upstream `generator.c:672` ORs `stdout_format_has_i > 1` into the
    /// itemize emit gate; mirroring it locally makes the renderer skip the
    /// "no change set, no creation" suppression for `-ii` even without `-vv`.
    #[must_use]
    pub(crate) fn with_itemize_repeated(mut self, itemize_repeated: bool) -> Self {
        self.itemize_repeated = itemize_repeated;
        self
    }

    /// Returns whether the renderer should bypass empty-change-set
    /// suppression to mirror upstream `stdout_format_has_i > 1` (`-ii`).
    #[must_use]
    pub(crate) const fn itemize_repeated(&self) -> bool {
        self.itemize_repeated
    }

    /// Sets the sink's `filtered_fwrite` escape rule for the out-format
    /// renderer (upstream: log.c:202 for the log file, log.c:691 for stdout).
    #[must_use]
    pub(crate) fn with_escape_style(mut self, escape: EscapeStyle) -> Self {
        self.escape = escape;
        self
    }

    /// Sets the `--links` / `-l` (preserve-symlinks) flag.
    ///
    /// upstream: generator.c:1661 - the ` -> <target>` arrow in `--list-only`
    /// output is gated on `preserve_links`.
    #[must_use]
    pub(crate) fn with_preserve_links(mut self, preserve_links: bool) -> Self {
        self.preserve_links = preserve_links;
        self
    }

    /// Returns whether symbolic links are preserved (`-l` / `-a`), which the
    /// `--list-only` renderer uses to decide whether to append the symlink
    /// target arrow.
    #[must_use]
    pub(crate) const fn preserve_links(&self) -> bool {
        self.preserve_links
    }

    /// Sets the negotiated `%C` checksum algorithm and the `--checksum` flag.
    ///
    /// upstream: log.c:997-1011 - `%C` renders the negotiated file/transfer
    /// checksum, not a hardcoded MD5. The algorithm selects the digest length
    /// and byte order (`util2.c:sum_as_hex`), and `always_checksum` decides
    /// whether an untransferred regular file still shows its file-list sum.
    #[must_use]
    pub(crate) fn with_full_checksum(
        mut self,
        algorithm: StrongChecksumAlgorithm,
        always_checksum: bool,
    ) -> Self {
        self.full_checksum_algorithm = Some(algorithm);
        self.always_checksum = always_checksum;
        self
    }

    /// Returns the negotiated `%C` checksum algorithm, resolving the default to
    /// [`Auto`](StrongChecksumAlgorithm::Auto) (xxh128 for a modern transfer).
    #[must_use]
    pub(super) const fn full_checksum_algorithm(&self) -> StrongChecksumAlgorithm {
        match self.full_checksum_algorithm {
            Some(algorithm) => algorithm,
            None => StrongChecksumAlgorithm::Auto,
        }
    }

    /// Records `--dry-run`, under which `%b` and `%c` render 0.
    #[must_use]
    pub(crate) fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    /// Returns whether `--dry-run` is in effect.
    #[must_use]
    pub(super) const fn dry_run(&self) -> bool {
        self.dry_run
    }

    /// Returns whether `--checksum` (`always_checksum`) is in effect.
    #[must_use]
    pub(super) const fn always_checksum(&self) -> bool {
        self.always_checksum
    }
}

#[cfg(test)]
#[allow(clippy::assertions_on_constants)]
mod tests {
    use super::*;

    #[test]
    fn out_format_new_empty() {
        let format = OutFormat::new(vec![]);
        assert!(format.is_empty());
    }

    #[test]
    fn out_format_new_with_tokens() {
        let tokens = vec![OutFormatToken::Literal("hello".to_owned())];
        let format = OutFormat::new(tokens);
        assert!(!format.is_empty());
    }

    #[test]
    fn out_format_tokens_iterator() {
        let tokens = vec![
            OutFormatToken::Literal("a".to_owned()),
            OutFormatToken::Literal("b".to_owned()),
        ];
        let format = OutFormat::new(tokens);
        let count = format.tokens().count();
        assert_eq!(count, 2);
    }

    #[test]
    fn placeholder_format_new_defaults() {
        let format = PlaceholderFormat::new(None, PlaceholderAlignment::Right, HumanizeMode::None);
        assert_eq!(format.width(), None);
        assert_eq!(format.align(), PlaceholderAlignment::Right);
        assert_eq!(format.humanize(), HumanizeMode::None);
    }

    #[test]
    fn placeholder_format_with_width() {
        let format = PlaceholderFormat::new(
            Some(20),
            PlaceholderAlignment::Left,
            HumanizeMode::Separator,
        );
        assert_eq!(format.width(), Some(20));
        assert_eq!(format.align(), PlaceholderAlignment::Left);
        assert_eq!(format.humanize(), HumanizeMode::Separator);
    }

    #[test]
    fn placeholder_format_decimal_units() {
        let format = PlaceholderFormat::new(
            Some(10),
            PlaceholderAlignment::Right,
            HumanizeMode::DecimalUnits,
        );
        assert_eq!(format.humanize(), HumanizeMode::DecimalUnits);
    }

    #[test]
    fn placeholder_format_binary_units() {
        let format =
            PlaceholderFormat::new(None, PlaceholderAlignment::Right, HumanizeMode::BinaryUnits);
        assert_eq!(format.humanize(), HumanizeMode::BinaryUnits);
    }

    #[test]
    fn placeholder_alignment_default() {
        let align: PlaceholderAlignment = Default::default();
        assert_eq!(align, PlaceholderAlignment::Right);
    }

    #[test]
    fn humanize_mode_default() {
        let mode: HumanizeMode = Default::default();
        assert_eq!(mode, HumanizeMode::None);
    }

    #[test]
    fn placeholder_token_new() {
        let token = PlaceholderToken::new(
            OutFormatPlaceholder::FileName,
            PlaceholderFormat::new(None, PlaceholderAlignment::Right, HumanizeMode::None),
        );
        let _ = token.kind;
        let _ = token.format;
    }

    #[test]
    fn out_format_token_literal() {
        let token = OutFormatToken::Literal("test".to_owned());
        if let OutFormatToken::Literal(s) = token {
            assert_eq!(s, "test");
        } else {
            panic!("Expected Literal variant");
        }
    }

    #[test]
    fn out_format_token_placeholder() {
        let inner = PlaceholderToken::new(
            OutFormatPlaceholder::FileLength,
            PlaceholderFormat::new(
                Some(15),
                PlaceholderAlignment::Left,
                HumanizeMode::Separator,
            ),
        );
        let token = OutFormatToken::Placeholder(inner);
        if let OutFormatToken::Placeholder(p) = token {
            assert_eq!(p.format.width(), Some(15));
        } else {
            panic!("Expected Placeholder variant");
        }
    }

    #[test]
    fn out_format_context_default() {
        let ctx: OutFormatContext = Default::default();
        assert!(ctx.remote_host.is_none());
        assert!(ctx.remote_address.is_none());
        assert!(ctx.module_name.is_none());
        assert!(ctx.module_path.is_none());
    }

    #[test]
    fn out_format_context_with_values() {
        let ctx = OutFormatContext {
            remote_host: Some("server.example.com".to_owned()),
            remote_address: Some("192.168.1.1".to_owned()),
            module_name: Some("backup".to_owned()),
            module_path: Some("/var/backup".to_owned()),
            is_sender: false,
            is_pull: false,
            preserve_owner: false,
            preserve_group: false,
            emit_unchanged: false,
            itemize_repeated: false,
            escape: EscapeStyle::default(),
            preserve_links: false,
            full_checksum_algorithm: None,
            always_checksum: false,
            dry_run: false,
        };
        assert_eq!(ctx.remote_host.as_deref(), Some("server.example.com"));
        assert_eq!(ctx.remote_address.as_deref(), Some("192.168.1.1"));
        assert_eq!(ctx.module_name.as_deref(), Some("backup"));
        assert_eq!(ctx.module_path.as_deref(), Some("/var/backup"));
    }

    #[test]
    fn out_format_clone() {
        let format = OutFormat::new(vec![OutFormatToken::Literal("x".to_owned())]);
        let cloned = format;
        assert!(!cloned.is_empty());
    }

    #[test]
    fn placeholder_format_clone() {
        let format =
            PlaceholderFormat::new(Some(5), PlaceholderAlignment::Left, HumanizeMode::Separator);
        let cloned = format;
        assert_eq!(cloned.width(), Some(5));
    }

    #[test]
    fn placeholder_alignment_eq() {
        assert_eq!(PlaceholderAlignment::Left, PlaceholderAlignment::Left);
        assert_eq!(PlaceholderAlignment::Right, PlaceholderAlignment::Right);
        assert_ne!(PlaceholderAlignment::Left, PlaceholderAlignment::Right);
    }

    #[test]
    fn humanize_mode_eq() {
        assert_eq!(HumanizeMode::None, HumanizeMode::None);
        assert_eq!(HumanizeMode::Separator, HumanizeMode::Separator);
        assert_eq!(HumanizeMode::DecimalUnits, HumanizeMode::DecimalUnits);
        assert_eq!(HumanizeMode::BinaryUnits, HumanizeMode::BinaryUnits);
        assert_ne!(HumanizeMode::None, HumanizeMode::Separator);
    }

    #[test]
    fn max_placeholder_width_constant() {
        assert!(MAX_PLACEHOLDER_WIDTH > 0);
        assert!(MAX_PLACEHOLDER_WIDTH >= 4096);
    }
}
