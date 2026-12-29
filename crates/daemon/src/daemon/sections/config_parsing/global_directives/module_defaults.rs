// Global-section P_LOCAL parameter defaults.
//
// Holds the default values for per-module (P_LOCAL) parameters that appear in
// the global section and are inherited by every module that does not override
// them.

/// Default values for P_LOCAL module parameters set in the global section.
///
/// upstream: loadparm.c - when a P_LOCAL parameter appears in the global
/// section, it sets the default value (`def_ptr`) that all subsequently
/// parsed modules inherit via `init_section()` / `copy_section()`.
///
/// For the string parameters `Some(None)` (or `Some(vec![])` for the rule
/// lists) is an explicit empty value: loadparm.c:385-388 `string_set()`
/// stores `""`, which is set, so it replaces the built-in default and an
/// earlier global value alike.
#[derive(Clone, Default)]
struct GlobalModuleDefaults {
    exclude: Option<Vec<String>>,
    include: Option<Vec<String>>,
    filter: Option<Vec<String>>,
    max_verbosity: Option<i32>,
    transfer_logging: Option<bool>,
    log_format: Option<String>,
    log_file: Option<Option<PathBuf>>,
    hosts_allow: Option<Vec<HostPattern>>,
    hosts_deny: Option<Vec<HostPattern>>,
    timeout: Option<Option<NonZeroU64>>,
    dont_compress: Option<Option<String>>,
    read_only: Option<bool>,
    write_only: Option<bool>,
    listable: Option<bool>,
    munge_symlinks: Option<Option<bool>>,
    numeric_ids: Option<Option<bool>>,
    fake_super: Option<bool>,
    insecure_links: Option<bool>,
    parallel_delta_scan: Option<bool>,
    max_connections: Option<MaxConnections>,
    ignore_errors: Option<bool>,
    ignore_nonreadable: Option<bool>,
    strict_modes: Option<bool>,
    use_pam: Option<bool>,
    forward_lookup: Option<bool>,
    reverse_lookup: Option<bool>,
    syslog_tag: Option<String>,
    syslog_facility: Option<String>,
    open_noatime: Option<Option<bool>>,
    exclude_from: Option<Option<PathBuf>>,
    include_from: Option<Option<PathBuf>>,
    comment: Option<Option<String>>,
    early_exec: Option<Option<String>>,
    pre_xfer_exec: Option<Option<String>>,
    post_xfer_exec: Option<Option<String>>,
    name_converter: Option<Option<String>>,
    temp_dir: Option<Option<String>>,
    path: Option<PathBuf>,
    charset: Option<Option<String>>,
    /// Global-section default for the module `uid`.
    ///
    /// upstream: daemon-parm.txt `Locals:` - `uid`/`gid` are P_LOCAL. A value in
    /// the global section is the default `lp_uid(i)`/`lp_gid(i)` every module
    /// inherits (clientserver.c:873,884 read the per-module value). These are
    /// distinct from the P_GLOBAL `daemon uid`/`daemon gid` process-wide drop
    /// (clientserver.c:1593,1606 `lp_daemon_gid`/`lp_daemon_uid`).
    uid: Option<Option<Result<u32, String>>>,
    /// Global-section default for the module `gid`; see `uid`.
    gid: Option<Option<Result<GidSetting, String>>>,
    /// Global-section default for the module `auth users`.
    ///
    /// upstream: daemon-parm.txt:20 marks `auth users` P_LOCAL, so a
    /// global-section `auth users` becomes every module's default via loadparm.c
    /// init_section()/copy_section(). authenticate.c:352 auth_server() then reads
    /// lp_auth_users(module) and requires authentication whenever it is non-empty,
    /// so a module inheriting the default authenticates like one with its own list.
    auth_users: Option<Vec<AuthUser>>,
    /// Global-section default for the module `auth digest`.
    ///
    /// upstream: daemon-parm.txt:19 marks `auth digest` P_LOCAL, so a global
    /// value is every module's default by the same init_section()/copy_section()
    /// route as `auth users` above.
    auth_digest: Option<Option<String>>,
    secrets_file: Option<Option<PathBuf>>,
    incoming_chmod: Option<Option<String>>,
    outgoing_chmod: Option<Option<String>>,
    refuse_options: Option<Vec<String>>,
    /// Global-section assignments of the typed parameters whose value waits
    /// for a connection.
    deferred: DeferredAssignments,
    /// The global `lock file` when it holds a `%VAR%` reference.
    lock_file_template: Option<PathBuf>,
}

