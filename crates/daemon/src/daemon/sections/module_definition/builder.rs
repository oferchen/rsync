/// Builder for constructing validated `ModuleDefinition` instances.
///
/// Accumulates per-module directives from `rsyncd.conf` and produces a
/// `ModuleDefinition` via [`finish`](Self::finish). A directive repeated inside
/// one module section overwrites the value the earlier occurrence stored, so the
/// last assignment wins.
///
/// A string parameter held as `Option<Option<T>>` is `None` while the module
/// never set it and `Some(None)` once an empty value was given. upstream stores
/// that empty value as `""`, which `FN_LOCAL_STRING` returns in preference to
/// the global one (loadparm.c:350-351), so an empty module value overrides the
/// inherited default instead of falling back to it.
///
/// upstream: loadparm.c:516 do_parameter() - per-module parameter storage.
struct ModuleDefinitionBuilder {
    name: String,
    path: Option<PathBuf>,
    comment: Option<Option<String>>,
    hosts_allow: Option<Vec<HostPattern>>,
    hosts_deny: Option<Vec<HostPattern>>,
    auth_users: Option<Vec<AuthUser>>,
    auth_digest: Option<Option<String>>,
    secrets_file: Option<Option<PathBuf>>,
    declaration_line: usize,
    refuse_options: Option<Vec<String>>,
    read_only: Option<bool>,
    write_only: Option<bool>,
    numeric_ids: Option<Option<bool>>,
    /// `Err` holds a value that did not resolve; see `UnresolvedId`.
    uid: Option<Option<Result<u32, String>>>,
    /// `Err` holds the rejected token; see `UnresolvedId`.
    gid: Option<Option<Result<GidSetting, String>>>,
    timeout: Option<Option<NonZeroU64>>,
    listable: Option<bool>,
    use_chroot: Option<Option<bool>>,
    max_connections: Option<MaxConnections>,
    incoming_chmod: Option<Option<String>>,
    outgoing_chmod: Option<Option<String>>,
    fake_super: Option<bool>,
    insecure_links: Option<bool>,
    parallel_delta_scan: Option<bool>,
    munge_symlinks: Option<Option<bool>>,
    max_verbosity: Option<i32>,
    ignore_errors: Option<bool>,
    ignore_nonreadable: Option<bool>,
    transfer_logging: Option<bool>,
    log_format: Option<Option<String>>,
    dont_compress: Option<Option<String>>,
    early_exec: Option<Option<String>>,
    pre_xfer_exec: Option<Option<String>>,
    post_xfer_exec: Option<Option<String>>,
    name_converter: Option<Option<String>>,
    temp_dir: Option<Option<String>>,
    charset: Option<Option<String>>,
    forward_lookup: Option<bool>,
    strict_modes: Option<bool>,
    use_pam: Option<bool>,
    exclude_from: Option<Option<PathBuf>>,
    include_from: Option<Option<PathBuf>>,
    open_noatime: Option<Option<bool>>,
    log_file: Option<Option<PathBuf>>,
    reverse_lookup: Option<bool>,
    lock_file: Option<PathBuf>,
    syslog_tag: Option<String>,
    syslog_facility: Option<String>,
    /// Direct filter rules for this module; `Some(vec![])` is an empty value
    /// that clears the inherited global rules.
    ///
    /// upstream: daemon-parm.txt:27 `filter` STRING, P_LOCAL.
    filter: Option<Vec<String>>,
    /// Direct exclude rules for this module; `Some(vec![])` is an empty value
    /// that clears the inherited global rules.
    ///
    /// upstream: daemon-parm.txt:25 `exclude` STRING, P_LOCAL.
    exclude: Option<Vec<String>>,
    /// Direct include rules for this module; `Some(vec![])` is an empty value
    /// that clears the inherited global rules.
    ///
    /// upstream: daemon-parm.txt:31 `include` STRING, P_LOCAL.
    include: Option<Vec<String>>,
    /// Assignments of the typed parameters whose value waits for a connection.
    deferred: DeferredAssignments,
}

impl ModuleDefinitionBuilder {
    const fn new(name: String, line: usize) -> Self {
        Self {
            name,
            path: None,
            comment: None,
            hosts_allow: None,
            hosts_deny: None,
            auth_users: None,
            auth_digest: None,
            secrets_file: None,
            declaration_line: line,
            refuse_options: None,
            read_only: None,
            write_only: None,
            numeric_ids: None,
            uid: None,
            gid: None,
            timeout: None,
            listable: None,
            use_chroot: None,
            max_connections: None,
            incoming_chmod: None,
            outgoing_chmod: None,
            fake_super: None,
            insecure_links: None,
            parallel_delta_scan: None,
            munge_symlinks: None,
            max_verbosity: None,
            ignore_errors: None,
            ignore_nonreadable: None,
            transfer_logging: None,
            log_format: None,
            dont_compress: None,
            early_exec: None,
            pre_xfer_exec: None,
            post_xfer_exec: None,
            name_converter: None,
            temp_dir: None,
            charset: None,
            forward_lookup: None,
            strict_modes: None,
            use_pam: None,
            exclude_from: None,
            include_from: None,
            open_noatime: None,
            log_file: None,
            reverse_lookup: None,
            lock_file: None,
            syslog_tag: None,
            syslog_facility: None,
            filter: None,
            exclude: None,
            include: None,
            deferred: DeferredAssignments::new(),
        }
    }

    /// Records an assignment of a [`DeferredParam`], returning `true` when the
    /// value holds a `%VAR%` reference and so must not be parsed yet.
    ///
    /// A deferred value replaces whatever the section stored for the parameter
    /// before, keeping the directive last-wins.
    fn defer(&mut self, param: DeferredParam, value: &str) -> bool {
        let deferred = self.deferred.record(param, value);
        if deferred {
            match param {
                DeferredParam::HostsAllow => self.hosts_allow = None,
                DeferredParam::HostsDeny => self.hosts_deny = None,
                DeferredParam::AuthUsers => self.auth_users = None,
                DeferredParam::Uid => self.uid = None,
                DeferredParam::Gid => self.gid = None,
                DeferredParam::RefuseOptions => self.refuse_options = None,
            }
        }
        deferred
    }
}
