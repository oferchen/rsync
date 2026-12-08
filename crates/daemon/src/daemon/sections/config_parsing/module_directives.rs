// Per-module directive parsing.
//
// Handles the `key = value` directives found inside `[module]` sections of
// rsyncd.conf. Each recognized key is dispatched to the corresponding setter
// on `ModuleDefinitionBuilder`.

/// Public config keys of the daemon parameters upstream classifies `P_GLOBAL`.
///
/// These are only valid in the global section (before the first `[module]`
/// header). The list mirrors the `Globals:` block of upstream
/// `daemon-parm.txt`; each entry is the `parm_table` label (the parameter's
/// public name with underscores rendered as spaces).
///
/// upstream: daemon-parm.txt `Globals:` - `parm_table[]` marks each of these
/// `P_GLOBAL` (loadparm.c `parm_class`). Everything else is `P_LOCAL` and may
/// be set per-module.
///
/// Entries are stored in the whitespace-folded, lowercase form produced by
/// `normalize_param_name`, since `is_global_only_directive` is queried with an
/// already-normalized key. Multi-word names (`daemon chroot`, `motd file`, ...)
/// must appear without spaces or they would never match, and such a directive in
/// a module section would fall through to the generic unknown-directive warning
/// instead of the specific "Global parameter ... found in module section!" path.
const GLOBAL_ONLY_DIRECTIVES: &[&str] = &[
    "address",
    "daemonchroot",
    "daemongid",
    "daemonuid",
    "motdfile",
    "pidfile",
    "socketoptions",
    "listenbacklog",
    "port",
    "proxyprotocol",
    "proxyprotocolhosts",
];

/// Returns `true` when `key` names an upstream `P_GLOBAL` parameter that is
/// valid only in the global section (see [`GLOBAL_ONLY_DIRECTIVES`]).
fn is_global_only_directive(key: &str) -> bool {
    GLOBAL_ONLY_DIRECTIVES.contains(&key)
}

/// Stores a `filter`/`exclude`/`include` value as its single rule string; an
/// empty value is no rule at all.
fn rule_value(value: &str) -> Vec<String> {
    if value.is_empty() {
        Vec::new()
    } else {
        vec![value.to_owned()]
    }
}

