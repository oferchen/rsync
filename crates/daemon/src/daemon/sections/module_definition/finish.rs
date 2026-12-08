// Validation and finalization of `ModuleDefinitionBuilder`.
//
// Converts accumulated builder state into a validated `ModuleDefinition`,
// applying defaults for unset fields and enforcing cross-field constraints
// (e.g., `auth users` requires `secrets file`).

/// Reports whether a configured module `path` is already absolute in upstream's
/// sense, so it must be served verbatim rather than resolved against the
/// current directory.
///
/// upstream: `normalize_path()` (util1.c:1500-1521) branches on the LEADING
/// BYTE - `if (*path != '/')` - and only then joins onto `curr_dir`. That is a
/// property of how the operator spelled the path in rsyncd.conf, not of the
/// host platform.
///
/// ⚠ Deliberately [`Path::has_root`], NOT [`Path::is_absolute`]. On Windows
/// `is_absolute()` additionally demands a drive prefix, so it reports `false`
/// for `/srv/docs` - the ordinary spelling in every rsyncd.conf - and the
/// caller would then join an already-absolute module path onto the current
/// directory, yielding `D:\srv\docs`. `has_root()` is exactly upstream's test
/// on Unix and keeps a rooted POSIX path verbatim on Windows, while still
/// classifying a genuinely relative `data/docs` as relative.
fn module_path_is_absolute(path: &Path) -> bool {
    path.has_root()
}

/// Built-in `dont compress` suffix list a daemon module inherits when neither
/// the module nor the global section sets the directive.
///
/// Copied verbatim from upstream's generated `default-dont-compress.h`
/// (`#define DEFAULT_DONT_COMPRESS`), which loadparm.c:46 includes and installs
/// as the default value of the `dont compress` parameter (`lp_dont_compress`).
/// The list itself is authored in `rsync.1.md` and extracted by
/// `define-from-md.awk`. Only a bare `*` collapses the whole compression stream
/// (token.c:213-218 init_set_compression()); the per-suffix lookup in
/// `set_compression` is compiled out (`#if 0`, token.c:246), so this default
/// list is a config-fidelity value with no per-file wire effect - a daemon
/// still compresses a `.gz` exactly as upstream 3.5.1 does.
const DEFAULT_DONT_COMPRESS: &str = "*.3g2 *.3gp *.7z *.aac *.ace *.apk *.avi *.bz2 *.deb \
*.dmg *.ear *.f4v *.flac *.flv *.gpg *.gz *.iso *.jar *.jpeg *.jpg *.lrz *.lz *.lz4 *.lzma \
*.lzo *.m1a *.m1v *.m2a *.m2ts *.m2v *.m4a *.m4b *.m4p *.m4r *.m4v *.mka *.mkv *.mov *.mp1 \
*.mp2 *.mp3 *.mp4 *.mpa *.mpeg *.mpg *.mpv *.mts *.odb *.odf *.odg *.odi *.odm *.odp *.ods \
*.odt *.oga *.ogg *.ogm *.ogv *.ogx *.opus *.otg *.oth *.otp *.ots *.ott *.oxt *.png *.qt \
*.rar *.rpm *.rz *.rzip *.spx *.squashfs *.sxc *.sxd *.sxg *.sxm *.sxw *.sz *.tbz *.tbz2 \
*.tgz *.tlz *.ts *.txz *.tzo *.vob *.war *.webm *.webp *.xz *.z *.zip *.zst";

