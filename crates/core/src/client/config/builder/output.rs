use super::ClientConfigBuilder;

impl ClientConfigBuilder {
    /// Sets the verbosity level requested by the caller.
    #[must_use]
    #[doc(alias = "--verbose")]
    #[doc(alias = "-v")]
    pub const fn verbosity(mut self, verbosity: u8) -> Self {
        self.verbosity = verbosity;
        self
    }

    /// Enables or disables progress reporting for the transfer.
    #[must_use]
    #[doc(alias = "--progress")]
    #[doc(alias = "--no-progress")]
    pub const fn progress(mut self, progress: bool) -> Self {
        self.progress = progress;
        self
    }

    /// Enables or disables statistics reporting for the transfer.
    #[must_use]
    #[doc(alias = "--stats")]
    pub const fn stats(mut self, stats: bool) -> Self {
        self.stats = stats;
        self
    }

    /// Requests the local wire-model `sent`/`received` totals.
    ///
    /// Set it when the run prints its totals (`--stats`, `-v` or a log file);
    /// a local copy then reports what upstream's two forked halves would have
    /// exchanged instead of the literal data alone.
    #[must_use]
    pub const fn wire_totals(mut self, totals: Option<engine::local_copy::WireTotals>) -> Self {
        self.wire_totals = totals;
        self
    }

    /// Enables or disables human-readable output formatting.
    #[must_use]
    #[doc(alias = "--human-readable")]
    pub const fn human_readable(mut self, enabled: bool) -> Self {
        self.human_readable = enabled;
        self
    }

    /// Enables or disables itemize-changes output.
    ///
    /// When true, per-file change summaries are emitted. For remote transfers,
    /// this flag is forwarded to the server via the `.i` info flag.
    #[must_use]
    #[doc(alias = "--itemize-changes")]
    #[doc(alias = "-i")]
    pub const fn itemize_changes(mut self, enabled: bool) -> Self {
        self.itemize_changes = enabled;
        self
    }

    /// When true, itemize rows are emitted for unchanged entries too.
    ///
    /// Set when `-i` was given at least twice (`stdout_format_has_i > 1`) or
    /// `--info=name2` raised the NAME level. Mirrors upstream's `itemize()`
    /// emit gate at generator.c:588-589.
    #[must_use]
    #[doc(alias = "-ii")]
    pub const fn itemize_unchanged(mut self, enabled: bool) -> Self {
        self.itemize_unchanged = enabled;
        self
    }

    /// Records that the resolved out-format string carries the `%i` (itemize)
    /// directive, so the remote is told via `--log-format=%i`. This mirrors
    /// upstream's `stdout_format_has_i`, which is derived from the resolved
    /// format string rather than the `-i` flag: an explicit `--out-format` that
    /// lacks `%i` clears it even under `-i`, while `-i` alone installs the
    /// default `"%i %n%L"` format whose `%i` is forwarded.
    ///
    /// upstream: options.c:2551-2563 (`stdout_format_has_i`), 2948-2951 (emit
    /// `--log-format=%i`).
    #[must_use]
    #[doc(alias = "--out-format")]
    #[doc(alias = "--log-format")]
    pub const fn out_format_forwards_i(mut self, enabled: bool) -> Self {
        self.out_format_forwards_i = enabled;
        self
    }

    /// Records that a custom `--out-format` template is active, so a remote
    /// transfer collects per-file events for the client's out-format renderer
    /// rather than printing the server's default preformatted line.
    #[must_use]
    #[doc(alias = "--out-format")]
    pub const fn render_out_format_locally(mut self, enabled: bool) -> Self {
        self.render_out_format_locally = enabled;
        self
    }

    /// Records that the explicit `--out-format` / `--log-format` string contains
    /// the `%o` (operation) directive without `%i`, so the remote is told via
    /// `--log-format=%o`.
    ///
    /// upstream: options.c:2581-2582, 2952-2953.
    #[must_use]
    #[doc(alias = "--out-format")]
    #[doc(alias = "--log-format")]
    pub const fn out_format_has_operation(mut self, enabled: bool) -> Self {
        self.out_format_has_operation = enabled;
        self
    }

    /// Records that an explicit `--out-format` / `--log-format` string was given
    /// that contains neither `%i` nor `%o`, so a non-verbose client forwards the
    /// placeholder `--log-format=X`.
    ///
    /// upstream: options.c:3019-3020.
    #[must_use]
    #[doc(alias = "--out-format")]
    #[doc(alias = "--log-format")]
    pub const fn out_format_placeholder(mut self, enabled: bool) -> Self {
        self.out_format_placeholder = enabled;
        self
    }

    /// Suppresses daemon MOTD (message of the day) output.
    #[must_use]
    #[doc(alias = "--no-motd")]
    pub const fn no_motd(mut self, no_motd: bool) -> Self {
        self.no_motd = no_motd;
        self
    }

    /// Sets a pre-loaded password override for daemon authentication.
    ///
    /// When `Some`, this password takes precedence over the `RSYNC_PASSWORD`
    /// environment variable during the daemon handshake. Typically populated
    /// from `--password-command` or `--password-file`.
    #[must_use]
    pub fn password_override(mut self, password: Option<Vec<u8>>) -> Self {
        self.password_override = password;
        self
    }
}
