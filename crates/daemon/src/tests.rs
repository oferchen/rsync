use super::*;
use core::version::VersionInfoReport;
use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpStream};
use std::num::{NonZeroU32, NonZeroU64};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::{NamedTempFile, tempdir};

// Daemon internals exposed to tests via the include!() chunk modules.
use crate::daemon::{
    AddressFamily,
    AuthDenial,
    // From module_state.rs
    AuthUser,
    AuthUserRule,
    // Constants from daemon.rs
    BRANDED_CONFIG_ENV,
    ConnectionLimiter,
    FEATURE_UNAVAILABLE_EXIT_CODE,
    HANDSHAKE_LINE_BUFSIZ,
    HostPattern,
    LEGACY_CONFIG_ENV,
    MaxConnections,
    ModuleConnectionError,
    ModuleDefinition,
    ModuleRuntime,
    // From motd.rs
    Motd,
    PeerHost,
    // From sections/cli_args.rs
    ProgramName,
    RERR_SYNTAX_EXIT_CODE,
    RERR_UNSUPPORTED_EXIT_CODE,
    // From runtime_options.rs
    RuntimeOptions,
    SecretRefusal,
    // From sections/session_runtime.rs
    SessionExit,
    TestSecretsEnvOverride,
    UNSUPPORTED_AUTH_DIGEST_EXIT_CODE,
    advertised_capability_lines,
    // From daemon.rs apply_verbosity helper
    apply_verbosity,
    cached_legacy_daemon_greeting,
    clap_command,
    clear_test_hostname_overrides,
    default_secrets_path_if_present,
    enforce_auth_digest_floor,
    // From sections/config_paths.rs
    first_existing_config_path,
    // From sections/server_runtime.rs
    format_connection_status,
    // From sections/greeting.rs
    legacy_daemon_greeting,
    legacy_daemon_greeting_for_protocol,
    log_list_request,
    log_module_auth_failure,
    log_module_denied,
    log_module_limit,
    log_module_request,
    log_unknown_module,
    module_peer_hostname,
    open_daemon_log_sink,
    // From sections/config_helpers.rs
    parse_auth_user_list,
    parse_boolean_directive,
    // From sections/config_parsing.rs
    parse_config_modules,
    parse_max_connections_directive,
    parse_numeric_identifier,
    parse_refuse_option_list,
    parse_timeout_seconds,
    read_bounded_line,
    render_help,
    sanitize_module_identifier,
    set_test_forward_override,
    set_test_hostname_override,
    set_test_netgroup_members,
    single_session_exit,
};

// QUIC listener identity enum, read only by the Unix QUIC chunks.
#[cfg(all(unix, feature = "quic"))]
use crate::daemon::QuicIdentity;

// Only the unix-only post-xfer-exec abort test references this constant, so
// keep the import unix-gated to avoid an unused-import error on Windows.
#[cfg(unix)]
use crate::daemon::MODULE_ABORT_EXIT_CODE;

use core::{
    auth::{DaemonAuthDigest, SUPPORTED_DAEMON_DIGESTS},
    branding::{self, Brand},
    exit_code::ExitCode,
};

use protocol::ProtocolVersion;

use checksums::strong::Md5;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;

// Legacy env var names kept as test constants so that EnvGuard can neutralize
// them in integration tests, preventing stale environment from interfering.
const DAEMON_FALLBACK_ENV: &str = "OC_RSYNC_DAEMON_FALLBACK";
const CLIENT_FALLBACK_ENV: &str = "OC_RSYNC_FALLBACK";

mod daemon_process;
use daemon_process::*;
mod support;
use support::*;

