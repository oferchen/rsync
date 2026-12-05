use super::{
    ClientConfig, CompressRequest, CompressionAlgorithm, CompressionLevel, CompressionSetting,
    SkipCompressList,
};
use crate::client::config::compress_request::level_value;
use std::num::{NonZeroU8, NonZeroU32, NonZeroUsize};

impl ClientConfig {
    /// Reports whether compression was requested for transfers.
    #[must_use]
    #[doc(alias = "--compress")]
    #[doc(alias = "-z")]
    pub const fn compress(&self) -> bool {
        self.compress
    }

    /// Returns the configured compression level override, if any.
    #[doc(alias = "--compress-level")]
    pub const fn compression_level(&self) -> Option<CompressionLevel> {
        self.compression_level
    }

    /// Returns the compression algorithm requested by the caller.
    #[must_use]
    #[doc(alias = "--compress-choice")]
    pub const fn compression_algorithm(&self) -> CompressionAlgorithm {
        self.compression_algorithm
    }

    /// Returns the raw `--compress-choice` name typed by the user, if any.
    ///
    /// Preserves the verbatim string (e.g. `"zlibx"`) that
    /// [`CompressionAlgorithm`] cannot round-trip, so the local-copy
    /// `--debug=NSTR` compress summary can reproduce upstream's output
    /// byte-for-byte (`compat.c:206-220`).
    #[must_use]
    #[doc(alias = "--compress-choice")]
    pub fn compress_choice_name(&self) -> Option<&str> {
        self.compress_choice_name.as_deref()
    }

    /// Returns whether the user explicitly specified `--compress-choice`.
    ///
    /// When `true`, the algorithm was set via `--compress-choice=ALGO`,
    /// `--new-compress`, or `--old-compress`. When `false`, the algorithm
    /// is the build-time default (zstd > lz4 > zlib).
    ///
    /// This distinction is required for correct argument forwarding to
    /// the remote peer - upstream `options.c:3059-3064` only sends
    /// `--compress-choice` / `--new-compress` / `--old-compress` when
    /// the user explicitly selected an algorithm.
    #[must_use]
    pub const fn explicit_compress_choice(&self) -> bool {
        self.explicit_compress_choice
    }

    /// Returns the compression request forwarded to the remote server.
    ///
    /// The CLI records it verbatim; programmatic configurations derive it
    /// from [`Self::compress`], [`Self::compress_choice_name`] and
    /// [`Self::compression_level`].
    #[must_use]
    pub fn compress_request(&self) -> CompressRequest {
        if let Some(request) = &self.compress_request {
            return request.clone();
        }
        let choice = self.explicit_compress_choice.then(|| {
            self.compress_choice_name()
                .unwrap_or(self.compression_algorithm.name())
        });
        let level = self.compression_level.map(level_value);
        CompressRequest::resolve(self.compress, choice, level).unwrap_or_default()
    }

    /// Returns the compression setting that should apply when compression is enabled.
    #[must_use]
    #[doc(alias = "--compress-level")]
    pub const fn compression_setting(&self) -> CompressionSetting {
        self.compression_setting
    }

    /// Returns the suffix list that disables compression for matching files.
    pub const fn skip_compress(&self) -> &SkipCompressList {
        &self.skip_compress
    }

    /// Returns the raw `--skip-compress` spec to forward to the remote sender.
    ///
    /// `Some` only when the suffix list was explicitly set; the built-in default
    /// list is never forwarded, matching upstream's NULL `skip_compress` global
    /// (options.c:156, forwarded at options.c:3035-3036).
    #[must_use]
    #[doc(alias = "--skip-compress")]
    pub fn skip_compress_spec(&self) -> Option<&str> {
        self.skip_compress_spec.as_deref()
    }

    /// Returns the requested zstd worker thread count, when set.
    ///
    /// `None` keeps zstd single-threaded. Propagated to the local copy engine
    /// via `LocalCopyOptions` and to the wire protocol token encoder via
    /// `ServerConfig::connection::compression_threads`.
    #[must_use]
    #[doc(alias = "--compress-threads")]
    pub const fn compression_threads(&self) -> Option<NonZeroU8> {
        self.compression_threads
    }