impl ModuleDefinitionBuilder {
    /// Converts the accumulated builder state into a validated `ModuleDefinition`.
    ///
    /// Parameters not explicitly set on the module inherit from `defaults`,
    /// which captures P_LOCAL directives from the global section of rsyncd.conf.
    ///
    /// upstream: loadparm.c:394 `init_section()` copies the current global
    /// defaults (`Vars.l`) into each new module section. Per-module directives
    /// then override specific fields.
    fn finish(
        self,
        config_path: &Path,
        default_secrets: Option<&Path>,
        default_incoming_chmod: Option<&str>,
        default_outgoing_chmod: Option<&str>,
        default_use_chroot: Option<Option<bool>>,
        defaults: &GlobalModuleDefaults,
    ) -> Result<ModuleDefinition, DaemonError> {
        // upstream: a module with no path still loads; rsync_module() refuses
        // it with `@ERROR: no path setting.` when a client selects it
        // (clientserver.c:877-881). The empty path carries that state.
        let path = self
            .path
            .or_else(|| defaults.path.clone())
            .unwrap_or_default();

        // upstream: BOOL3 - a section's own `unset` wins over a copied value.
        let use_chroot_setting = self.use_chroot.or(default_use_chroot).flatten();
        let use_chroot = use_chroot_setting.unwrap_or(true);
        // upstream: clientserver.c:887 - `use_chroot < 0` means unset. Track
        // explicitness so a runtime chroot() failure can fall back to
        // no-chroot only when the operator did not demand it.
        let use_chroot_explicit = use_chroot_setting.is_some();

        // A relative module `path` is RESOLVED against the daemon's current
        // directory, never refused.
        //
        // upstream: `normalize_path` (util1.c:1500-1521) opens with
        // `if (*path != '/') { /* Make path absolute. */ ... }`, joining the
        // value onto `curr_dir` before cleaning it. `rsync_module()` routes
        // every module path through it on BOTH arms - the chroot arm at
        // clientserver.c:897-914 and the no-chroot arm at :915-918 - so neither
        // arm can observe a relative path by the time it chroots or serves.
        // There is no absolute-path requirement anywhere in upstream's config
        // parser; refusing here rejected a configuration upstream serves.
        //
        // Resolution runs on every platform and is not gated on `use chroot`,
        // because upstream normalizes both arms identically. Doing it here also
        // preserves the invariant the rest of the daemon relies on - that a
        // `ModuleDefinition::path` is absolute - rather than merely dropping a
        // check and letting a relative path travel further.
        //
        // The bare root `/` is already absolute and is preserved verbatim:
        // upstream loadparm.c:562-568 do_parameter() (P_PATH) strips trailing
        // slashes only while more than one byte remains, so `/` is kept as-is,
        // and clientserver.c serves from it both with and without chroot (the
        // chroot("/") is a no-op). See the upstream daemon-path-root-read
        // scenario.
        let path = if path.as_os_str().is_empty() || module_path_is_absolute(&path) {
            path
        } else {
            let current_dir = std::env::current_dir().map_err(|err| {
                config_parse_error(
                    config_path,
                    self.declaration_line,
                    format!(
                        "module '{}' has a relative 'path' and the current directory \
                         could not be read: {err}",
                        self.name
                    ),
                )
            })?;
            // upstream `normalize_path` does not stop at the join: it feeds the
            // result through `clean_fname(path, CFN_COLLAPSE_DOT_DOT_DIRS |
            // CFN_DROP_TRAILING_DOT_DIR)` (util1.c:1515), so `path = ./data`
            // becomes `<cwd>/data`, not `<cwd>/./data`. Joining alone would
            // leave the `.` in every derived path the module reports.
            filters::collapse_dot_dot_dirs(&current_dir.join(path))
        };

        // upstream: daemon-parm.txt:20 - `auth users` is P_LOCAL. A module with
        // no explicit list inherits the global-section default, so a global
        // `auth users` forces authentication on every module that lacks its own
        // (authenticate.c:291 auth_server() reads lp_auth_users). Mirrors
        // hosts_allow below.
        let auth_users = self
            .auth_users
            .or_else(|| defaults.auth_users.clone())
            .unwrap_or_default();
        // upstream: daemon-parm.txt:19 - `auth digest` is P_LOCAL, so a value in
        // the global section is the default for every module that does not set
        // its own, exactly like `auth users` above.
        let auth_digest = self.auth_digest.or_else(|| defaults.auth_digest.clone());
        // upstream: authenticate.c:148-150 check_secret() - a module that
        // requires authentication but has no secrets file is not a config
        // error; every login to it fails with "no secrets file". A module's
        // own empty `secrets file` is such a module even under a global one.
        let deferred = self.deferred.or(&defaults.deferred);
        let secrets_file =
            if auth_users.is_empty() && !deferred.is_deferred(DeferredParam::AuthUsers) {
                self.secrets_file.flatten()
            } else {
                self.secrets_file
                    .unwrap_or_else(|| default_secrets.map(Path::to_path_buf))
            };

        // upstream: daemon-parm.txt:25,27,31 - exclude/filter/include are STRING
        // P_LOCAL parameters.
        // In the global section they set defaults; per-module directives override
        // (not append to) the defaults, an empty one included.
        let exclude = self
            .exclude
            .or_else(|| defaults.exclude.clone())
            .unwrap_or_default();
        let include = self
            .include
            .or_else(|| defaults.include.clone())
            .unwrap_or_default();
        let filter = self
            .filter
            .or_else(|| defaults.filter.clone())
            .unwrap_or_default();

        // upstream: daemon-parm.txt:29-30 - hosts_allow/hosts_deny are STRING P_LOCAL
        // parameters with global defaults.
        let hosts_allow = self
            .hosts_allow
            .or_else(|| defaults.hosts_allow.clone())
            .unwrap_or_default();
        let hosts_deny = self
            .hosts_deny
            .or_else(|| defaults.hosts_deny.clone())
            .unwrap_or_default();

        // upstream: clientserver.c:837-874 resolves `uid` before `gid`, so a
        // `uid` that does not resolve is the one reported.
        // A deferred value supersedes every earlier one, the copied default
        // included, so an unresolved default must not be reported for it.
        let uid = if deferred.is_deferred(DeferredParam::Uid) {
            None
        } else {
            self.uid.unwrap_or_else(|| defaults.uid.clone().flatten())
        };
        let gid = if deferred.is_deferred(DeferredParam::Gid) {
            None
        } else {
            self.gid.unwrap_or_else(|| defaults.gid.clone().flatten())
        };
        let unresolved_id = match (&uid, &gid) {
            (Some(Err(name)), _) => Some(UnresolvedId::Uid(name.clone())),
            (_, Some(Err(token))) => Some(UnresolvedId::Gid(token.clone())),
            _ => None,
        };

        Ok(ModuleDefinition {
            // upstream: clientserver.c:1577 lp_number() and :1390 send_listing()
            // are the first reads of `name`, before any connection variable is
            // set, so only the daemon's own environment resolves a reference.
            name: expand_environment_vars(&self.name),
            path,
            comment: self
                .comment
                .unwrap_or_else(|| defaults.comment.clone().flatten()),
            hosts_allow,
            hosts_deny,
            auth_users,
            auth_digest,
            secrets_file,
            refuse_options: self.refuse_options.unwrap_or_default(),
            read_only: self.read_only.or(defaults.read_only).unwrap_or(true),
            write_only: self.write_only.or(defaults.write_only).unwrap_or(false),
            // upstream: clientserver.c:1292-1295 - `numeric ids` is a BOOL3
            // tri-state. Preserve the unset third state (`None`) so a chrooted
            // module with the directive unset can still be forced to numeric
            // ids at session setup; collapsing to `false` here loses that.
            numeric_ids: self.numeric_ids.or(defaults.numeric_ids).flatten(),
            // upstream: clientserver.c:837,844 read the per-module `lp_uid`/
            // `lp_gid`, which inherit the global-section default when the module
            // sets no explicit value (daemon-parm.txt marks both P_LOCAL).
            uid: uid.and_then(Result::ok),
            gid: gid.and_then(Result::ok),
            unresolved_id,
            timeout: self.timeout.or(defaults.timeout).unwrap_or(None),
            listable: self.listable.or(defaults.listable).unwrap_or(true),
            use_chroot,
            use_chroot_explicit,
            max_connections: self
                .max_connections
                .or(defaults.max_connections)
                .unwrap_or(MaxConnections::Unlimited),
            incoming_chmod: self
                .incoming_chmod
                .unwrap_or_else(|| default_incoming_chmod.map(str::to_string)),
            outgoing_chmod: self
                .outgoing_chmod
                .unwrap_or_else(|| default_outgoing_chmod.map(str::to_string)),
            fake_super: self.fake_super.or(defaults.fake_super).unwrap_or(false),
            parallel_delta_scan: self
                .parallel_delta_scan
                .or(defaults.parallel_delta_scan)
                .unwrap_or(false),
            insecure_links: self
                .insecure_links
                .or(defaults.insecure_links)
                .unwrap_or(false),
            munge_symlinks: self
                .munge_symlinks
                .or(defaults.munge_symlinks)
                .unwrap_or(None),
            pinned_sanitize_paths: None,
            max_verbosity: self.max_verbosity.or(defaults.max_verbosity).unwrap_or(1),
            ignore_errors: self
                .ignore_errors
                .or(defaults.ignore_errors)
                .unwrap_or(false),
            ignore_nonreadable: self
                .ignore_nonreadable
                .or(defaults.ignore_nonreadable)
                .unwrap_or(false),
            transfer_logging: self
                .transfer_logging
                .or(defaults.transfer_logging)
                .unwrap_or(false),
            log_format: self.log_format.unwrap_or_else(|| {
                defaults
                    .log_format
                    .clone()
                    .or_else(|| Some("%o %h [%a] %m (%u) %f %l".to_owned()))
            }),
            log_file: self
                .log_file
                .unwrap_or_else(|| defaults.log_file.clone().flatten()),
            // upstream: loadparm.c:46 seeds `dont compress` with the built-in
            // DEFAULT_DONT_COMPRESS list when neither the module nor the global
            // section sets it, so `lp_dont_compress(module_id)` is never empty.
            dont_compress: self
                .dont_compress
                .or_else(|| defaults.dont_compress.clone())
                .unwrap_or_else(|| Some(DEFAULT_DONT_COMPRESS.to_owned())),
            early_exec: self
                .early_exec
                .unwrap_or_else(|| defaults.early_exec.clone().flatten()),
            pre_xfer_exec: self
                .pre_xfer_exec
                .unwrap_or_else(|| defaults.pre_xfer_exec.clone().flatten()),
            post_xfer_exec: self
                .post_xfer_exec
                .unwrap_or_else(|| defaults.post_xfer_exec.clone().flatten()),
            name_converter: self
                .name_converter
                .unwrap_or_else(|| defaults.name_converter.clone().flatten()),
            temp_dir: self
                .temp_dir
                .unwrap_or_else(|| defaults.temp_dir.clone().flatten()),
            charset: self
                .charset
                .unwrap_or_else(|| defaults.charset.clone().flatten()),
            forward_lookup: self
                .forward_lookup
                .or(defaults.forward_lookup)
                .unwrap_or(true),
            strict_modes: self.strict_modes.or(defaults.strict_modes).unwrap_or(true),
            exclude_from: self
                .exclude_from
                .unwrap_or_else(|| defaults.exclude_from.clone().flatten()),
            include_from: self
                .include_from
                .unwrap_or_else(|| defaults.include_from.clone().flatten()),
            open_noatime: self
                .open_noatime
                .or(defaults.open_noatime)
                .flatten()
                .unwrap_or(false),
            zero_copy_policy: fast_io::ZeroCopyPolicy::Auto,
            // upstream: daemon-parm.txt:63 default True; module value overrides the
            // global-section default (defaults.reverse_lookup), else built-in True.
            reverse_lookup: self
                .reverse_lookup
                .or(defaults.reverse_lookup)
                .unwrap_or(true),
            // upstream: daemon-parm.txt:34 - a module `lock file` overrides the
            // daemon-wide lock file; `None` inherits it at connection setup.
            lock_file: self
                .lock_file
                .or_else(|| defaults.lock_file_template.clone()),
            deferred: deferred.into_templates(),
            // upstream: daemon-parm.txt:44,54 syslog_tag/syslog_facility are P_LOCAL, so a
            // global-section value seeds every module's default (init_section
            // copy). A module directive overrides it; otherwise the module
            // inherits the global-section value, else the built-in default.
            syslog_tag: self.syslog_tag.or_else(|| defaults.syslog_tag.clone()),
            syslog_facility: self
                .syslog_facility
                .or_else(|| defaults.syslog_facility.clone()),
            filter,
            exclude,
            include,
        })
    }
}