include!("tests/chunks/advertised_capability_lines_empty_without_modules.rs");
include!("tests/chunks/advertised_capability_lines_include_authlist_when_required.rs");
include!("tests/chunks/advertised_capability_lines_report_modules_without_auth.rs");
include!("tests/chunks/apply_verbosity_seeds_logging_levels.rs");
include!("tests/chunks/builder_allows_brand_override.rs");
include!("tests/chunks/builder_collects_arguments.rs");
include!("tests/chunks/clap_parse_error_is_reported_via_message.rs");
include!("tests/chunks/no_daemon_process_holds_a_client_socket.rs");
include!("tests/chunks/connection_limiter_creates_the_lock_file_with_upstream_mode.rs");
include!("tests/chunks/no_daemon_entry_point_hand_rolls_a_null_connection_limiter.rs");
include!("tests/chunks/connection_limiter_enforces_limits_across_guards.rs");
include!("tests/chunks/connection_limiter_open_preserves_existing_counts.rs");
include!("tests/chunks/connection_limiter_open_survives_an_unopenable_lock_path.rs");
include!("tests/chunks/connection_limiter_propagates_io_errors.rs");
include!("tests/chunks/connection_limiter_reclaims_slot_on_close_without_decrement.rs");
include!("tests/chunks/connection_status_messages_describe_active_sessions.rs");
include!("tests/chunks/default_config_candidates_prefer_legacy_for_upstream_brand.rs");
include!("tests/chunks/default_config_candidates_prefer_oc_branding.rs");
include!("tests/chunks/default_secrets_path_falls_back_to_secondary_candidate.rs");
include!("tests/chunks/default_secrets_path_prefers_primary_candidate.rs");
include!("tests/chunks/default_secrets_path_returns_none_when_absent.rs");
include!("tests/chunks/first_existing_config_path_falls_back_to_legacy_candidate.rs");
include!("tests/chunks/first_existing_config_path_prefers_primary_candidate.rs");
include!("tests/chunks/first_existing_config_path_returns_none_when_absent.rs");
include!("tests/chunks/help_flag_renders_static_help_snapshot.rs");
include!("tests/chunks/cached_legacy_daemon_greeting_matches_per_call_bytes.rs");
include!("tests/chunks/legacy_daemon_greeting_digest_list_is_protocol_independent.rs");
include!("tests/chunks/legacy_daemon_greeting_has_single_newline.rs");
include!("tests/chunks/legacy_daemon_greeting_includes_version_and_digests.rs");
include!("tests/chunks/log_bodies_match_upstream_wording.rs");
include!("tests/chunks/log_file_open_failure_falls_back_to_syslog.rs");
include!("tests/chunks/log_module_limit_logs_cap_reached.rs");
include!("tests/chunks/module_definition_empty_acls_allow_all.rs");
include!("tests/chunks/module_definition_hostname_allow_matches_exact.rs");
include!("tests/chunks/module_definition_hostname_deny_takes_precedence.rs");
include!("tests/chunks/module_definition_leading_dot_token.rs");
include!("tests/chunks/module_definition_hostname_wildcard_collapses_consecutive_asterisks.rs");
include!("tests/chunks/module_definition_hostname_wildcard_handles_multiple_asterisks.rs");
include!("tests/chunks/module_definition_hostname_wildcard_matches.rs");
include!("tests/chunks/module_definition_hostname_wildcard_treats_question_as_single_character.rs");
include!("tests/chunks/module_definition_ipv4_allow_deny_precedence.rs");
include!("tests/chunks/module_definition_ipv4_allow_matches_exact.rs");
include!("tests/chunks/module_definition_ipv4_cidr_24_boundary.rs");
include!("tests/chunks/module_definition_ipv4_cidr_allow_matches_subnet.rs");
include!("tests/chunks/module_definition_ipv4_deny_blocks_matching_ip.rs");
include!("tests/chunks/module_definition_ipv4_deny_cidr_blocks_subnet.rs");
include!("tests/chunks/module_definition_ipv6_allow_matches_exact.rs");
include!("tests/chunks/module_definition_ipv6_cidr_allow_matches_prefix.rs");
include!("tests/chunks/module_definition_mixed_ip_and_hostname_acl.rs");
include!("tests/chunks/module_definition_only_allow_denies_non_matching.rs");
include!("tests/chunks/module_definition_only_deny_allows_non_matching.rs");
include!("tests/chunks/module_definition_wildcard_any_allows_all.rs");
include!("tests/chunks/module_hostname_allow_fails_closed_under_chroot.rs");
include!("tests/chunks/module_hostname_allow_forward_resolve_failure_fails_closed.rs");
include!("tests/chunks/module_hostname_allow_forward_resolve_non_matching_denies.rs");
include!("tests/chunks/module_hostname_allow_forward_resolves_token_to_peer.rs");
include!("tests/chunks/module_hostname_allow_netgroup_admits_member.rs");
include!("tests/chunks/module_hostname_deny_fails_closed_when_dns_unresolved.rs");
include!("tests/chunks/module_hostname_deny_forward_resolves_token_to_peer.rs");
include!("tests/chunks/module_hostname_deny_unresolvable_token_fails_closed.rs");
include!("tests/chunks/module_hostname_forward_lookup_off_skips_token_resolution.rs");
include!("tests/chunks/module_hostname_netgroup_deny_blocks_member.rs");
include!("tests/chunks/module_hostname_netgroup_deny_fails_closed_without_hostname.rs");
include!("tests/chunks/module_hostname_netgroup_non_member_falls_through.rs");
include!("tests/chunks/module_hostname_wildcard_token_not_forward_resolved.rs");
include!("tests/chunks/module_ip_deny_unaffected_by_dns_failure.rs");
include!("tests/chunks/module_peer_hostname_forward_confirm_rejects_spoofed_ptr.rs");
include!("tests/chunks/module_peer_hostname_forward_lookup_off_still_confirms_the_ptr.rs");
include!("tests/chunks/module_peer_hostname_missing_resolution_denies_hostname_only_rules.rs");
include!("tests/chunks/module_peer_hostname_resolution_before_chroot_denies_unknown.rs");
include!("tests/chunks/module_peer_hostname_skips_lookup_when_disabled.rs");
include!("tests/chunks/module_peer_hostname_uses_override.rs");
include!("tests/chunks/msg_error_exit_payload_uses_little_endian_encoding.rs");
include!("tests/chunks/oc_help_flag_renders_branded_snapshot.rs");
include!("tests/chunks/oc_version_flag_renders_report.rs");
include!("tests/chunks/parse_auth_user_list_keeps_names_that_differ_only_in_case.rs");
include!("tests/chunks/parse_boolean_directive_interprets_common_forms.rs");
include!("tests/chunks/parse_config_modules_detects_recursive_include.rs");
include!("tests/chunks/parse_max_connections_directive_handles_zero_positive_and_negative.rs");
include!("tests/chunks/parse_numeric_identifier_rejects_blank_or_invalid_input.rs");
include!("tests/chunks/parse_refuse_option_list_keeps_tokens_verbatim.rs");
include!("tests/chunks/parse_timeout_seconds_supports_zero_and_non_zero_values.rs");
include!("tests/chunks/read_bounded_line_handles_consecutive_lines.rs");
include!("tests/chunks/read_bounded_line_handles_line_without_terminator.rs");
include!("tests/chunks/read_bounded_line_returns_none_on_empty_input.rs");
include!("tests/chunks/read_bounded_line_strips_crlf_terminators.rs");
include!("tests/chunks/read_bounded_line_strips_lf_only.rs");
include!("tests/chunks/read_bounded_line_strips_multiple_cr_lf.rs");
include!("tests/chunks/read_bounded_line_refuses_a_line_that_fills_the_buffer.rs");
include!("tests/chunks/run_daemon_accepts_valid_credentials.rs");
include!("tests/chunks/daemon_error_payloads_match_upstream_wording.rs");
include!("tests/chunks/daemon_max_connections_wire_bytes_match_upstream.rs");
include!("tests/chunks/daemon_per_module_cap_wire_bytes_match_global_path.rs");
include!("tests/chunks/run_daemon_denies_module_when_host_not_allowed.rs");
include!("tests/chunks/run_daemon_enforces_bwlimit_during_module_list.rs");
include!("tests/chunks/run_daemon_enforces_module_connection_limit.rs");
include!("tests/chunks/run_daemon_per_module_cap_overrides_global_max_connections.rs");
include!("tests/chunks/run_daemon_lists_host_denied_module.rs");
include!("tests/chunks/run_daemon_handles_binary_negotiation.rs");
include!("tests/chunks/run_daemon_handles_parallel_sessions.rs");
include!("tests/chunks/run_daemon_honours_max_sessions.rs");
include!("tests/chunks/run_daemon_answers_an_option_line_as_an_unknown_module.rs");
include!("tests/chunks/run_daemon_lists_modules_on_request.rs");
include!("tests/chunks/run_daemon_config_flag_overrides_default_path.rs");
include!("tests/chunks/run_daemon_loads_modules_from_config_file.rs");
include!("tests/chunks/run_daemon_loads_modules_from_inline_config_flag.rs");
include!("tests/chunks/run_daemon_lists_modules_with_motd_lines.rs");
include!("tests/chunks/run_daemon_lists_modules_with_module_timeout.rs");
include!("tests/chunks/run_daemon_reads_the_motd_file_per_connection.rs");
include!("tests/chunks/run_daemon_logs_a_refused_option_in_upstream_words.rs");
include!("tests/chunks/run_daemon_logs_an_oversized_client_argv.rs");
include!("tests/chunks/run_daemon_closes_on_an_oversized_handshake_line.rs");
include!("tests/chunks/run_daemon_omits_unlisted_modules_from_listing.rs");
include!("tests/chunks/run_daemon_panic_isolation_keeps_daemon_alive.rs");
include!("tests/chunks/run_daemon_post_ok_refused_option_uses_multiplexed_error.rs");
include!("tests/chunks/run_daemon_post_ok_bad_option_value_uses_multiplexed_error.rs");
include!("tests/chunks/run_daemon_refusal_lingers_so_the_peer_can_read_it.rs");
include!("tests/chunks/run_daemon_records_log_file_entries.rs");
include!("tests/chunks/run_daemon_rejects_duplicate_session_limits.rs");
include!("tests/chunks/run_daemon_rejects_invalid_max_sessions.rs");
include!("tests/chunks/run_daemon_fails_at_bind_when_the_address_does_not_resolve.rs");
include!("tests/chunks/run_daemon_rejects_invalid_port.rs");
include!("tests/chunks/run_daemon_rejects_unknown_argument.rs");
include!("tests/chunks/run_daemon_rejects_push_to_read_only_module.rs");
include!("tests/chunks/run_daemon_runs_post_xfer_exec_on_read_only_refuse.rs");
include!("tests/chunks/run_daemon_runs_post_xfer_exec_on_early_exec_failure.rs");
include!("tests/chunks/run_daemon_expands_exec_hooks_like_upstream.rs");
include!("tests/chunks/run_daemon_answers_early_input_errors_like_upstream.rs");
include!("tests/chunks/daemon_early_exec_receives_early_input_on_stdin.rs");
include!("tests/chunks/run_daemon_rejects_non_greeting_first_line.rs");
include!("tests/chunks/run_daemon_caps_the_client_protocol_like_upstream.rs");
include!("tests/chunks/run_daemon_serves_slow_handshake.rs");
include!("tests/chunks/run_daemon_rejects_push_to_default_read_only_module.rs");
include!("tests/chunks/daemon_pre_xfer_exec_rejects_on_nonzero_exit.rs");
include!("tests/chunks/run_daemon_requests_authentication_for_protected_module.rs");
include!("tests/chunks/run_daemon_auth_failure_rejects_wrong_credentials.rs");
include!("tests/chunks/run_daemon_deny_rule_refuses_before_checking_the_password.rs");
include!("tests/chunks/run_daemon_use_pam_module_is_refused.rs");
include!("tests/chunks/run_daemon_logs_refusals_before_the_module_log_is_opened.rs");
include!("tests/chunks/run_daemon_refuses_every_connection_on_an_unresolvable_daemon_id.rs");
include!("tests/chunks/module_setup_refusals_log_upstream_lines.rs");
include!("tests/chunks/log_file_sinks_share_one_file_in_append_mode.rs");
include!("tests/chunks/run_daemon_sends_motd_before_unknown_module_error.rs");
include!("tests/chunks/run_daemon_rejects_unknown_hash_command.rs");
include!("tests/chunks/run_daemon_serves_single_legacy_connection.rs");
include!("tests/chunks/run_daemon_writes_and_removes_pid_file.rs");
include!("tests/chunks/run_daemon_pid_file_contains_correct_pid.rs");
// Daemon dry-run push end-to-end tests
include!("tests/chunks/daemon_dry_run_push.rs");
include!("tests/chunks/daemon_dry_run_push_across_protocol_versions.rs");
// Daemon copy-links push end-to-end test
include!("tests/chunks/daemon_copy_links_push_resolves_symlinks.rs");
// Daemon fuzzy level 2 end-to-end test
include!("tests/chunks/daemon_fuzzy_level2_pulls_basis_from_sibling_directories.rs");
// Daemon safe-links symlink filtering tests
include!("tests/chunks/daemon_safe_links_filters_unsafe_symlinks_on_pull.rs");
// Daemon files-from push test
include!("tests/chunks/daemon_files_from_push.rs");
// Daemon files-from stdin pull test
include!("tests/chunks/daemon_files_from_stdin_pull.rs");
// Daemon module filter rule merging with client-side filters
include!("tests/chunks/daemon_filter_merge_with_client_filters.rs");
// Daemon `filter = merge FILE` and the `!` clear form
include!("tests/chunks/daemon_filter_merge_and_clear.rs");
include!("tests/chunks/daemon_safe_links_filters_unsafe_symlinks_on_push.rs");
include!("tests/chunks/daemon_safe_links_receive.rs");
// Daemon `munge symlinks = yes` round-trip tests (push + pull)
include!("tests/chunks/daemon_munge_symlinks_push.rs");
include!("tests/chunks/daemon_push_without_munging_sanitizes_symlink_targets.rs");
include!("tests/chunks/daemon_munge_symlinks_pull.rs");
// Daemon munging safety check consults /rsyncd-munged, not the module's entry
include!("tests/chunks/daemon_munge_symlinks_prefix_dir_check.rs");
// Daemon munge default follows the probed `use chroot`
include!("tests/chunks/daemon_munge_symlinks_follow_probed_use_chroot.rs");
include!("tests/chunks/daemon_compare_dest_push.rs");
// Daemon relative receive end-to-end test
include!("tests/chunks/daemon_relative_receive.rs");
// Daemon sub-path pull resolution
include!("tests/chunks/daemon_pull_subpath.rs");
// Daemon combined hardlinks + relative receive end-to-end test
include!("tests/chunks/daemon_hardlinks_relative_receive.rs");
// Daemon itemize end-to-end tests
include!("tests/chunks/daemon_itemize_push.rs");
include!("tests/chunks/daemon_itemize_pull.rs");
// Hybrid async accept path end-to-end tests (feature = "async-daemon")
include!("tests/chunks/daemon_async_push_pull.rs");
// Daemon delta transfer end-to-end test
include!("tests/chunks/daemon_delta_transfer.rs");
// Daemon mode negotiation tests
include!("tests/chunks/daemon_negotiation_module_listing.rs");
include!("tests/chunks/daemon_module_implicit_list_only.rs");
include!("tests/chunks/daemon_negotiation_empty_module_lists_modules.rs");
include!("tests/chunks/daemon_auth_digest_floor.rs");
include!("tests/chunks/auth_strict_modes_logs_upstream_line.rs");
include!("tests/chunks/daemon_auth_digest_negotiation.rs");
include!("tests/chunks/daemon_negotiation_authentication.rs");
include!("tests/chunks/daemon_negotiation_version.rs");
include!("tests/chunks/daemon_negotiation_error_handling.rs");
include!("tests/chunks/daemon_negotiation_error_host_allow_blocks_unlisted.rs");
// PROXY protocol trusted-peer gate (upstream clientserver.c:1537-1542)
include!("tests/chunks/daemon_proxy_protocol_untrusted_peer_is_refused.rs");
include!("tests/chunks/daemon_proxy_protocol_trusted_peer_header_is_honoured.rs");
include!("tests/chunks/daemon_proxy_protocol_empty_hosts_warns_and_fail_closes.rs");
// Protocol 28 forced-mode daemon negotiation
include!("tests/chunks/daemon_protocol_28_forced_negotiation.rs");
include!("tests/chunks/runtime_options_allows_relative_path_when_use_chroot_disabled.rs");
include!("tests/chunks/runtime_options_allows_timeout_zero_in_config.rs");
include!("tests/chunks/runtime_options_apply_global_refuse_options.rs");
include!("tests/chunks/runtime_options_bind_accepts_bracketed_ipv6.rs");
include!("tests/chunks/runtime_options_bind_resolves_hostnames.rs");
include!("tests/chunks/runtime_options_branded_config_env_overrides_legacy_env.rs");
include!("tests/chunks/runtime_options_branded_secrets_env_overrides_legacy_env.rs");
include!("tests/chunks/runtime_options_cli_config_overrides_environment_variable.rs");
include!("tests/chunks/runtime_options_cli_modules_inherit_global_refuse_options.rs");
include!("tests/chunks/runtime_options_config_lock_file_respects_cli_override.rs");
include!("tests/chunks/runtime_options_config_pid_file_respects_cli_override.rs");
include!("tests/chunks/runtime_options_default_enables_reverse_lookup.rs");
include!("tests/chunks/runtime_options_global_directives_apply_as_module_defaults.rs");
include!("tests/chunks/runtime_options_global_include_filter_default_inherited.rs");
include!(
    "tests/chunks/runtime_options_global_only_directive_after_module_stays_in_module_scope.rs"
);
include!("tests/chunks/runtime_options_inherits_global_secrets_file_from_config.rs");
include!("tests/chunks/runtime_options_inline_module_uses_default_secrets_file.rs");
include!("tests/chunks/runtime_options_inline_module_uses_global_secrets_file.rs");
include!("tests/chunks/runtime_options_ipv4_rejects_ipv6_bind_address.rs");
include!("tests/chunks/runtime_options_ipv6_accepts_ipv6_bind_address.rs");
include!("tests/chunks/runtime_options_ipv6_rejects_ipv4_bind_address.rs");
include!("tests/chunks/runtime_options_ipv6_sets_default_bind_address.rs");
include!("tests/chunks/runtime_options_load_modules_from_config_file.rs");
include!("tests/chunks/runtime_options_loads_boolean_and_id_directives_from_config.rs");
include!("tests/chunks/runtime_options_loads_config_from_branded_environment_variable.rs");
include!("tests/chunks/runtime_options_loads_config_from_legacy_environment_variable.rs");
include!("tests/chunks/runtime_options_loads_global_chmod_from_config.rs");
include!("tests/chunks/runtime_options_defaults_lock_file_to_upstream_path.rs");
include!("tests/chunks/runtime_options_loads_lock_file_from_config.rs");
include!("tests/chunks/runtime_options_loads_max_connections_from_config.rs");
include!("tests/chunks/runtime_options_loads_modules_from_included_config.rs");
include!(
    "tests/chunks/runtime_options_resolves_a_relative_include_against_the_working_directory.rs"
);
include!("tests/chunks/runtime_options_loads_motd_from_config_directives.rs");
include!("tests/chunks/runtime_options_unreadable_motd_is_not_fatal.rs");
include!("tests/chunks/runtime_options_loads_pid_file_from_config.rs");
include!("tests/chunks/runtime_options_loads_refuse_options_from_config.rs");
include!("tests/chunks/runtime_options_loads_reverse_lookup_from_config.rs");
include!("tests/chunks/runtime_options_loads_secrets_from_branded_environment_variable.rs");
include!("tests/chunks/runtime_options_loads_secrets_from_legacy_environment_variable.rs");
include!("tests/chunks/runtime_options_loads_temp_dir_from_config.rs");
include!("tests/chunks/runtime_options_loads_timeout_from_config.rs");
include!("tests/chunks/runtime_options_loads_unlimited_max_connections_from_config.rs");
include!("tests/chunks/runtime_options_loads_use_chroot_directive_from_config.rs");
include!("tests/chunks/runtime_options_loads_syslog_facility_from_config.rs");
include!("tests/chunks/runtime_options_loads_syslog_tag_from_config.rs");
include!("tests/chunks/runtime_options_syslog_defaults.rs");
include!("tests/chunks/runtime_options_module_directive_does_not_leak_to_sibling.rs");
include!("tests/chunks/runtime_options_module_overrides_chmod_directives.rs");
include!("tests/chunks/runtime_options_module_definition_parses_inline_options.rs");
include!("tests/chunks/runtime_options_module_definition_preserves_escaped_backslash.rs");
include!("tests/chunks/runtime_options_module_definition_rejects_duplicate_inline_option.rs");
include!("tests/chunks/runtime_options_module_definition_rejects_unknown_inline_option.rs");
include!("tests/chunks/runtime_options_module_definition_refuses_hyphenated_parameter_names.rs");
include!("tests/chunks/runtime_options_module_definition_matches_parameter_names_like_upstream.rs");
include!(
    "tests/chunks/runtime_options_module_definition_requires_secrets_for_inline_auth_users.rs"
);
include!("tests/chunks/runtime_options_module_definition_supports_escaped_commas.rs");
include!("tests/chunks/runtime_options_inline_module_inherits_chmod.rs");
include!("tests/chunks/runtime_options_inline_module_overrides_chmod.rs");
include!("tests/chunks/runtime_options_last_wins_global_chmod.rs");
include!("tests/chunks/runtime_options_last_wins_global_refuse_options.rs");
include!("tests/chunks/runtime_options_last_wins_module_refuse_options.rs");
include!("tests/chunks/runtime_options_last_wins_reverse_lookup.rs");
include!("tests/chunks/runtime_options_last_wins_use_chroot.rs");
include!("tests/chunks/runtime_options_parse_auth_users_and_secrets_file.rs");
include!("tests/chunks/runtime_options_parse_bwlimit_argument.rs");
include!("tests/chunks/runtime_options_parse_bwlimit_unlimited.rs");
include!("tests/chunks/runtime_options_parse_bwlimit_rejects_suffix_and_burst.rs");
include!("tests/chunks/runtime_options_module_bwlimit_directive_is_unknown.rs");
include!("tests/chunks/runtime_options_parse_hostname_patterns.rs");
include!("tests/chunks/runtime_options_accept_an_empty_hosts_directive.rs");
include!("tests/chunks/runtime_options_empty_module_hosts_allow_overrides_the_global.rs");
include!("tests/chunks/runtime_options_parse_hosts_allow_and_deny.rs");
include!("tests/chunks/runtime_options_parse_lock_file_argument.rs");
include!("tests/chunks/runtime_options_parse_log_file_argument.rs");
include!("tests/chunks/runtime_options_parse_module_definitions.rs");
include!("tests/chunks/runtime_options_parse_motd_sources.rs");
include!("tests/chunks/runtime_options_parse_no_bwlimit_argument.rs");
include!("tests/chunks/runtime_options_parse_pid_file_argument.rs");
include!("tests/chunks/runtime_options_per_module_max_connections_overrides_global.rs");
// A Windows daemon refuses every QUIC directive at parse (parsing.rs), so the
// chunks that need one to parse are Unix-only; quic_windows_refusal covers Windows.
#[cfg(all(unix, feature = "quic"))]
include!("tests/chunks/runtime_options_quic_cert_key_pairing.rs");
#[cfg(all(unix, feature = "quic"))]
include!("tests/chunks/runtime_options_quic_identity_resolution.rs");
#[cfg(all(unix, feature = "quic"))]
include!("tests/chunks/runtime_options_quic_port_directive.rs");
#[cfg(all(unix, feature = "quic"))]
include!("tests/chunks/runtime_options_quic_retry_directive.rs");
#[cfg(all(unix, feature = "quic"))]
include!("tests/chunks/runtime_options_quic_address_directive.rs");
#[cfg(feature = "quic")]
include!("tests/chunks/runtime_options_quic_windows_refusal.rs");
#[cfg(all(unix, feature = "quic"))]
include!("tests/chunks/runtime_options_quic_listener_enabled.rs");
include!("tests/chunks/runtime_options_privilege_drop_windows_refusal.rs");
include!("tests/chunks/runtime_options_reject_duplicate_bwlimit.rs");
include!("tests/chunks/runtime_options_reject_duplicate_lock_file_argument.rs");
include!("tests/chunks/runtime_options_reject_duplicate_log_file_argument.rs");
include!("tests/chunks/runtime_options_reject_duplicate_pid_file_argument.rs");
include!("tests/chunks/runtime_options_reject_invalid_bwlimit.rs");
include!("tests/chunks/runtime_options_reject_whitespace_wrapped_bwlimit_argument.rs");
include!("tests/chunks/runtime_options_loads_a_module_without_path.rs");
include!("tests/chunks/runtime_options_rejects_duplicate_module_across_config_and_cli.rs");
include!("tests/chunks/runtime_options_accepts_empty_refuse_options_directive.rs");
include!("tests/chunks/runtime_options_rejects_invalid_boolean_directive.rs");
include!("tests/chunks/runtime_options_ignores_a_global_bwlimit_directive.rs");
include!("tests/chunks/runtime_options_rejects_invalid_list_directive.rs");
include!("tests/chunks/runtime_options_rejects_invalid_max_connections.rs");
include!("tests/chunks/runtime_options_rejects_invalid_timeout.rs");
include!("tests/chunks/runtime_options_defers_an_unresolvable_uid.rs");
include!("tests/chunks/runtime_options_rejects_ipv4_ipv6_combo.rs");
include!("tests/chunks/runtime_options_rejects_missing_secrets_from_environment.rs");
include!("tests/chunks/runtime_options_resolves_a_relative_module_path.rs");
include!("tests/chunks/runtime_options_secrets_file_parse_time_modes.rs");
include!("tests/chunks/runtime_options_loads_auth_users_without_a_secrets_file.rs");
include!("tests/chunks/sanitize_module_identifier_preserves_clean_input.rs");
include!("tests/chunks/sanitize_module_identifier_replaces_control_characters.rs");
include!("tests/chunks/version_flag_renders_report.rs");
// Daemon detach tests
include!("tests/chunks/help_text_documents_detach_flags.rs");
include!("tests/chunks/parse_args_passes_detach_flags_to_remainder.rs");
include!("tests/chunks/run_daemon_no_detach_serves_connection.rs");
include!("tests/chunks/runtime_options_detach_combines_with_other_options.rs");
include!("tests/chunks/runtime_options_detach_default_matches_platform.rs");
include!("tests/chunks/runtime_options_detach_enables_detach.rs");
include!("tests/chunks/runtime_options_detach_parsed_default_matches_platform.rs");
include!("tests/chunks/runtime_options_last_detach_flag_wins.rs");
include!("tests/chunks/runtime_options_no_detach_disables_detach.rs");
// Daemon safe-links + copy-links push integration tests
include!("tests/chunks/daemon_safe_links_copy_links_push.rs");
include!("tests/chunks/daemon_serves_other_modules_when_one_needs_root.rs");
// Daemon Unicode emoji filename roundtrip test
include!("tests/chunks/daemon_unicode_emoji_filenames.rs");
// Daemon xattr preservation push test
include!("tests/chunks/daemon_xattr_push.rs");
// Daemon `fake super = yes` module directive end-to-end test
include!("tests/chunks/daemon_fake_super_module_push.rs");
include!("tests/chunks/daemon_fake_super_symlink_round_trip.rs");
include!("tests/chunks/daemon_fake_super_corrupt_stat.rs");
include!("tests/chunks/daemon_fake_super_caps_xx.rs");
// Daemon ACL push end-to-end test
include!("tests/chunks/daemon_acl_push.rs");
// Daemon INC_RECURSE push end-to-end test
include!("tests/chunks/daemon_inc_recurse_push.rs");
// Daemon checksum mode push end-to-end test
include!("tests/chunks/daemon_checksum_push.rs");
// Daemon compress push end-to-end test
include!("tests/chunks/daemon_compress_push.rs");
// Daemon compress pull goodbye-drain regression
include!("tests/chunks/daemon_compress_pull_drains_peer_goodbye.rs");
// Default daemon pull with SEND_ZC compiled in stays byte-identical
include!("tests/chunks/daemon_pull_default_send_zc_byte_identical.rs");
// Daemon delete push end-to-end test
include!("tests/chunks/daemon_delete_push.rs");
// Daemon delete push NDX_DEL_STATS regression (upload direction)
include!("tests/chunks/daemon_delete_push_emits_stats.rs");
// Daemon delete pull NDX_DEL_STATS regression (pull direction)
include!("tests/chunks/daemon_delete_pull_emits_stats.rs");
// Daemon inplace push end-to-end test
include!("tests/chunks/daemon_inplace_push.rs");
include!("tests/chunks/daemon_module_temp_dir_push.rs");
include!("tests/chunks/daemon_receiver_prefork_trailer.rs");
// Daemon push/pull lifecycle end-to-end tests
include!("tests/chunks/daemon_push_pull_lifecycle.rs");