    /// Reports whether whole-file transfers should be used.
    ///
    /// Returns `true` when explicitly forced or when auto-detecting for local
    /// copies. Returns `false` when explicitly forced to delta mode.
    #[must_use]
    #[doc(alias = "--whole-file")]
    #[doc(alias = "-W")]
    #[doc(alias = "--no-whole-file")]
    pub const fn whole_file(&self) -> bool {
        match self.whole_file {
            Some(v) => v,
            None => true,
        }
    }

    /// Returns the raw tri-state whole-file setting.
    pub const fn whole_file_raw(&self) -> Option<bool> {
        self.whole_file
    }

    /// Reports whether source files should be opened without updating access times.
    #[must_use]
    #[doc(alias = "--open-noatime")]
    #[doc(alias = "--no-open-noatime")]
    pub const fn open_noatime(&self) -> bool {
        self.open_noatime
    }

    /// Reports whether sparse file handling has been requested.
    #[must_use]
    #[doc(alias = "--sparse")]
    pub const fn sparse(&self) -> bool {
        self.sparse
    }

    /// Returns the configured sparse hole-detection strategy.
    ///
    /// Defaults to [`engine::SparseDetectStrategy::Auto`] when
    /// `--sparse-detect` is unset.
    #[must_use]
    #[doc(alias = "--sparse-detect")]
    pub const fn sparse_detect(&self) -> engine::SparseDetectStrategy {
        self.sparse_detect
    }

    /// Returns the fuzzy matching level.
    ///
    /// - 0: disabled (default)
    /// - 1: search destination directory for similar files (`-y`)
    /// - 2: also search reference directories (`-yy`)
    ///
    /// # Upstream Reference
    ///
    /// Mirrors `fuzzy_basis` in upstream `options.c`.
    #[must_use]
    #[doc(alias = "--fuzzy")]
    #[doc(alias = "-y")]
    pub const fn fuzzy_level(&self) -> u8 {
        self.fuzzy_level
    }

    /// Reports whether fuzzy basis file matching is enabled (level >= 1).
    #[must_use]
    pub const fn fuzzy(&self) -> bool {
        self.fuzzy_level > 0
    }

    /// Returns the configured delta-transfer block size override, if any.
    #[doc(alias = "--block-size")]
    pub const fn block_size_override(&self) -> Option<NonZeroU32> {
        self.block_size_override
    }

    /// Returns the requested rayon worker count, if any.
    ///
    /// `None` keeps rayon's default (one worker per logical CPU). Applied
    /// once during process startup via `rayon::ThreadPoolBuilder::build_global`.
    #[doc(alias = "--rayon-threads")]
    pub const fn rayon_threads(&self) -> Option<NonZeroUsize> {
        self.rayon_threads
    }

    /// Returns the requested tokio worker count, if any.
    ///
    /// `None` keeps tokio's defaults. Honoured only when async transports
    /// are enabled at build time.
    #[doc(alias = "--tokio-threads")]
    pub const fn tokio_threads(&self) -> Option<NonZeroUsize> {
        self.tokio_threads
    }

    /// Returns the configured `--max-alloc` cap in bytes, if any.
    ///
    /// When set, the global buffer pool tracks outstanding (checked-out)
    /// memory and applies backpressure once allocations would push the
    /// outstanding total past this limit. Mirrors upstream rsync's
    /// `max_alloc` (default 1 GiB; suffixes K/M/G/T/P/E supported).
    #[doc(alias = "--max-alloc")]
    pub const fn max_alloc(&self) -> Option<u64> {
        self.max_alloc
    }

    /// Returns the `--max-alloc` value to forward to the peer, if any.
    ///
    /// Only a limit that differs from the default is forwarded, and it goes in
    /// the operator's spelling rather than as the resolved byte count: `0`
    /// must reach the peer as `0` so a peer with a smaller address space
    /// resolves it to its own ceiling instead of refusing a number above it.
    /// A limit set without a spelling (a library caller) forwards the number.
    ///
    /// upstream: options.c:3104-3105 - `if (max_alloc_arg && max_alloc !=
    /// DEFAULT_MAX_ALLOC) args[ac++] = safe_arg("--max-alloc", max_alloc_arg);`
    #[must_use]
    pub fn max_alloc_forward_arg(&self) -> Option<String> {
        let limit = self.max_alloc?;
        if usize::try_from(limit).is_ok_and(|limit| limit == protocol::DEFAULT_MAX_ALLOC) {
            return None;
        }
        Some(
            self.max_alloc_arg
                .clone()
                .unwrap_or_else(|| limit.to_string()),
        )
    }

