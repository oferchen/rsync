//! Receiver tests, decomposed by surface area.
//!
//! - [`support`] - shared fixtures and helpers reused across the surfaces.
//! - [`block_stats_goodbye`] - protocol-33 `MSG_BLOCK_STATS` placement in the
//!   goodbye handshake, and its absence at protocol 32.
//! - [`file_list`] - file-list receive, sanitize, incremental, sender-attrs,
//!   sum-head, ndx-convert, and the delete-pipeline hook.
//! - [`daemon_log_sink`] - diagnostics reach the daemon log before their
//!   frame is sent.
//! - [`delta_apply`] - whole-file delta application, wire-to-script
//!   conversion, sparse writes, and checksum verifier coverage.
//! - [`hard_links`] - `create_hardlinks` behaviour and the
//!   `HardlinkApplyTracker` lifecycle.
//! - [`ranged_post_passes`] - the `*_in_range` post-pass cores: range
//!   isolation, cross-segment hardlinks, and whole-list equivalence.
//! - [`symlinks_and_devices`] - itemize emission for files, directories,
//!   symlinks, and other special entries.
//! - [`partial_resume`] - temp-file guard, relative-parent creation, and
//!   reference-directory lookups used during partial/resume transfers.
//! - [`output_cap`] - how much unsent output holds the next request back.
//! - [`mode_dispatch`] - the shared drive-mode decision and the wire shape of
//!   each mode that moves no file data, asserted under both `incremental-flist`
//!   settings.
//! - [`dry_run_pre29`] - a protocol 28 dry run requests regular files only.
//! - [`errors_and_timeouts`] - error categorization, failed-directory
//!   propagation, legacy goodbye handling, input-multiplex activation,
//!   daemon filter set, and path-traversal rejection.
//! - [`xattr_filter`] - `x`-modifier filter screening on the generator's
//!   destination xattr read.

mod block_stats_goodbye;
#[cfg(unix)]
mod create_specials;
mod daemon_log_sink;
mod delta_apply;
#[cfg(unix)]
mod dest_parent_swap;
mod dry_run_pre29;
mod dry_run_round_trips;
mod errors_and_timeouts;
#[cfg(unix)]
mod existence_gate;
mod file_list;
mod generator_keepalive;
mod hard_links;
mod incremental_flist_banner;
mod legacy_content_dir;
mod mode_dispatch;
#[cfg(unix)]
mod munge_symlinks;
#[cfg(unix)]
mod network_failure_settles_disk_results;
mod output_cap;
mod partial_resume;
mod post_decision_name_emission;
mod push_metadata_itemize;
#[cfg(unix)]
mod ranged_post_passes;
mod replay_basis;
#[cfg(unix)]
mod replay_commit_dir_swap;
#[cfg(unix)]
mod sanitize_symlink_targets;
mod sender_stats;
#[cfg(unix)]
mod skipped_non_regular_notice;
mod support;
mod symlinks_and_devices;
#[cfg(unix)]
mod verbose_dir_names;
#[cfg(windows)]
mod windows_receiver_symlinks;
#[cfg(windows)]
mod windows_special_skip;
#[cfg(unix)]
mod xattr_filter;
#[cfg(target_os = "linux")]
mod xattr_root_namespace;