/// Returns `value` unless it is empty. An empty string value is still a set
/// value (loadparm.c:382-385 `string_set()` stores `""`), so callers store
/// the `None` this returns as an explicit override, not as "unset".
fn non_empty(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

/// Applies a single per-module directive to the builder.
///
/// Unknown keys are accepted here; the parser already reported them.
///
/// # Errors
///
/// Returns an error when a value cannot be parsed, or when an oc-only QUIC
/// identity directive appears in a module section.
fn apply_module_directive(
    builder: &mut ModuleDefinitionBuilder,
    key: &str,
    value: &str,
    path: &Path,
    line_number: usize,
) -> Result<(), DaemonError> {
    if let Some(param) = DeferredParam::from_key(key)
        && builder.defer(param, value)
    {
        return Ok(());
    }
    match key {
        // upstream: daemon-parm.txt `STRING name` (P_LOCAL) - a `name` line
        // overwrites the section's own name, which is what lp_number() looks a
        // module up by and what the listing prints (clientserver.c:1381).
        "name" => value.clone_into(&mut builder.name),
        // upstream: an empty P_PATH stores "", which rsync_module() refuses
        // when the module is selected (clientserver.c:877-881).
        "path" => builder.set_path(PathBuf::from(strip_trailing_slashes(value))),
        "comment" => {
            let comment = if value.is_empty() {
                None
            } else {
                // upstream: clientserver.c:1390 - read only by the listing,
                // before any connection variable is set.
                Some(expand_environment_vars(value))
            };
            builder.set_comment(comment);
        }
        "hostsallow" => {
            let patterns = parse_host_list(value);
            builder.set_hosts_allow(patterns);
        }
        "hostsdeny" => {
            let patterns = parse_host_list(value);
            builder.set_hosts_deny(patterns);
        }
        // upstream: authenticate.c:297-298 - an empty `auth users` lets anyone
        // in; as a P_LOCAL value it also clears an inherited global list.
        "authusers" => builder.set_auth_users(parse_auth_user_list(value)),
        "authdigest" => {
            builder.set_auth_digest(value);
        }
        // upstream: authenticate.c:131-159 check_secret() opens the file when a
        // client authenticates, so a missing or unusable file fails only that
        // authentication. An empty value is stored as "" and overrides a global
        // `secrets file`, so every login fails with "no secrets file"
        // (authenticate.c:149-150).
        "secretsfile" if value.is_empty() => builder.secrets_file = Some(None),
        "secretsfile" => builder.set_secrets_file(daemon_parameter_path(value)),
        // upstream: an empty P_STRING stores "", which refuses nothing.
        "refuseoptions" if value.is_empty() => builder.refuse_options = Some(Vec::new()),
        "refuseoptions" => {
            builder.set_refuse_options(parse_refuse_option_list(value));
        }
        "readonly" => {
            if let Some(parsed) =
                apply_boolean_directive(value, false, "read only", path, line_number)
            {
                builder.set_read_only(parsed);
            }
        }
        "writeonly" => {
            if let Some(parsed) =
                apply_boolean_directive(value, false, "write only", path, line_number)
            {
                builder.set_write_only(parsed);
            }
        }
        "usechroot" => {
            if let Some(parsed) = apply_bool3_directive(value, "use chroot", path, line_number) {
                builder.set_use_chroot(parsed);
            }
        }
        "numericids" => {
            if let Some(parsed) = apply_bool3_directive(value, "numeric ids", path, line_number) {
                builder.set_numeric_ids(parsed);
            }
        }
        "list" => {
            if let Some(parsed) = apply_boolean_directive(value, false, "list", path, line_number) {
                builder.set_listable(parsed);
            }
        }
        "fakesuper" => {
            if let Some(parsed) =
                apply_boolean_directive(value, false, "fake super", path, line_number)
            {
                builder.set_fake_super(parsed);
            }
        }
        "paralleldeltascan" => {
            if let Some(parsed) =
                apply_boolean_directive(value, false, "parallel delta scan", path, line_number)
            {
                builder.set_parallel_delta_scan(parsed);
            }
        }
        "insecurelinks" => {
            if let Some(parsed) =
                apply_boolean_directive(value, false, "insecure links", path, line_number)
            {
                builder.set_insecure_links(parsed);
            }
        }
        "mungesymlinks" => {
            if let Some(parsed) = apply_bool3_directive(value, "munge symlinks", path, line_number)
            {
                builder.set_munge_symlinks(parsed);
            }
        }
        // upstream: clientserver.c:837 and :848 - an empty `uid`/`gid` means
        // the default (`*lp_uid(i) ? ... : am_root ? NOBODY_USER : NULL`), and
        // as a stored "" it overrides a global `uid`/`gid` (loadparm.c:347-348).
        "uid" if value.is_empty() => builder.uid = Some(None),
        "gid" if value.is_empty() => builder.gid = Some(None),
        // upstream: clientserver.c:837-874 resolves the names when a client
        // selects the module, so a value that does not resolve now is kept
        // and refuses only that module.
        "uid" => builder.set_uid(parse_uid_setting(value).ok_or_else(|| value.to_owned())),
        "gid" => builder.set_gid(parse_gid_setting(value).map_err(|_| rejected_gid_token(value))),
        "timeout" => {
            let timeout = parse_timeout_seconds(value).ok_or_else(|| {
                config_parse_error(path, line_number, format!("invalid timeout '{value}'"))
            })?;
            builder.set_timeout(timeout);
        }
        "maxconnections" => {
            let max = parse_max_connections_directive(value).ok_or_else(|| {
                config_parse_error(
                    path,
                    line_number,
                    format!("invalid max connections value '{value}'"),
                )
            })?;
            builder.set_max_connections(max);
        }
        "incomingchmod" => {
            builder.set_incoming_chmod((!value.is_empty()).then(|| value.to_owned()));
        }
        "outgoingchmod" => {
            builder.set_outgoing_chmod((!value.is_empty()).then(|| value.to_owned()));
        }
        "maxverbosity" => {
            let parsed = parse_atoi(value);
            builder.set_max_verbosity(parsed);
        }
        "ignoreerrors" => {
            if let Some(parsed) =
                apply_boolean_directive(value, false, "ignore errors", path, line_number)
            {
                builder.set_ignore_errors(parsed);
            }
        }
        "ignorenonreadable" => {
            if let Some(parsed) =
                apply_boolean_directive(value, false, "ignore nonreadable", path, line_number)
            {
                builder.set_ignore_nonreadable(parsed);
            }
        }
        "transferlogging" => {
            if let Some(parsed) =
                apply_boolean_directive(value, false, "transfer logging", path, line_number)
            {
                builder.set_transfer_logging(parsed);
            }
        }
        // upstream: log.c:871 - an empty format writes no per-file rows
        // (`deleting` lines still go out); it is not the built-in default.
        "logformat" => builder.set_log_format(Some(value.to_owned())),
        // upstream: an empty value overrides a global `log file`; log.c:225-228
        // log_init() then logs the module through syslog.
        "logfile" if value.is_empty() => builder.log_file = Some(None),
        "logfile" => builder.set_log_file(daemon_parameter_path(value)),
        "dontcompress" => {
            let patterns = if value.is_empty() {
                None
            } else {
                Some(value.to_owned())
            };
            builder.set_dont_compress(patterns);
        }
        "earlyexec" => {
            let cmd = if value.is_empty() {
                None
            } else {
                Some(value.to_owned())
            };
            builder.set_early_exec(cmd);
        }
        "pre-xferexec" => {
            let cmd = if value.is_empty() {
                None
            } else {
                Some(value.to_owned())
            };
            builder.set_pre_xfer_exec(cmd);
        }
        "post-xferexec" => {
            let cmd = if value.is_empty() {
                None
            } else {
                Some(value.to_owned())
            };
            builder.set_post_xfer_exec(cmd);
        }
        "nameconverter" => {
            let cmd = if value.is_empty() {
                None
            } else {
                Some(value.to_owned())
            };
            builder.set_name_converter(cmd);
        }
        "tempdir" => {
            let dir = if value.is_empty() {
                None
            } else {
                Some(strip_trailing_slashes(value))
            };
            builder.set_temp_dir(dir);
        }
        "charset" => {
            let cs = if value.is_empty() {
                None
            } else {
                Some(value.to_owned())
            };
            builder.set_charset(cs);
        }
        "forwardlookup" => {
            if let Some(parsed) =
                apply_boolean_directive(value, false, "forward lookup", path, line_number)
            {
                builder.set_forward_lookup(parsed);
            }
        }
        "strictmodes" => {
            if let Some(parsed) =
                apply_boolean_directive(value, false, "strict modes", path, line_number)
            {
                builder.set_strict_modes(parsed);
            }
        }
        "opennoatime" => {
            if let Some(parsed) = apply_bool3_directive(value, "open noatime", path, line_number) {
                builder.set_open_noatime(parsed);
            }
        }
        // upstream: daemon-parm.txt - `exclude_from` STRING, default NULL.
        // Loaded via parse_filter_file() in clientserver.c:934-951, which opens
        // the stored value as given: a relative path resolves against the
        // daemon's working directory at read time (pre-change_dir, so the
        // launch cwd), never against the config file's directory. See
        // `daemon_parameter_path` for the storage rule.
        "excludefrom" if value.is_empty() => builder.exclude_from = Some(None),
        "excludefrom" => builder.set_exclude_from(daemon_parameter_path(value)),
        // upstream: daemon-parm.txt - `include_from` STRING, default NULL.
        // Same storage rule as `exclude from` above: the value is kept
        // verbatim and resolved at read time against the daemon's cwd.
        "includefrom" if value.is_empty() => builder.include_from = Some(None),
        "includefrom" => builder.set_include_from(daemon_parameter_path(value)),
        // upstream: daemon-parm.txt:27 - `filter` STRING, P_LOCAL. Last-wins like
        // every other directive: `do_parameter()` reaches `string_set()`, which
        // overwrites the previous value
        // (loadparm.c:571-573), so a second `filter` line REPLACES the first.
        // It does not extend it - a value carrying several rules says so with
        // whitespace inside that one value. An empty value is stored as "" and
        // clears the global rules, since clientserver.c:937-956 parses only the
        // module's own value.
        "filter" => builder.set_filter(rule_value(value)),
        // upstream: daemon-parm.txt:25 - `exclude` STRING, P_LOCAL.
        "exclude" => builder.set_exclude(rule_value(value)),
        // upstream: daemon-parm.txt:31 - `include` STRING, P_LOCAL.
        "include" => builder.set_include(rule_value(value)),
        // upstream: daemon-parm.txt:63 `reverse_lookup` BOOL, P_LOCAL. Consumed
        // per-module at clientserver.c:768 `lp_reverse_lookup(i)`.
        "reverselookup" => {
            if let Some(parsed) =
                apply_boolean_directive(value, false, "reverse lookup", path, line_number)
            {
                builder.set_reverse_lookup(parsed);
            }
        }
        // upstream: daemon-parm.txt:34 `lock_file` STRING, P_LOCAL. Consumed
        // per-module at clientserver.c:791 `claim_connection(lp_lock_file(i), ...)`.
        // An empty value is stored as "" and, being non-NULL, wins over the
        // global value (loadparm.c:347 FN_LOCAL_STRING), so a limited module
        // then fails to open its lock file.
        "lockfile" => builder.set_lock_file(daemon_parameter_path(value)),
        // upstream: daemon-parm.txt:44 `syslog_tag` (STRING, P_LOCAL). Consumed
        // per-module at log.c:152 `openlog(lp_syslog_tag(module_id), ...)`.
        // An empty value is kept as "", not replaced by the global tag.
        "syslogtag" => builder.set_syslog_tag(value.to_owned()),
        // upstream: daemon-parm.txt:54 `syslog_facility` (ENUM, P_LOCAL). Consumed
        // per-module at log.c:152 `openlog(..., lp_syslog_facility(module_id))`.
        "syslogfacility" => {
            // upstream: loadparm.c:575-586 `case P_ENUM` - a name that matches a
            // facility is stored canonically; an unrecognised name that parses as
            // a positive integer (`atoi(value) > 0`) is stored as that raw
            // numeric facility; any other unrecognised name leaves the inherited
            // value unchanged (no config error).
            if let Some(canonical) = logging_sink::canonical_syslog_facility(value) {
                builder.set_syslog_facility(canonical.to_owned());
            } else if parse_atoi(value) > 0 {
                builder.set_syslog_facility(parse_atoi(value).to_string());
            }
        }
        // oc extension (docs/design/quic-transport-policy.md, decision A): the
        // QUIC listener presents one certificate on a socket shared by every
        // module, so a per-module `quic cert file` / `quic key file` cannot be
        // honoured. Unlike upstream's P_GLOBAL directives - which loadparm.c
        // merely reports and ignores in a module section - a misplaced identity
        // directive is a hard config error: silently dropping it would leave the
        // operator believing a certificate they named is in force. Reuse the
        // shared `config_parse_error` surface every other directive uses.
        #[cfg(feature = "quic")]
        "quiccertfile" | "quickeyfile" | "quicclientcafile" | "quicport" | "quicretry"
        | "quicaddress" => {
            let directive = match key {
                "quiccertfile" => "quic cert file",
                "quickeyfile" => "quic key file",
                "quicclientcafile" => "quic client ca file",
                "quicport" => "quic port",
                "quicretry" => "quic retry",
                _ => "quic address",
            };
            return Err(config_parse_error(
                path,
                line_number,
                format!(
                    "'{directive}' is a global-only directive and cannot appear in a module section"
                ),
            ));
        }
        _ if is_global_only_directive(key) => {
            // upstream: loadparm.c:517-520 do_parameter() - a known P_GLOBAL parameter
            // that appears inside a module section is reported and ignored,
            // never applied to the module (loadparm.c: "Global parameter %s
            // found in module section!").
            eprintln!("Global parameter {key} found in module section!");
        }
        // Every other name is not a daemon parameter; the parser reported
        // and skipped it before dispatching (`report_unknown_parameter`).
        _ => {}
    }
    Ok(())
}