    /// Reports whether qsort should be used instead of merge sort for file lists.
    ///
    /// When enabled, uses qsort for file list sorting which may be faster
    /// for certain data patterns but is not a stable sort.
    #[must_use]
    #[doc(alias = "--qsort")]
    pub const fn qsort(&self) -> bool {
        self.qsort
    }

    /// Reports whether oc-rsync advertises the INC_RECURSE (`'i'`)
    /// capability when negotiating with the peer.
    ///
    /// Default `true`, matching upstream's `allow_inc_recurse = 1`
    /// initialization. The capability is included in the `-e.` string sent
    /// in both transfer directions, causing the peer to enable
    /// `compat_flags |= CF_INC_RECURSE` when the negotiated protocol is at
    /// least 30 and `--recursive` (`-r`) is in effect. Pass
    /// `--no-inc-recursive` to clear it.
    ///
    /// # Upstream Reference
    ///
    /// - `compat.c:162 set_allow_inc_recurse()` - capability negotiation
    ///   gate that clears `allow_inc_recurse`.
    /// - `options.c:3202-3246 maybe_add_e_option()` - capability string
    ///   construction.
    #[must_use]
    #[doc(alias = "--inc-recursive")]
    #[doc(alias = "--no-inc-recursive")]
    pub const fn inc_recursive_send(&self) -> bool {
        self.inc_recursive_send
    }