impl GlobalModuleDefaults {
    /// Builds the P_LOCAL defaults a module section finalizes against, given
    /// the globals in force when its `[name]` header was read (`snapshot`) and
    /// the globals in force once the whole config has been parsed (`latest`).
    ///
    /// upstream: loadparm.c:397-401 init_section() copies `Vars.l` into the new
    /// section, and loadparm.c:350-351 `FN_LOCAL_STRING(fn, val)` expands to
    /// `if (LP_SNUM_OK(i) && iSECTION(i).val) RETURN_EXPANDED(iSECTION(i).val)
    /// else RETURN_EXPANDED(Vars.l.val)`. clientserver.c:777 `rsync_module()` calls it only
    /// when a client selects the module - long after `lp_load()` finished. So
    /// a string-typed P_LOCAL parameter whose default is NULL takes the copied
    /// value when there is one, and the final global value only when there is
    /// not. A string whose built-in default is non-NULL (`dont compress`,
    /// `log format`, `syslog tag`) always has a copied value, as do the
    /// `FN_LOCAL_BOOL`/`FN_LOCAL_INTEGER` ones (loadparm.c:354-359): those keep
    /// creation-time semantics.
    fn resolve(snapshot: &Self, latest: &Self) -> Self {
        fn copied_or_latest<T: Clone>(copied: Option<&T>, latest: Option<&T>) -> Option<T> {
            copied.or(latest).cloned()
        }
        Self {
            // FN_LOCAL_STRING with a NULL default.
            exclude: copied_or_latest(snapshot.exclude.as_ref(), latest.exclude.as_ref()),
            include: copied_or_latest(snapshot.include.as_ref(), latest.include.as_ref()),
            filter: copied_or_latest(snapshot.filter.as_ref(), latest.filter.as_ref()),
            log_file: copied_or_latest(snapshot.log_file.as_ref(), latest.log_file.as_ref()),
            hosts_allow: copied_or_latest(
                snapshot.hosts_allow.as_ref(),
                latest.hosts_allow.as_ref(),
            ),
            hosts_deny: copied_or_latest(snapshot.hosts_deny.as_ref(), latest.hosts_deny.as_ref()),
            exclude_from: copied_or_latest(
                snapshot.exclude_from.as_ref(),
                latest.exclude_from.as_ref(),
            ),
            include_from: copied_or_latest(
                snapshot.include_from.as_ref(),
                latest.include_from.as_ref(),
            ),
            comment: copied_or_latest(snapshot.comment.as_ref(), latest.comment.as_ref()),
            early_exec: copied_or_latest(snapshot.early_exec.as_ref(), latest.early_exec.as_ref()),
            pre_xfer_exec: copied_or_latest(
                snapshot.pre_xfer_exec.as_ref(),
                latest.pre_xfer_exec.as_ref(),
            ),
            post_xfer_exec: copied_or_latest(
                snapshot.post_xfer_exec.as_ref(),
                latest.post_xfer_exec.as_ref(),
            ),
            name_converter: copied_or_latest(
                snapshot.name_converter.as_ref(),
                latest.name_converter.as_ref(),
            ),
            temp_dir: copied_or_latest(snapshot.temp_dir.as_ref(), latest.temp_dir.as_ref()),
            path: copied_or_latest(snapshot.path.as_ref(), latest.path.as_ref()),
            charset: copied_or_latest(snapshot.charset.as_ref(), latest.charset.as_ref()),
            uid: copied_or_latest(snapshot.uid.as_ref(), latest.uid.as_ref()),
            gid: copied_or_latest(snapshot.gid.as_ref(), latest.gid.as_ref()),
            auth_users: copied_or_latest(snapshot.auth_users.as_ref(), latest.auth_users.as_ref()),
            auth_digest: copied_or_latest(
                snapshot.auth_digest.as_ref(),
                latest.auth_digest.as_ref(),
            ),
            secrets_file: copied_or_latest(
                snapshot.secrets_file.as_ref(),
                latest.secrets_file.as_ref(),
            ),
            incoming_chmod: copied_or_latest(
                snapshot.incoming_chmod.as_ref(),
                latest.incoming_chmod.as_ref(),
            ),
            outgoing_chmod: copied_or_latest(
                snapshot.outgoing_chmod.as_ref(),
                latest.outgoing_chmod.as_ref(),
            ),
            refuse_options: copied_or_latest(
                snapshot.refuse_options.as_ref(),
                latest.refuse_options.as_ref(),
            ),
            deferred: snapshot.deferred.clone().or(&latest.deferred),
            // `lock file` has a non-NULL built-in default, so a section keeps
            // the value copied at its creation.
            lock_file_template: snapshot.lock_file_template.clone(),
            // FN_LOCAL_STRING with a non-NULL built-in default.
            log_format: snapshot.log_format.clone(),
            dont_compress: snapshot.dont_compress.clone(),
            syslog_tag: snapshot.syslog_tag.clone(),
            // Creation-time (FN_LOCAL_BOOL / FN_LOCAL_INTEGER).
            max_verbosity: snapshot.max_verbosity,
            transfer_logging: snapshot.transfer_logging,
            timeout: snapshot.timeout,
            read_only: snapshot.read_only,
            write_only: snapshot.write_only,
            listable: snapshot.listable,
            munge_symlinks: snapshot.munge_symlinks,
            numeric_ids: snapshot.numeric_ids,
            fake_super: snapshot.fake_super,
            insecure_links: snapshot.insecure_links,
            parallel_delta_scan: snapshot.parallel_delta_scan,
            max_connections: snapshot.max_connections,
            ignore_errors: snapshot.ignore_errors,
            ignore_nonreadable: snapshot.ignore_nonreadable,
            strict_modes: snapshot.strict_modes,
            use_pam: snapshot.use_pam,
            forward_lookup: snapshot.forward_lookup,
            reverse_lookup: snapshot.reverse_lookup,
            syslog_facility: snapshot.syslog_facility.clone(),
            open_noatime: snapshot.open_noatime,
        }
    }
}