    /// Resolves whether this side may advertise the INC_RECURSE (`'i'`)
    /// capability, mirroring upstream `set_allow_inc_recurse()`.
    ///
    /// Upstream runs the resolution from `server_options()` immediately before
    /// it builds the `-e` string, so `--inc-recursive` never survives a
    /// non-recursive or `--qsort` transfer: `if (!recurse || use_qsort)
    /// allow_inc_recurse = 0;`. `recurse` is a level rather than a flag - `-r`
    /// sets 2, `-a` and `--old-dirs` set 1, and `--files-from` clears only
    /// level 1 - but the gate is a plain non-zero test, which is exactly what
    /// `recursive()` already answers once the CLI has folded those rules in.
    ///
    /// A receiving client (`am_sender == false`) additionally refuses it under
    /// an explicit `--delete-before` or `--delete-after`, `--delay-updates` or
    /// `--prune-empty-dirs`, all of which need the complete file list up front.
    /// A bare `--delete` is not refused: upstream resolves it to
    /// `delete_during` only after `'i'` has been decided.
    ///
    /// # Upstream Reference
    ///
    /// - `compat.c:172 set_allow_inc_recurse()` - `!recurse || use_qsort`.
    /// - `compat.c:174-177` - the receiver clause.
    /// - `compat.c:683-688` - the later `delete_mode` -> `delete_during` default.
    /// - `options.c:2901` - the call site inside `server_options()`.
    /// - `options.c:3220 maybe_add_e_option()` - `if (allow_inc_recurse)`.
    #[must_use]
    pub const fn allow_inc_recurse(&self, am_sender: bool) -> bool {
        if !(self.inc_recursive_send && self.recursive && !self.qsort) {
            return false;
        }
        am_sender
            || !(self.delete_before()
                || self.delete_after()
                || self.delay_updates
                || self.delay_symlinks
                || self.prune_empty_dirs)
    }
    /// Whether a local copy recurses incrementally: the local receiver's
    /// [`allow_inc_recurse`](Self::allow_inc_recurse) at the copy's protocol.
    ///
    /// upstream: compat.c:173-178 `set_allow_inc_recurse()` on the receiving
    /// child, and compat.c:722 - INC_RECURSE needs protocol 30.
    #[must_use]
    pub fn local_inc_recurse(&self) -> bool {
        self.allow_inc_recurse(false)
            && self
                .protocol_version()
                .is_none_or(protocol::ProtocolVersion::supports_inc_recurse)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_config() -> ClientConfig {
        ClientConfig::default()
    }

    #[test]
    fn compress_default_is_false() {
        let config = default_config();
        assert!(!config.compress());
    }

    #[test]
    fn compression_level_default_is_none() {
        let config = default_config();
        assert!(config.compression_level().is_none());
    }

    #[test]
    fn compression_algorithm_default_is_valid() {
        let config = default_config();
        let _algo = config.compression_algorithm();
    }

    #[test]
    fn skip_compress_default_exists() {
        let config = default_config();
        let _skip = config.skip_compress();
    }

    #[test]
    fn whole_file_default_is_true() {
        let config = default_config();
        assert!(config.whole_file());
    }

    #[test]
    fn open_noatime_default_is_false() {
        let config = default_config();
        assert!(!config.open_noatime());
    }

    #[test]
    fn sparse_default_is_false() {
        let config = default_config();
        assert!(!config.sparse());
    }

    #[test]
    fn sparse_detect_default_is_auto() {
        let config = default_config();
        assert_eq!(config.sparse_detect(), engine::SparseDetectStrategy::Auto);
    }

    #[test]
    fn fuzzy_level_default_is_zero() {
        let config = default_config();
        assert_eq!(config.fuzzy_level(), 0);
        assert!(!config.fuzzy());
    }

    #[test]
    fn block_size_override_default_is_none() {
        let config = default_config();
        assert!(config.block_size_override().is_none());
    }

    #[test]
    fn rayon_threads_default_is_none() {
        let config = default_config();
        assert!(config.rayon_threads().is_none());
    }

    #[test]
    fn tokio_threads_default_is_none() {
        let config = default_config();
        assert!(config.tokio_threads().is_none());
    }

    #[test]
    fn max_alloc_default_is_none() {
        let config = default_config();
        assert!(config.max_alloc().is_none());
    }

    #[test]
    fn qsort_default_is_false() {
        let config = default_config();
        assert!(!config.qsort());
    }

    #[test]
    fn inc_recursive_send_default_is_true() {
        let config = default_config();
        assert!(config.inc_recursive_send());
    }

    #[test]
    fn allow_inc_recurse_requires_recursion() {
        // upstream: compat.c:173 - `if (!recurse || use_qsort)
        // allow_inc_recurse = 0;`. `--inc-recursive` does not survive it.
        assert!(!default_config().allow_inc_recurse(true));
        assert!(
            !ClientConfig::builder()
                .recursive(false)
                .inc_recursive_send(true)
                .build()
                .allow_inc_recurse(true)
        );
        assert!(
            !ClientConfig::builder()
                .recursive(false)
                .dirs(true)
                .build()
                .allow_inc_recurse(true)
        );
        assert!(
            ClientConfig::builder()
                .recursive(true)
                .build()
                .allow_inc_recurse(true)
        );
    }

    #[test]
    fn allow_inc_recurse_receiver_refuses_options_needing_the_whole_flist() {
        // upstream: compat.c:175-178 - a receiver clears allow_inc_recurse for
        // --delete-before/--delete-after/--delay-updates/--prune-empty-dirs,
        // because each needs the complete file list before acting on it. A
        // plain --delete resolves to delete_during only later (compat.c:683),
        // after 'i' is decided, so it must not suppress incremental recursion.
        let base = || ClientConfig::builder().recursive(true);
        let cases: [(&str, ClientConfig, bool); 7] = [
            ("no options", base().build(), true),
            ("--delete", base().delete(true).build(), true),
            ("--delete-delay", base().delete_delay(true).build(), true),
            ("--delete-before", base().delete_before(true).build(), false),
            ("--delete-after", base().delete_after(true).build(), false),
            ("--delay-updates", base().delay_updates(true).build(), false),
            (
                "--prune-empty-dirs",
                base().prune_empty_dirs(true).build(),
                false,
            ),
        ];
        for (name, config, receiver_allows) in cases {
            assert_eq!(
                config.allow_inc_recurse(false),
                receiver_allows,
                "receiver with {name}"
            );
            assert!(config.allow_inc_recurse(true), "sender with {name}");
        }
    }
    #[test]
    fn allow_inc_recurse_is_cleared_by_qsort_and_no_inc_recursive() {
        assert!(
            !ClientConfig::builder()
                .recursive(true)
                .qsort(true)
                .build()
                .allow_inc_recurse(true)
        );
        assert!(
            !ClientConfig::builder()
                .recursive(true)
                .inc_recursive_send(false)
                .build()
                .allow_inc_recurse(true)
        );
    }
}
