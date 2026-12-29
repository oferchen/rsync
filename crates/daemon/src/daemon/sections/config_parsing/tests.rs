#[cfg(test)]
mod config_parsing_tests {
    use super::*;
    use std::io::Write;
    use std::num::NonZeroU32;
    use tempfile::{NamedTempFile, TempDir};

    fn write_config(content: &str) -> NamedTempFile {
        let mut file = NamedTempFile::new().expect("create temp file");
        file.write_all(content.as_bytes()).expect("write config");
        file.flush().expect("flush");
        file
    }

    /// Wraps a Unix-style absolute path so it remains absolute on Windows.
    ///
    /// Windows treats paths like `/etc/foo` as relative because they lack a
    /// drive letter, which breaks tests that assert directives roundtrip as
    /// absolute. Prefixing with a drive on Windows preserves the intent
    /// without changing behaviour on Unix.
    fn abs(rest: &str) -> String {
        #[cfg(unix)]
        {
            rest.to_owned()
        }
        #[cfg(windows)]
        {
            format!("C:{rest}")
        }
    }

    #[test]
    fn resolve_config_relative_path_absolute() {
        let result =
            resolve_config_relative_path(Path::new("/etc/rsyncd.conf"), "/var/run/rsync.pid");
        assert_eq!(result, PathBuf::from("/var/run/rsync.pid"));
    }

    #[test]
    fn resolve_config_relative_path_relative() {
        let result = resolve_config_relative_path(Path::new("/etc/rsyncd.conf"), "rsync.pid");
        assert_eq!(result, PathBuf::from("/etc/rsync.pid"));
    }

    #[test]
    fn resolve_config_relative_path_nested() {
        let result =
            resolve_config_relative_path(Path::new("/etc/rsync/main.conf"), "sub/file.txt");
        assert_eq!(result, PathBuf::from("/etc/rsync/sub/file.txt"));
    }

    #[test]
    fn resolve_config_relative_path_no_parent() {
        let result = resolve_config_relative_path(Path::new("config.conf"), "relative.txt");
        assert_eq!(result, PathBuf::from("relative.txt"));
    }

    #[test]
    fn parse_empty_config() {
        let file = write_config("");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules.is_empty());
        assert!(result.motd_lines.is_empty());
        assert!(result.pid_file.is_none());
    }

    #[test]
    fn parse_comments_and_blanks() {
        let file = write_config("# Comment line\n\n; Another comment\n   \n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules.is_empty());
    }

    #[test]
    fn parse_single_module() {
        let dir = TempDir::new().expect("create temp dir");
        let module_path = dir.path().join("data");
        fs::create_dir(&module_path).expect("create module dir");

        let config = format!(
            "[mymodule]\npath = {}\ncomment = Test module\n",
            module_path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.modules.len(), 1);
        assert_eq!(result.modules[0].name, "mymodule");
        assert_eq!(result.modules[0].path, module_path);
        assert_eq!(result.modules[0].comment, Some("Test module".to_owned()));
    }

    #[test]
    fn parse_multiple_modules() {
        let dir = TempDir::new().expect("create temp dir");
        let path1 = dir.path().join("data1");
        let path2 = dir.path().join("data2");
        fs::create_dir(&path1).expect("create dir 1");
        fs::create_dir(&path2).expect("create dir 2");

        let config = format!(
            "[mod1]\npath = {}\n\n[mod2]\npath = {}\n",
            path1.display(),
            path2.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.modules.len(), 2);
        assert_eq!(result.modules[0].name, "mod1");
        assert_eq!(result.modules[1].name, "mod2");
    }

    #[test]
    fn parse_global_section_returns_to_global_scope() {
        // upstream loadparm.c:do_section:634-647 - a "[global]" header (case-
        // insensitive) returns to global scope instead of defining a module, so
        // only the real module is created and directives after it apply globally.
        let dir = TempDir::new().expect("create temp dir");
        let mpath = dir.path().join("data");
        fs::create_dir(&mpath).expect("create module dir");
        let config = format!(
            "[Global]\ntimeout = 30\n[mod]\npath = {}\n",
            mpath.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules.len(), 1, "[global] must not create a module");
        assert_eq!(result.modules[0].name, "mod");
    }

    #[test]
    fn parse_global_temp_dir_inherited_by_module() {
        // upstream: temp dir is P_LOCAL; a global value is the default every
        // module inherits.
        let dir = TempDir::new().expect("create temp dir");
        let mpath = dir.path().join("data");
        fs::create_dir(&mpath).expect("create module dir");
        let config = format!("temp dir = /var/tmp\n[mod]\npath = {}\n", mpath.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].temp_dir.as_deref(), Some("/var/tmp"));
    }

    #[test]
    fn parse_path_strips_trailing_slash() {
        // upstream loadparm.c:580-587 P_PATH strips trailing '/'.
        let dir = TempDir::new().expect("create temp dir");
        let mpath = dir.path().join("data");
        fs::create_dir(&mpath).expect("create module dir");
        let config = format!("[mod]\npath = {}/\n", mpath.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            result.modules[0].path, mpath,
            "trailing slash must be stripped"
        );
    }

    #[test]
    fn parse_syslog_facility_numeric_stored_raw() {
        // upstream loadparm.c:593-604 P_ENUM - an unrecognised name that is a
        // positive integer is stored as that raw numeric facility.
        let dir = TempDir::new().expect("create temp dir");
        let mpath = dir.path().join("data");
        fs::create_dir(&mpath).expect("create module dir");
        let config = format!("[mod]\npath = {}\nsyslog facility = 17\n", mpath.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].syslog_facility.as_deref(), Some("17"));
    }

    #[test]
    fn parse_syslog_facility_unknown_name_leaves_default() {
        // upstream P_ENUM - an unrecognised non-numeric name leaves the inherited
        // value unchanged (no config error).
        let dir = TempDir::new().expect("create temp dir");
        let mpath = dir.path().join("data");
        fs::create_dir(&mpath).expect("create module dir");
        let config = format!(
            "[mod]\npath = {}\nsyslog facility = bogus\n",
            mpath.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].syslog_facility, None);
    }

    #[test]
    fn parse_unterminated_module_header() {
        let file = write_config("[unclosed\npath = /tmp\n");
        let err = parse_config_modules(file.path()).expect_err("should fail");
        assert!(err.to_string().contains("unterminated"));
    }

    #[test]
    fn parse_empty_module_name() {
        let file = write_config("[]\npath = /tmp\n");
        let err = parse_config_modules(file.path()).expect_err("should fail");
        assert!(err.to_string().contains("non-empty"));
    }

    #[test]
    fn parse_module_name_with_slash() {
        let file = write_config("[bad/name]\npath = /tmp\n");
        let err = parse_config_modules(file.path()).expect_err("should fail");
        assert!(err.to_string().contains("path separator"));
    }

    #[test]
    fn parse_trailing_comment_after_header() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[module] # comment\npath = {}\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules.len(), 1);
    }

    #[test]
    fn parse_unknown_global_directive_warns_and_continues() {
        let file = write_config("unknown = value\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds with warning");
        assert!(result.modules.is_empty());
    }

    #[test]
    fn parse_global_pid_file() {
        let file = write_config("pid file = /var/run/rsync.pid\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.pid_file.is_some());
        let (path, _) = result.pid_file.unwrap();
        assert!(path.ends_with("rsync.pid"));
    }

    /// A relative `pid file` is kept verbatim, so the daemon writes it against
    /// its own working directory.
    ///
    /// upstream: clientserver.c:1683 `create_pid_file()` opens the string
    /// `lp_pid_file()` returns, with no config-directory rebase. Prefixing the
    /// config file's directory puts the pid file where nothing looks for it:
    /// the 3.5.0 `daemon-standalone-detach` cell waits on the pid file it named
    /// and times out.
    #[test]
    fn parse_global_pid_file_relative_is_kept_verbatim() {
        let file = write_config("pid file = rsyncd.pid\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            result.pid_file.as_ref().map(|(path, _)| path.as_path()),
            Some(Path::new("rsyncd.pid"))
        );
    }

    #[test]
    fn parse_global_reverse_lookup_true() {
        let file = write_config("reverse lookup = yes\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            result.reverse_lookup,
            Some((
                true,
                ConfigDirectiveOrigin {
                    path: file.path().canonicalize().unwrap(),
                    line: 1
                }
            ))
        );
    }

    #[test]
    fn parse_global_reverse_lookup_false() {
        let file = write_config("reverse lookup = no\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let (value, _) = result.reverse_lookup.unwrap();
        assert!(!value);
    }

    #[test]
    fn parse_global_lock_file() {
        let file = write_config("lock file = /var/lock/rsync.lock\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.lock_file.is_some());
    }

    #[test]
    fn parse_global_incoming_chmod() {
        let file = write_config("incoming chmod = u+rwx,g+rx\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let (value, _) = result.global_incoming_chmod.unwrap();
        assert_eq!(value, "u+rwx,g+rx");
    }

    #[test]
    fn parse_global_outgoing_chmod() {
        let file = write_config("outgoing chmod = a+r\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let (value, _) = result.global_outgoing_chmod.unwrap();
        assert_eq!(value, "a+r");
    }

    #[test]
    fn parse_motd_file() {
        let motd_file = write_config("Line 1\nLine 2\nLine 3\n");
        let config = format!("motd file = {}\n", motd_file.path().display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.motd_lines.len(), 3);
        assert_eq!(result.motd_lines[0], "Line 1");
    }

    #[test]
    fn parse_module_read_only() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\nread only = no\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(!result.modules[0].read_only);
    }

    #[test]
    fn parse_module_write_only() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\nwrite only = yes\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules[0].write_only);
    }

    #[test]
    fn parse_module_use_chroot() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\nuse chroot = false\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(!result.modules[0].use_chroot);
    }

    #[test]
    fn parse_module_numeric_ids() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\nnumeric ids = true\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].numeric_ids, Some(true));
    }

    #[test]
    fn parse_module_list() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\nlist = no\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(!result.modules[0].listable);
    }

    #[test]
    fn parse_module_fake_super() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\nfake super = yes\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules[0].fake_super);
    }

    #[test]
    fn parse_module_fake_super_default_false() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(!result.modules[0].fake_super);
    }

    #[test]
    fn parse_module_uid_gid() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\nuid = 1000\ngid = 1000\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].uid, Some(1000));
        assert_eq!(result.modules[0].gid, Some(GidSetting::List(vec![1000])));
    }

    #[test]
    fn parse_module_timeout() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\ntimeout = 300\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].timeout.unwrap().get(), 300);
    }

    #[test]
    fn parse_module_max_connections() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\nmax connections = 10\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            result.modules[0].max_connections,
            MaxConnections::Limited(NonZeroU32::new(10).expect("non-zero"))
        );
    }

    /// A bare global `include` is the P_LOCAL include-filter parameter
    /// (daemon-parm.txt Locals, generated into loadparm.c), NOT file
    /// inclusion - upstream reserves `&include` for pulling in another file
    /// (params.c). So `include = <file>` must be treated as a filter value and
    /// must NOT load the modules declared in that file.
    #[test]
    fn parse_bare_include_is_filter_default_not_file_inclusion() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let included = format!("[included_mod]\npath = {}\n", path.display());
        let include_file = write_config(&included);

        let main_config = format!("include = {}\n", include_file.path().display());
        let main_file = write_config(&main_config);

        let result = parse_config_modules(main_file.path()).expect("parse succeeds");
        // The referenced file's `[included_mod]` is NOT pulled in: bare
        // `include` set a filter default instead of including the file.
        assert!(result.modules.is_empty());
    }

    #[test]
    fn parse_amp_include_directive() {
        // upstream: params.c:parse_directives - `&include /path` (whitespace
        // separator, no '=') is the canonical syntax in rsync 3.4.3.
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let included = format!("[amp_included]\npath = {}\n", path.display());
        let include_file = write_config(&included);

        let main_config = format!("&include {}\n", include_file.path().display());
        let main_file = write_config(&main_config);

        let result = parse_config_modules(main_file.path()).expect("parse succeeds");
        assert_eq!(result.modules.len(), 1);
        assert_eq!(result.modules[0].name, "amp_included");
    }

    #[test]
    fn parse_amp_include_inherits_parent_globals_for_included_module() {
        // Regression: modules declared inside an `&include` target must
        // inherit the parent file's P_LOCAL defaults (use chroot, hosts
        // allow, read only, ...). Upstream's `loadparm.c::do_section`
        // shares the `Vars` block across the `]push`/`]pop` boundary so
        // the included file's sections finalize against the parent's
        // current globals. Without this inheritance the upstream
        // `daemon-config` testsuite case fails: `inc-mod` lands with
        // `use_chroot=true` (the rsync default) even though the parent
        // declared `use chroot = no`, which makes the daemon attempt
        // `chroot()` and corrupt the wire stream for non-root listens.
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let included = format!(
            "[inc-mod]\npath = {}\nread only = yes\ncomment = via-include\n",
            path.display(),
        );
        let include_file = write_config(&included);

        let main_config = format!(
            "use chroot = no\nhosts allow = localhost 127.0.0.0/8\n&include {}\n",
            include_file.path().display(),
        );
        let main_file = write_config(&main_config);

        let result = parse_config_modules(main_file.path()).expect("parse succeeds");
        let included_mod = result
            .modules
            .iter()
            .find(|m| m.name == "inc-mod")
            .expect("inc-mod present");
        assert!(
            !included_mod.use_chroot,
            "use chroot from parent must be inherited by included module",
        );
        assert_eq!(
            included_mod.hosts_allow.len(),
            2,
            "global hosts allow must propagate into included module",
        );
        assert!(
            included_mod.read_only,
            "module's own read only must be honoured"
        );
    }

    #[test]
    fn parse_amp_include_module_overrides_inherited_default() {
        // Regression: per-module directives inside an `&include` target
        // must still win over the parent's inherited defaults so the
        // include is purely additive, never coercive. Mirrors upstream's
        // shared-Vars semantics where per-section settings shadow the
        // active defaults until the next `]pop` restores the snapshot.
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let included = format!(
            "[override-mod]\npath = {}\nuse chroot = yes\n",
            path.display(),
        );
        let include_file = write_config(&included);

        let main_config = format!(
            "use chroot = no\n&include {}\n",
            include_file.path().display(),
        );
        let main_file = write_config(&main_config);

        let result = parse_config_modules(main_file.path()).expect("parse succeeds");
        let module = result
            .modules
            .iter()
            .find(|m| m.name == "override-mod")
            .expect("override-mod present");
        assert!(
            module.use_chroot,
            "per-module use chroot must override inherited parent default",
        );
    }

    #[test]
    fn parse_amp_merge_directive_with_equals() {
        // upstream: params.c - `&merge` is the bare-include variant; the
        // optional '=' separator must also be accepted.
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let included = format!("[merge_included]\npath = {}\n", path.display());
        let include_file = write_config(&included);

        let main_config = format!("&merge = {}\n", include_file.path().display());
        let main_file = write_config(&main_config);

        let result = parse_config_modules(main_file.path()).expect("parse succeeds");
        assert_eq!(result.modules.len(), 1);
        assert_eq!(result.modules[0].name, "merge_included");
    }

    #[test]
    fn global_uid_declared_after_a_module_section_still_applies_to_it() {
        // upstream: loadparm.c:350-351 - `uid` is P_LOCAL and reached through
        // FN_LOCAL_STRING, whose else-branch reads the live `Vars.l.uid`.
        // clientserver.c:777 `rsync_module()` performs that read when a client selects the
        // module, long after lp_load() returned, so a global declared *below*
        // the section still supplies its default. Resolving the default at the
        // `[name]` header instead left the module at `uid = None`, which
        // drops a root daemon to `nobody`.
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let file = write_config(&format!(
            "use chroot = no\n[late]\npath = {}\n[global]\nuid = 0\ngid = 0\n",
            path.display()
        ));
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules.len(), 1);
        assert_eq!(
            result.modules[0].uid,
            Some(0),
            "a global uid below the section must still be its default"
        );
    }

    #[test]
    fn global_uid_declared_after_a_merge_still_applies_to_the_merged_module() {
        // upstream: params.c:include_config(val, 0) - `&merge` shares the
        // caller's `Vars`, and the section it adds is looked up through the
        // same FN_LOCAL_STRING fallback (loadparm.c:350-351) once the whole
        // file has been read. The upstream testsuite's write_daemon_conf()
        // emits `&merge` among the leading globals and appends the root-only
        // `uid = 0` last, so the merged module has nothing but this fallback.
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("merged");
        fs::create_dir(&path).expect("create dir");

        let merged = write_config(&format!("[merged]\npath = {}\n", path.display()));
        let file = write_config(&format!(
            "use chroot = no\n&merge = {}\nuid = 0\ngid = 0\n",
            merged.path().display()
        ));

        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules.len(), 1);
        assert_eq!(result.modules[0].name, "merged");
        assert_eq!(
            result.modules[0].uid,
            Some(0),
            "a global uid below the `&merge` must still reach the merged module"
        );
    }

    #[test]
    fn module_uid_wins_over_a_global_uid_declared_after_it() {
        // upstream: loadparm.c:350 - the then-branch `if (LP_SNUM_OK(i) &&
        // iSECTION(i).uid)` short-circuits before the `Vars.l` fallback is ever
        // consulted, so a value the section set itself is never reconsidered.
        // Guards the fallback above from inverting into an override.
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let file = write_config(&format!(
            "use chroot = no\n[explicit]\npath = {}\nuid = 1\n[global]\nuid = 0\n",
            path.display()
        ));
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules.len(), 1);
        assert_eq!(
            result.modules[0].uid,
            Some(1),
            "an explicit module uid must outrank a later global"
        );
    }

    #[test]
    fn global_read_only_declared_after_a_module_section_does_not_apply_to_it() {
        // upstream: loadparm.c:354 - `read only` is reached through
        // FN_LOCAL_BOOL, which returns `iSECTION(i).read_only` with no
        // `Vars.l` fallback. That field was filled by init_section() from
        // `Vars.l` when the `[name]` header created the section, so a bool- or
        // integer-typed P_LOCAL global below the section is invisible to it -
        // the opposite of the string-typed `uid` above. Pins the half of
        // `GlobalModuleDefaults::resolve` that must stay creation-time.
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let file = write_config(&format!(
            "use chroot = no\n[late_bool]\npath = {}\n[global]\nread only = no\n",
            path.display()
        ));
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules.len(), 1);
        assert!(
            result.modules[0].read_only,
            "a global `read only` below the section must not reach it"
        );
    }

    #[test]
    fn backslash_continuation_joins_directive_value() {
        // upstream: params.c:Continuation() - a line ending in a backslash is
        // joined with the next physical line into one logical directive. Split
        // across two lines, the `World` fragment on its own is not a valid
        // `key = value` line, so a config that failed to join would error;
        // proving the join is what makes this parse succeed as one directive.
        let file = write_config("pid file = /run/Hello \\\nWorld\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            result.pid_file.map(|(path, _)| path),
            Some(PathBuf::from("/run/Hello World"))
        );
    }

    #[test]
    fn backslash_continuation_not_applied_to_comment_line() {
        // upstream: params.c:Parse() - comment lines are consumed by
        // EatComment(), which never scans for the continuation character, so a
        // trailing backslash on a comment must not swallow the following
        // directive. Were it wrongly continued, the `pid file` line would be
        // eaten and no pid file would be set.
        let file = write_config("# a trailing backslash comment \\\npid file = /run/real.pid\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            result.pid_file.map(|(path, _)| path),
            Some(PathBuf::from("/run/real.pid"))
        );
    }

    #[test]
    fn amp_include_directory_globs_conf_files_sorted() {
        // upstream: params.c:include_config() - an `&include` of a directory
        // pulls in every `*.conf` entry (never `*.inc`), processed in sorted
        // order.
        let dir = TempDir::new().expect("create temp dir");
        let data = dir.path().join("data");
        fs::create_dir(&data).expect("create data dir");

        let conf_dir = dir.path().join("conf.d");
        fs::create_dir(&conf_dir).expect("create conf dir");
        fs::write(
            conf_dir.join("b.conf"),
            format!("[mod_b]\npath = {}\n", data.display()),
        )
        .expect("write b.conf");
        fs::write(
            conf_dir.join("a.conf"),
            format!("[mod_a]\npath = {}\n", data.display()),
        )
        .expect("write a.conf");
        // A `*.inc` file and an unrelated file must both be ignored by
        // `&include`.
        fs::write(
            conf_dir.join("z.inc"),
            format!("[mod_z]\npath = {}\n", data.display()),
        )
        .expect("write z.inc");
        fs::write(conf_dir.join("notes.txt"), "ignored\n").expect("write notes.txt");

        let main_config = format!("&include {}\n", conf_dir.display());
        let main_file = write_config(&main_config);

        let result = parse_config_modules(main_file.path()).expect("parse succeeds");
        let names: Vec<&str> = result.modules.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["mod_a", "mod_b"]);
    }

    #[test]
    fn amp_merge_directory_globs_inc_files() {
        // upstream: params.c:include_config() - an `&merge` of a directory
        // pulls in every `*.inc` entry (never `*.conf`).
        let dir = TempDir::new().expect("create temp dir");
        let data = dir.path().join("data");
        fs::create_dir(&data).expect("create data dir");

        let inc_dir = dir.path().join("inc.d");
        fs::create_dir(&inc_dir).expect("create inc dir");
        fs::write(
            inc_dir.join("first.inc"),
            format!("[mod_inc]\npath = {}\n", data.display()),
        )
        .expect("write first.inc");
        fs::write(
            inc_dir.join("other.conf"),
            format!("[mod_conf]\npath = {}\n", data.display()),
        )
        .expect("write other.conf");

        let main_config = format!("&merge {}\n", inc_dir.display());
        let main_file = write_config(&main_config);

        let result = parse_config_modules(main_file.path()).expect("parse succeeds");
        let names: Vec<&str> = result.modules.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["mod_inc"]);
    }

    #[test]
    fn amp_include_global_directives_do_not_leak_to_parent() {
        // upstream: params.c:include_config() - `&include` wraps the parse in
        // `]push`/`]pop`, restoring the parent's global `Vars` afterwards, so a
        // global directive set only inside the included file must not surface in
        // the parent configuration.
        let included = write_config("port = 2000\n");
        let main_config = format!("&include {}\n", included.path().display());
        let main_file = write_config(&main_config);

        let result = parse_config_modules(main_file.path()).expect("parse succeeds");
        assert!(
            result.rsync_port.is_none(),
            "&include must not leak the included file's globals into the parent",
        );
    }

    #[test]
    fn amp_merge_global_directives_leak_to_parent() {
        // upstream: params.c:include_config() - `&merge` shares the current
        // scope (no `]push`/`]pop`), so a global directive set inside the merged
        // file does take effect in the parent configuration.
        let included = write_config("port = 2000\n");
        let main_config = format!("&merge {}\n", included.path().display());
        let main_file = write_config(&main_config);

        let result = parse_config_modules(main_file.path()).expect("parse succeeds");
        assert!(
            result.rsync_port.is_some(),
            "&merge must merge the included file's globals into the parent",
        );
    }

    #[test]
    fn parse_recursive_include_detected() {
        let dir = TempDir::new().expect("create temp dir");
        let config_path = dir.path().join("config.conf");

        // Write a config that includes itself. Recursion detection guards the
        // file-inclusion directive, which is `&include` (params.c) - a bare
        // `include` is only a filter default and never opens a file.
        let content = format!("&include {}\n", config_path.display());
        fs::write(&config_path, &content).expect("write config");

        let err = parse_config_modules(&config_path).expect_err("should fail");
        assert!(err.to_string().contains("recursive include"));
    }

    #[test]
    fn parse_empty_path_loads_as_no_path() {
        let file = write_config("[mod]\npath = \n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules[0].path.as_os_str().is_empty());
    }

    /// A bare global `include` is the P_LOCAL include-filter parameter, so an
    /// empty value is a no-op default (mirroring an empty `exclude`), not an
    /// error. Empty-value rejection belongs to the file-inclusion directive
    /// `&include`, covered by `parse_amp_include_empty_value_names_directive`.
    #[test]
    fn parse_empty_bare_include_is_noop() {
        let file = write_config("include = \n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules.is_empty());
    }

    /// upstream: loadparm.c:516-608 do_parameter() assigns the parameter slot
    /// unconditionally, so a repeated global directive keeps its last value
    /// instead of aborting the load.
    #[test]
    fn parse_duplicate_pid_file_last_wins() {
        let file = write_config("pid file = /var/run/a.pid\npid file = /var/run/b.pid\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let (pid_file, _) = result.pid_file.expect("should have pid file");
        // Last directive wins: the resolved path must point at b.pid, not a.pid.
        // Assert the file name rather than the full path so the check holds on
        // Windows, where a Unix-style "/var/run/..." is config-relative (drive
        // prefixed) rather than absolute.
        assert_eq!(pid_file.file_name().and_then(|n| n.to_str()), Some("b.pid"));
    }

    #[test]
    fn parse_duplicate_reverse_lookup_last_wins() {
        let file = write_config("reverse lookup = yes\nreverse lookup = no\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let (reverse_lookup, _) = result.reverse_lookup.expect("should have reverse lookup");
        assert!(!reverse_lookup);
    }

    #[test]
    fn parse_invalid_boolean_keeps_default() {
        // upstream: loadparm.c:555-561 - a badly formed boolean warns and
        // retains the directive's default rather than aborting the load, so
        // `read only = maybe` leaves read_only at its default (true).
        let file = write_config("[mod]\npath = /tmp\nread only = maybe\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules[0].read_only);
    }

    #[test]
    fn parse_keys_case_insensitive() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\nPATH = {}\nREAD ONLY = NO\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules.len(), 1);
        assert!(!result.modules[0].read_only);
    }

    #[test]
    fn parse_module_munge_symlinks_yes() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\nmunge symlinks = yes\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].munge_symlinks, Some(true));
    }

    #[test]
    fn parse_module_munge_symlinks_no() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\nmunge symlinks = no\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].munge_symlinks, Some(false));
    }

    #[test]
    fn parse_module_munge_symlinks_default_none() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules[0].munge_symlinks.is_none());
    }

    #[test]
    fn parse_module_munge_symlinks_invalid_boolean_keeps_default() {
        // upstream: loadparm.c:555-561 - a badly formed boolean warns and keeps
        // the default; munge symlinks is unset (None) unless explicitly set.
        let file = write_config("[mod]\npath = /tmp\nmunge symlinks = maybe\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules[0].munge_symlinks.is_none());
    }

    #[test]
    fn parse_module_munge_symlinks_unset_tristate() {
        // upstream: loadparm.c:505 - munge symlinks is a P_BOOL3 param, so the
        // `unset` tri-state is accepted and leaves the setting at its default.
        let file = write_config("[mod]\npath = /tmp\nmunge symlinks = unset\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules[0].munge_symlinks.is_none());
    }

    #[test]
    fn parse_module_munge_symlinks_duplicate_last_wins() {
        let file = write_config("[mod]\npath = /tmp\nmunge symlinks = yes\nmunge symlinks = no\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].munge_symlinks, Some(false));
    }

    #[test]
    fn parse_module_max_verbosity() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\nmax verbosity = 3\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].max_verbosity, 3);
    }

    #[test]
    fn parse_module_max_verbosity_default() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].max_verbosity, 1);
    }

    #[test]
    fn parse_module_max_verbosity_atoi_leniency() {
        // upstream: loadparm.c:568-570 - P_INTEGER uses atoi(), so "abc" yields
        // 0 and a trailing suffix like "5x" yields 5, never an error.
        let file = write_config("[mod]\npath = /tmp\nmax verbosity = abc\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].max_verbosity, 0);

        let file = write_config("[mod]\npath = /tmp\nmax verbosity = 5x\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].max_verbosity, 5);
    }

    #[test]
    fn parse_module_ignore_errors() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\nignore errors = yes\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules[0].ignore_errors);
    }

    #[test]
    fn parse_module_ignore_nonreadable() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\nignore nonreadable = true\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules[0].ignore_nonreadable);
    }

    #[test]
    fn parse_module_transfer_logging() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\ntransfer logging = yes\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules[0].transfer_logging);
    }

    #[test]
    fn parse_module_log_format() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\nlog format = %o %h %f %l\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].log_format.as_deref(), Some("%o %h %f %l"));
    }

    #[test]
    fn parse_module_dont_compress() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\ndont compress = *.gz *.zip\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            result.modules[0].dont_compress.as_deref(),
            Some("*.gz *.zip")
        );
    }

    #[test]
    fn parse_module_early_exec() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\nearly exec = /usr/bin/early-check\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            result.modules[0].early_exec.as_deref(),
            Some("/usr/bin/early-check")
        );
    }

    #[test]
    fn parse_module_pre_xfer_exec() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\npre-xfer exec = /usr/bin/check\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            result.modules[0].pre_xfer_exec.as_deref(),
            Some("/usr/bin/check")
        );
    }

    #[test]
    fn parse_module_post_xfer_exec() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\npost-xfer exec = /usr/bin/cleanup\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            result.modules[0].post_xfer_exec.as_deref(),
            Some("/usr/bin/cleanup")
        );
    }

    #[test]
    fn parse_module_name_converter() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\nname converter = /usr/local/bin/nameconv\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            result.modules[0].name_converter.as_deref(),
            Some("/usr/local/bin/nameconv")
        );
    }

    #[test]
    fn parse_module_temp_dir() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\ntemp dir = /tmp/rsync\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].temp_dir.as_deref(), Some("/tmp/rsync"));
    }

    #[test]
    fn parse_module_charset() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\ncharset = utf-8\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].charset.as_deref(), Some("utf-8"));
    }

    #[test]
    fn parse_module_forward_lookup() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\nforward lookup = no\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(!result.modules[0].forward_lookup);
    }

    #[test]
    fn parse_module_forward_lookup_default_true() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules[0].forward_lookup);
    }

    // WHY: `parallel delta scan` is the daemon's only way to enable the
    // parallel scan for a pull, since the client never forwards the flag. It
    // must parse per module, inherit a global default, default to off, and
    // let a module override the global value (P_LOCAL semantics).
    #[test]
    fn parse_parallel_delta_scan_module_global_and_default() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");
        let p = path.display();
        let cases = [
            (format!("[mod]\npath = {p}\n"), false),
            (
                format!("[mod]\npath = {p}\nparallel delta scan = yes\n"),
                true,
            ),
            (
                format!("parallel delta scan = yes\n[mod]\npath = {p}\n"),
                true,
            ),
            (
                format!("parallel delta scan = yes\n[mod]\npath = {p}\nparallel delta scan = no\n"),
                false,
            ),
        ];
        for (config, expected) in cases {
            let file = write_config(&config);
            let result = parse_config_modules(file.path()).expect("parse succeeds");
            assert_eq!(result.modules[0].parallel_delta_scan, expected, "{config}");
        }
    }

    #[test]
    fn parse_module_insecure_links_yes() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");
        let config = format!("[mod]\npath = {}\ninsecure links = yes\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules[0].insecure_links);
    }
    #[test]
    fn parse_module_insecure_links_defaults_false() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");
        let config = format!("[mod]\npath = {}\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(
            !result.modules[0].insecure_links,
            "upstream daemon-parm.txt:60 defaults `insecure links` to false"
        );
    }
    #[test]
    fn parse_global_insecure_links_applies_as_a_module_default() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");
        let config = format!("insecure links = yes\n[mod]\npath = {}\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules[0].insecure_links);
    }
    #[test]
    fn module_insecure_links_overrides_the_global_default() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");
        let config = format!(
            "insecure links = yes\n[mod]\npath = {}\ninsecure links = no\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(
            !result.modules[0].insecure_links,
            "P_LOCAL: the per-module value wins over the global default"
        );
    }
    #[test]
    fn parse_module_strict_modes_yes() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\nstrict modes = yes\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules[0].strict_modes);
    }

    #[test]
    fn parse_module_strict_modes_no() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\nstrict modes = no\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(!result.modules[0].strict_modes);
    }

    #[test]
    fn parse_module_strict_modes_default_true() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules[0].strict_modes);
    }

    #[test]
    fn parse_module_strict_modes_false_value() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\nstrict modes = false\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(!result.modules[0].strict_modes);
    }

    #[test]
    fn parse_module_strict_modes_invalid_boolean_keeps_default() {
        // upstream: loadparm.c:555-561 - a badly formed boolean warns and keeps
        // the default. `strict modes` defaults to True (daemon-parm.txt:64), so
        // the malformed value must leave it enabled, not clear it.
        let file = write_config("[mod]\npath = /tmp\nstrict modes = maybe\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules[0].strict_modes);
    }

    #[test]
    fn parse_module_strict_modes_duplicate_last_wins() {
        let file = write_config("[mod]\npath = /tmp\nstrict modes = yes\nstrict modes = no\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(!result.modules[0].strict_modes);
    }

    #[test]
    fn parse_module_open_noatime_yes() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\nopen noatime = yes\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].open_noatime, Some(true));
    }

    #[test]
    fn parse_module_open_noatime_no() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\nopen noatime = no\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].open_noatime, Some(false));
    }

    #[test]
    fn parse_module_open_noatime_default_unset() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].open_noatime, None);
    }

    #[test]
    fn parse_module_open_noatime_invalid_boolean_keeps_default() {
        // upstream: loadparm.c:555-561 - a badly formed boolean warns and keeps
        // the default (open noatime defaults to Unset).
        let file = write_config("[mod]\npath = /tmp\nopen noatime = maybe\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].open_noatime, None);
    }

    #[test]
    fn parse_module_open_noatime_duplicate_last_wins() {
        let file = write_config("[mod]\npath = /tmp\nopen noatime = yes\nopen noatime = no\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].open_noatime, Some(false));
    }

    #[test]
    fn parse_unknown_per_module_directive_continues() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\nunknown directive = value\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds with warning");
        assert_eq!(result.modules.len(), 1);
        assert_eq!(result.modules[0].name, "mod");
    }

    #[test]
    fn parse_module_all_new_directives() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "[mod]\n\
             path = {}\n\
             max verbosity = 5\n\
             ignore errors = yes\n\
             ignore nonreadable = true\n\
             transfer logging = yes\n\
             log format = %o %f\n\
             dont compress = *.gz *.bz2\n\
             early exec = /bin/early\n\
             pre-xfer exec = /bin/pre\n\
             post-xfer exec = /bin/post\n\
             name converter = /bin/nameconv\n\
             temp dir = /tmp/staging\n\
             charset = utf-8\n\
             forward lookup = no\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let module = &result.modules[0];
        assert_eq!(module.max_verbosity, 5);
        assert!(module.ignore_errors);
        assert!(module.ignore_nonreadable);
        assert!(module.transfer_logging);
        assert_eq!(module.log_format.as_deref(), Some("%o %f"));
        assert_eq!(module.dont_compress.as_deref(), Some("*.gz *.bz2"));
        assert_eq!(module.early_exec.as_deref(), Some("/bin/early"));
        assert_eq!(module.pre_xfer_exec.as_deref(), Some("/bin/pre"));
        assert_eq!(module.post_xfer_exec.as_deref(), Some("/bin/post"));
        assert_eq!(module.name_converter.as_deref(), Some("/bin/nameconv"));
        assert_eq!(module.temp_dir.as_deref(), Some("/tmp/staging"));
        assert_eq!(module.charset.as_deref(), Some("utf-8"));
        assert!(!module.forward_lookup);
    }

    #[test]
    fn parse_nonexistent_config() {
        let err =
            parse_config_modules(Path::new("/nonexistent/config.conf")).expect_err("should fail");
        assert!(err.to_string().contains("failed to"));
    }

    #[test]
    fn global_directives_before_modules_apply_as_defaults() {
        let dir = TempDir::new().expect("create temp dir");
        let path1 = dir.path().join("alpha");
        let path2 = dir.path().join("beta");
        fs::create_dir(&path1).expect("create alpha dir");
        fs::create_dir(&path2).expect("create beta dir");

        let config = format!(
            "incoming chmod = Dg+s,ug+w\n\
             outgoing chmod = Fo-w,+X\n\
             \n\
             [alpha]\n\
             path = {}\n\
             \n\
             [beta]\n\
             path = {}\n",
            path1.display(),
            path2.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.modules.len(), 2);

        // Both modules inherit global chmod defaults
        assert_eq!(
            result.modules[0].incoming_chmod.as_deref(),
            Some("Dg+s,ug+w")
        );
        assert_eq!(result.modules[0].outgoing_chmod.as_deref(), Some("Fo-w,+X"));
        assert_eq!(
            result.modules[1].incoming_chmod.as_deref(),
            Some("Dg+s,ug+w")
        );
        assert_eq!(result.modules[1].outgoing_chmod.as_deref(), Some("Fo-w,+X"));
    }

    #[test]
    fn module_directives_override_global_defaults() {
        let dir = TempDir::new().expect("create temp dir");
        let path1 = dir.path().join("inherited");
        let path2 = dir.path().join("overridden");
        fs::create_dir(&path1).expect("create inherited dir");
        fs::create_dir(&path2).expect("create overridden dir");

        let config = format!(
            "incoming chmod = global-in\n\
             outgoing chmod = global-out\n\
             \n\
             [inherited]\n\
             path = {}\n\
             \n\
             [overridden]\n\
             path = {}\n\
             incoming chmod = module-in\n\
             outgoing chmod = module-out\n",
            path1.display(),
            path2.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.modules.len(), 2);

        // `inherited` gets global defaults
        let inherited = &result.modules[0];
        assert_eq!(inherited.name, "inherited");
        assert_eq!(inherited.incoming_chmod.as_deref(), Some("global-in"));
        assert_eq!(inherited.outgoing_chmod.as_deref(), Some("global-out"));

        // `overridden` uses its own module-level values
        let overridden = &result.modules[1];
        assert_eq!(overridden.name, "overridden");
        assert_eq!(overridden.incoming_chmod.as_deref(), Some("module-in"));
        assert_eq!(overridden.outgoing_chmod.as_deref(), Some("module-out"));
    }

    #[test]
    fn directive_in_one_module_does_not_affect_another() {
        let dir = TempDir::new().expect("create temp dir");
        let path_a = dir.path().join("mod_a");
        let path_b = dir.path().join("mod_b");
        fs::create_dir(&path_a).expect("create mod_a dir");
        fs::create_dir(&path_b).expect("create mod_b dir");

        let config = format!(
            "[mod_a]\n\
             path = {}\n\
             read only = no\n\
             use chroot = no\n\
             numeric ids = yes\n\
             fake super = yes\n\
             timeout = 300\n\
             max verbosity = 5\n\
             ignore errors = yes\n\
             transfer logging = yes\n\
             \n\
             [mod_b]\n\
             path = {}\n",
            path_a.display(),
            path_b.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.modules.len(), 2);

        let mod_a = &result.modules[0];
        assert!(!mod_a.read_only);
        assert!(!mod_a.use_chroot);
        assert_eq!(mod_a.numeric_ids, Some(true));
        assert!(mod_a.fake_super);
        assert_eq!(mod_a.timeout.map(std::num::NonZero::get), Some(300));
        assert_eq!(mod_a.max_verbosity, 5);
        assert!(mod_a.ignore_errors);
        assert!(mod_a.transfer_logging);

        // mod_b retains all defaults, unaffected by mod_a settings
        let mod_b = &result.modules[1];
        assert!(mod_b.read_only); // default true
        assert!(mod_b.use_chroot); // default true
        assert_eq!(mod_b.numeric_ids, None); // default unset (BOOL3)
        assert!(!mod_b.fake_super); // default false
        assert!(mod_b.timeout.is_none()); // default None
        assert_eq!(mod_b.max_verbosity, 1); // default 1
        assert!(!mod_b.ignore_errors); // default false
        assert!(!mod_b.transfer_logging); // default false
    }

    #[test]
    fn global_only_directive_inside_module_is_unknown() {
        // "pid file" is a P_GLOBAL directive. Inside a module section, upstream
        // reports it ("Global parameter ... found in module section!") and
        // ignores it, so it never becomes a daemon-wide or per-module setting.
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "[mod]\n\
             path = {}\n\
             pid file = /var/run/test.pid\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        // The "pid file" directive should NOT be parsed as a global setting
        assert!(result.pid_file.is_none());
        assert_eq!(result.modules.len(), 1);
    }

    #[test]
    fn global_refuse_options_inherited_by_modules_without_own_refuse() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "refuse options = delete compress\n\
             \n\
             [mod]\n\
             path = {}\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        // Global refuse options should be stored separately
        assert_eq!(result.global_refuse_options.len(), 1);
        assert_eq!(
            result.global_refuse_options[0].0,
            vec!["delete", "compress"]
        );

        // upstream: loadparm.c:397-401 init_section() - the module copies the
        // global value in force when its header was read.
        assert_eq!(result.modules[0].refuse_options, vec!["delete", "compress"]);
    }

    #[test]
    fn module_with_own_refuse_options_separate_from_global() {
        let dir = TempDir::new().expect("create temp dir");
        let path1 = dir.path().join("inheritor");
        let path2 = dir.path().join("overrider");
        fs::create_dir(&path1).expect("create dir 1");
        fs::create_dir(&path2).expect("create dir 2");

        let config = format!(
            "refuse options = delete\n\
             \n\
             [inheritor]\n\
             path = {}\n\
             \n\
             [overrider]\n\
             path = {}\n\
             refuse options = hardlinks\n",
            path1.display(),
            path2.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.global_refuse_options.len(), 1);
        assert_eq!(result.global_refuse_options[0].0, vec!["delete"]);

        // Inheritor copied the global value when its section was created
        assert_eq!(result.modules[0].refuse_options, vec!["delete"]);

        // Overrider has its own refuse options
        assert_eq!(result.modules[1].refuse_options, vec!["hardlinks"]);
    }

    #[test]
    fn reverse_lookup_before_module_is_global() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "reverse lookup = no\n\
             \n\
             [mod]\n\
             path = {}\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        let (value, _) = result.reverse_lookup.expect("reverse lookup set");
        assert!(!value);
    }

    // upstream: reverse lookup is P_LOCAL (daemon-parm.txt:63). A module value
    // overrides the global default for that module only; another module without
    // its own directive inherits the global default. Proving the override wins
    // guards against a regression back to treating it as a daemon-wide singleton.
    #[test]
    fn module_reverse_lookup_override_beats_global_and_sibling_inherits() {
        let dir = TempDir::new().expect("create temp dir");
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::create_dir(&a).expect("create a");
        fs::create_dir(&b).expect("create b");

        let config = format!(
            "reverse lookup = yes\n\
             [override]\n\
             path = {}\n\
             reverse lookup = no\n\
             [inherit]\n\
             path = {}\n",
            a.display(),
            b.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        let override_mod = result
            .modules
            .iter()
            .find(|m| m.name == "override")
            .expect("override module");
        let inherit_mod = result
            .modules
            .iter()
            .find(|m| m.name == "inherit")
            .expect("inherit module");
        assert!(!override_mod.reverse_lookup, "module override must win");
        assert!(inherit_mod.reverse_lookup, "sibling inherits global yes");
    }

    // upstream: loadparm.c init_section copies the global default into each
    // module, so a global `reverse lookup = no` becomes the module default.
    #[test]
    fn module_inherits_global_reverse_lookup_disabled() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "reverse lookup = no\n\
             [mod]\n\
             path = {}\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(!result.modules[0].reverse_lookup);
    }

    // upstream: daemon-parm.txt:63 default True when neither global nor module set.
    #[test]
    fn module_reverse_lookup_defaults_true_when_unset() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules[0].reverse_lookup);
    }

    #[test]
    fn duplicate_module_reverse_lookup_last_wins() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\nreverse lookup = yes\nreverse lookup = no\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(!result.modules[0].reverse_lookup);
    }

    // upstream: lock file is P_LOCAL (daemon-parm.txt:34). A module value overrides
    // the daemon-wide lock file for that module; an unset module inherits it.
    #[test]
    fn module_lock_file_override_parsed_and_sibling_inherits() {
        let dir = TempDir::new().expect("create temp dir");
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::create_dir(&a).expect("create a");
        fs::create_dir(&b).expect("create b");
        let lock = dir.path().join("mod-a.lock");

        let config = format!(
            "[locked]\n\
             path = {}\n\
             lock file = {}\n\
             [plain]\n\
             path = {}\n",
            a.display(),
            lock.display(),
            b.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        let locked = result
            .modules
            .iter()
            .find(|m| m.name == "locked")
            .expect("locked module");
        let plain = result
            .modules
            .iter()
            .find(|m| m.name == "plain")
            .expect("plain module");
        assert_eq!(locked.lock_file.as_deref(), Some(lock.as_path()));
        assert!(
            plain.lock_file.is_none(),
            "module without override inherits the daemon lock file at runtime"
        );
    }

    #[test]
    fn duplicate_module_lock_file_last_wins() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\nlock file = {}\nlock file = {}\n",
            path.display(),
            abs("/tmp/a.lock"),
            abs("/tmp/b.lock")
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            result.modules[0].lock_file,
            Some(PathBuf::from(abs("/tmp/b.lock")))
        );
    }

    #[test]
    fn multiple_modules_with_independent_boolean_settings() {
        let dir = TempDir::new().expect("create temp dir");
        let path_a = dir.path().join("a");
        let path_b = dir.path().join("b");
        let path_c = dir.path().join("c");
        fs::create_dir(&path_a).expect("create dir a");
        fs::create_dir(&path_b).expect("create dir b");
        fs::create_dir(&path_c).expect("create dir c");

        let config = format!(
            "[a]\n\
             path = {}\n\
             read only = no\n\
             \n\
             [b]\n\
             path = {}\n\
             write only = yes\n\
             \n\
             [c]\n\
             path = {}\n\
             list = no\n",
            path_a.display(),
            path_b.display(),
            path_c.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.modules.len(), 3);

        // Module [a] overrides read_only; others keep defaults
        assert!(!result.modules[0].read_only);
        assert!(!result.modules[0].write_only); // default
        assert!(result.modules[0].listable); // default

        // Module [b] overrides write_only; others keep defaults
        assert!(result.modules[1].read_only); // default
        assert!(result.modules[1].write_only);
        assert!(result.modules[1].listable); // default

        // Module [c] overrides list; others keep defaults
        assert!(result.modules[2].read_only); // default
        assert!(!result.modules[2].write_only); // default
        assert!(!result.modules[2].listable);
    }

    #[test]
    fn global_use_chroot_false_applies_to_all_modules() {
        let dir = TempDir::new().expect("create temp dir");
        let path1 = dir.path().join("mod1");
        let path2 = dir.path().join("mod2");
        fs::create_dir(&path1).expect("create dir 1");
        fs::create_dir(&path2).expect("create dir 2");

        let config = format!(
            "use chroot = false\n\
             \n\
             [mod1]\n\
             path = {}\n\
             \n\
             [mod2]\n\
             path = {}\n",
            path1.display(),
            path2.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.modules.len(), 2);
        assert!(!result.modules[0].use_chroot);
        assert!(!result.modules[1].use_chroot);
    }

    #[test]
    fn global_use_chroot_false_can_be_overridden_per_module() {
        let dir = TempDir::new().expect("create temp dir");
        let path1 = dir.path().join("inherits");
        let path2 = dir.path().join("overrides");
        fs::create_dir(&path1).expect("create dir 1");
        fs::create_dir(&path2).expect("create dir 2");

        let config = format!(
            "use chroot = false\n\
             \n\
             [inherits]\n\
             path = {}\n\
             \n\
             [overrides]\n\
             path = {}\n\
             use chroot = yes\n",
            path1.display(),
            path2.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.modules.len(), 2);
        assert!(!result.modules[0].use_chroot); // inherits global false
        assert!(result.modules[1].use_chroot); // overridden to true per-module
    }

    #[test]
    fn global_use_chroot_default_true_when_absent() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        // No global 'use chroot' directive - default is true
        assert!(result.modules[0].use_chroot);
    }

    #[test]
    fn exclude_from_and_include_from_default_to_none() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.modules.len(), 1);
        assert!(result.modules[0].exclude_from.is_none());
        assert!(result.modules[0].include_from.is_none());
    }

    #[test]
    fn exclude_from_set_to_absolute_path() {
        let dir = TempDir::new().expect("create temp dir");
        let module_path = dir.path().join("data");
        fs::create_dir(&module_path).expect("create dir");

        let excludes = abs("/etc/rsync/excludes.txt");
        let config = format!(
            "[mod]\npath = {}\nexclude from = {}\n",
            module_path.display(),
            excludes,
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.modules.len(), 1);
        assert_eq!(
            result.modules[0].exclude_from,
            Some(PathBuf::from(excludes))
        );
    }

    #[test]
    fn include_from_set_to_absolute_path() {
        let dir = TempDir::new().expect("create temp dir");
        let module_path = dir.path().join("data");
        fs::create_dir(&module_path).expect("create dir");

        let includes = abs("/etc/rsync/includes.txt");
        let config = format!(
            "[mod]\npath = {}\ninclude from = {}\n",
            module_path.display(),
            includes,
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.modules.len(), 1);
        assert_eq!(
            result.modules[0].include_from,
            Some(PathBuf::from(includes))
        );
    }

    /// upstream: loadparm.c stores every parameter value verbatim, and
    /// parse_filter_file() (clientserver.c:974-991) opens the stored string as
    /// given - so a relative value must survive parsing UNCHANGED, resolving
    /// against the daemon's cwd only at read time. Rebasing it onto the config
    /// file's directory here would point the later read at a file the
    /// operator never named.
    #[test]
    fn exclude_from_relative_path_is_stored_verbatim() {
        let dir = TempDir::new().expect("create temp dir");
        let module_path = dir.path().join("data");
        fs::create_dir(&module_path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\nexclude from = excludes.txt\n",
            module_path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.modules.len(), 1);
        let exclude_from = result.modules[0]
            .exclude_from
            .as_ref()
            .expect("exclude_from set");
        assert_eq!(*exclude_from, PathBuf::from("excludes.txt"));
    }

    /// Same storage rule as `exclude_from_relative_path_is_stored_verbatim`.
    #[test]
    fn include_from_relative_path_is_stored_verbatim() {
        let dir = TempDir::new().expect("create temp dir");
        let module_path = dir.path().join("data");
        fs::create_dir(&module_path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\ninclude from = includes.txt\n",
            module_path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.modules.len(), 1);
        let include_from = result.modules[0]
            .include_from
            .as_ref()
            .expect("include_from set");
        assert_eq!(*include_from, PathBuf::from("includes.txt"));
    }

    #[test]
    fn exclude_from_and_include_from_both_set() {
        let dir = TempDir::new().expect("create temp dir");
        let module_path = dir.path().join("data");
        fs::create_dir(&module_path).expect("create dir");

        let excludes = abs("/etc/excludes.txt");
        let includes = abs("/etc/includes.txt");
        let config = format!(
            "[mod]\npath = {}\nexclude from = {}\ninclude from = {}\n",
            module_path.display(),
            excludes,
            includes,
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.modules.len(), 1);
        assert_eq!(
            result.modules[0].exclude_from,
            Some(PathBuf::from(excludes))
        );
        assert_eq!(
            result.modules[0].include_from,
            Some(PathBuf::from(includes))
        );
    }

    #[test]
    fn exclude_from_duplicate_last_wins() {
        let dir = TempDir::new().expect("create temp dir");
        let module_path = dir.path().join("data");
        fs::create_dir(&module_path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\nexclude from = {}\nexclude from = {}\n",
            module_path.display(),
            abs("/a.txt"),
            abs("/b.txt")
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            result.modules[0].exclude_from,
            Some(PathBuf::from(abs("/b.txt")))
        );
    }

    #[test]
    fn include_from_duplicate_last_wins() {
        let dir = TempDir::new().expect("create temp dir");
        let module_path = dir.path().join("data");
        fs::create_dir(&module_path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\ninclude from = {}\ninclude from = {}\n",
            module_path.display(),
            abs("/a.txt"),
            abs("/b.txt")
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            result.modules[0].include_from,
            Some(PathBuf::from(abs("/b.txt")))
        );
    }

    #[test]
    fn exclude_from_per_module_isolation() {
        let dir = TempDir::new().expect("create temp dir");
        let path1 = dir.path().join("data1");
        let path2 = dir.path().join("data2");
        fs::create_dir(&path1).expect("create dir 1");
        fs::create_dir(&path2).expect("create dir 2");

        let excludes = abs("/etc/mod1_excludes.txt");
        let config = format!(
            "[mod1]\npath = {}\nexclude from = {}\n\
             [mod2]\npath = {}\n",
            path1.display(),
            excludes,
            path2.display(),
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.modules.len(), 2);
        assert_eq!(
            result.modules[0].exclude_from,
            Some(PathBuf::from(excludes))
        );
        assert!(result.modules[1].exclude_from.is_none());
    }

    #[test]
    fn parse_syslog_facility_global_directive() {
        let file = write_config(&format!(
            "syslog facility = local5\n[mod]\npath = {}\n",
            abs("/tmp")
        ));
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let (facility, _origin) = result.syslog_facility.expect("should have syslog facility");
        assert_eq!(facility, "local5");
    }

    #[test]
    fn parse_syslog_facility_default_when_absent() {
        let file = write_config(&format!("[mod]\npath = {}\n", abs("/tmp")));
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.syslog_facility.is_none());
    }

    #[test]
    fn parse_syslog_facility_duplicate_same_value_accepted() {
        let file = write_config(&format!(
            "syslog facility = daemon\nsyslog facility = daemon\n[mod]\npath = {}\n",
            abs("/tmp")
        ));
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let (facility, _) = result.syslog_facility.expect("should have facility");
        assert_eq!(facility, "daemon");
    }

    #[test]
    fn parse_syslog_facility_duplicate_different_value_last_wins() {
        let file = write_config(&format!(
            "syslog facility = daemon\nsyslog facility = local0\n[mod]\npath = {}\n",
            abs("/tmp")
        ));
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let (facility, _) = result.syslog_facility.expect("should have facility");
        assert_eq!(facility, "local0");
    }

    // upstream: `syslog facility` is P_LOCAL (loadparm.c). A value inside a
    // module section is a per-module override, not a global one: it must land on
    // the module (so its connection logs to that facility) and must not leak into
    // the global default. WHY: operators route per-module logs to distinct syslog
    // facilities; treating the directive as global-only silently dropped it.
    #[test]
    fn parse_syslog_facility_inside_module_overrides_that_module() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\nsyslog facility = local0\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(
            result.syslog_facility.is_none(),
            "a module-scoped directive must not set the global facility"
        );
        let module = result
            .modules
            .iter()
            .find(|m| m.name == "mod")
            .expect("mod module");
        assert_eq!(module.syslog_facility.as_deref(), Some("local0"));
    }

    // upstream: loadparm.c:593 `case P_ENUM` leaves the inherited value unchanged
    // when the facility name matches no entry, so an unknown name is not a config
    // error - the module keeps inheriting the global/default facility. WHY: mirror
    // upstream's accept-and-continue instead of failing the daemon on a typo.
    #[test]
    fn parse_syslog_facility_unknown_name_inherits_silently() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\nsyslog facility = bogus\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let module = result
            .modules
            .iter()
            .find(|m| m.name == "mod")
            .expect("mod module");
        assert!(
            module.syslog_facility.is_none(),
            "unknown facility name must inherit, not override"
        );
    }

    // upstream: `syslog tag`/`syslog facility` are P_LOCAL; a module override wins
    // for that module only while a sibling without its own directive inherits the
    // global-section value. WHY: guards against regressing to a daemon-wide
    // singleton that ignores per-module routing.
    #[test]
    fn module_syslog_override_beats_global_and_sibling_inherits() {
        let dir = TempDir::new().expect("create temp dir");
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::create_dir(&a).expect("create a");
        fs::create_dir(&b).expect("create b");

        let config = format!(
            "syslog tag = globaltag\n\
             syslog facility = local1\n\
             [override]\n\
             path = {}\n\
             syslog tag = overridetag\n\
             syslog facility = local5\n\
             [inherit]\n\
             path = {}\n",
            a.display(),
            b.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        let override_mod = result
            .modules
            .iter()
            .find(|m| m.name == "override")
            .expect("override module");
        let inherit_mod = result
            .modules
            .iter()
            .find(|m| m.name == "inherit")
            .expect("inherit module");

        assert_eq!(override_mod.syslog_tag.as_deref(), Some("overridetag"));
        assert_eq!(override_mod.syslog_facility.as_deref(), Some("local5"));
        assert_eq!(inherit_mod.syslog_tag.as_deref(), Some("globaltag"));
        assert_eq!(inherit_mod.syslog_facility.as_deref(), Some("local1"));
    }

    // A module without any syslog directive, under a config with no global
    // directive either, resolves to None (inherits the daemon-global logger).
    #[test]
    fn module_without_syslog_directive_inherits_default() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let file = write_config(&format!("[mod]\npath = {}\n", path.display()));
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let module = result
            .modules
            .iter()
            .find(|m| m.name == "mod")
            .expect("mod module");
        assert!(module.syslog_tag.is_none());
        assert!(module.syslog_facility.is_none());
    }

    #[test]
    fn parse_module_duplicate_syslog_facility_last_wins() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\nsyslog facility = local2\nsyslog facility = local3\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].syslog_facility.as_deref(), Some("local3"));
    }

    #[test]
    fn parse_syslog_tag_global_directive() {
        let file = write_config(&format!(
            "syslog tag = mybackup\n[mod]\npath = {}\n",
            abs("/tmp")
        ));
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let (tag, _origin) = result.syslog_tag.expect("should have syslog tag");
        assert_eq!(tag, "mybackup");
    }

    #[test]
    fn parse_syslog_tag_default_when_absent() {
        let file = write_config(&format!("[mod]\npath = {}\n", abs("/tmp")));
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.syslog_tag.is_none());
    }

    #[test]
    fn parse_syslog_tag_duplicate_same_value_accepted() {
        let file = write_config(&format!(
            "syslog tag = rsyncd\nsyslog tag = rsyncd\n[mod]\npath = {}\n",
            abs("/tmp")
        ));
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let (tag, _) = result.syslog_tag.expect("should have tag");
        assert_eq!(tag, "rsyncd");
    }

    #[test]
    fn parse_syslog_tag_duplicate_different_value_last_wins() {
        let file = write_config(&format!(
            "syslog tag = rsyncd\nsyslog tag = custom\n[mod]\npath = {}\n",
            abs("/tmp")
        ));
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let (tag, _) = result.syslog_tag.expect("should have tag");
        assert_eq!(tag, "custom");
    }

    #[test]
    // upstream: `syslog tag` is P_LOCAL (loadparm.c). A value inside a module
    // section overrides that module's tag and must not set the global default.
    // WHY: operators tag per-module logs distinctly; treating it as global-only
    // silently dropped the override.
    fn parse_syslog_tag_inside_module_overrides_that_module() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\nsyslog tag = custom\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(
            result.syslog_tag.is_none(),
            "a module-scoped directive must not set the global tag"
        );
        let module = result
            .modules
            .iter()
            .find(|m| m.name == "mod")
            .expect("mod module");
        assert_eq!(module.syslog_tag.as_deref(), Some("custom"));
    }

    #[test]
    fn parse_both_syslog_directives_global() {
        let file = write_config(&format!(
            "syslog facility = local3\nsyslog tag = backup-daemon\n[mod]\npath = {}\n",
            abs("/tmp")
        ));
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let (facility, _) = result.syslog_facility.expect("should have facility");
        let (tag, _) = result.syslog_tag.expect("should have tag");
        assert_eq!(facility, "local3");
        assert_eq!(tag, "backup-daemon");
    }

    #[test]
    fn parse_address_ipv4() {
        let file = write_config("address = 192.168.1.100\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let (addr, _) = result.bind_address.expect("should have bind_address");
        assert_eq!(addr, Ok(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 100))));
    }

    #[test]
    fn parse_address_ipv6() {
        let file = write_config("address = ::1\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let (addr, _) = result.bind_address.expect("should have bind_address");
        assert_eq!(addr, Ok(IpAddr::V6(Ipv6Addr::LOCALHOST)));
    }

    #[test]
    fn parse_address_absent() {
        let file = write_config("# no address\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.bind_address.is_none());
    }

    /// upstream: `address` is P_STRING - an unresolvable value loads and is
    /// reported only when the listener binds (socket.c:575-579).
    #[test]
    fn parse_address_unresolvable_loads_and_holds_the_failure() {
        let file = write_config("address = not-an-ip.invalid\n");
        let result = parse_config_modules(file.path()).expect("an unresolvable address loads");
        let (addr, _) = result.bind_address.expect("should have bind_address");
        assert!(
            matches!(addr, Err(BindAddressFailure::Lookup { ref address, .. }) if address == "not-an-ip.invalid"),
            "{addr:?}"
        );
    }

    #[test]
    fn parse_address_duplicate_same_value() {
        let file = write_config("address = 10.0.0.1\naddress = 10.0.0.1\n");
        let result = parse_config_modules(file.path()).expect("identical duplicates accepted");
        let (addr, _) = result.bind_address.expect("should have bind_address");
        assert_eq!(addr, Ok(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))));
    }

    #[test]
    fn parse_address_duplicate_different_value_last_wins() {
        let file = write_config("address = 10.0.0.1\naddress = 10.0.0.2\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let (addr, _) = result.bind_address.expect("should have bind_address");
        assert_eq!(addr, Ok(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2))));
    }

    #[test]
    fn parse_socket_options_single_option() {
        let file = write_config("socket options = TCP_NODELAY\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let (opts, _) = result.socket_options.expect("should have socket_options");
        assert_eq!(opts, "TCP_NODELAY");
    }

    #[test]
    fn parse_socket_options_multiple_options() {
        let file = write_config("socket options = TCP_NODELAY, SO_KEEPALIVE, SO_SNDBUF=65536\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let (opts, _) = result.socket_options.expect("should have socket_options");
        assert_eq!(opts, "TCP_NODELAY, SO_KEEPALIVE, SO_SNDBUF=65536");
    }

    #[test]
    fn parse_socket_options_duplicate_same_value_accepted() {
        let file = write_config("socket options = SO_KEEPALIVE\nsocket options = SO_KEEPALIVE\n");
        let result = parse_config_modules(file.path()).expect("identical duplicates accepted");
        let (opts, _) = result.socket_options.expect("should have socket_options");
        assert_eq!(opts, "SO_KEEPALIVE");
    }

    #[test]
    fn parse_socket_options_duplicate_different_value_last_wins() {
        let file = write_config("socket options = SO_KEEPALIVE\nsocket options = TCP_NODELAY\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let (opts, _) = result.socket_options.expect("should have socket_options");
        assert_eq!(opts, "TCP_NODELAY");
    }

    #[test]
    fn parse_socket_options_not_set_when_absent() {
        let file = write_config(&format!("[mod]\npath = {}\n", abs("/tmp")));
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.socket_options.is_none());
    }

    #[test]
    fn parse_socket_options_inside_module_is_unknown() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\nsocket options = TCP_NODELAY\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.socket_options.is_none());
    }

    #[test]
    fn parse_global_proxy_protocol_true() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("proxy protocol = yes\n[mod]\npath = {}\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let (enabled, _) = result.proxy_protocol.expect("should have proxy_protocol");
        assert!(enabled);
    }

    #[test]
    fn parse_global_proxy_protocol_false() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("proxy protocol = no\n[mod]\npath = {}\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let (enabled, _) = result.proxy_protocol.expect("should have proxy_protocol");
        assert!(!enabled);
    }

    #[test]
    fn parse_global_proxy_protocol_default_is_none() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.proxy_protocol.is_none());
    }

    #[test]
    fn parse_global_daemon_chroot() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "daemon chroot = /var/chroot\n[mod]\npath = {}\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let (chroot_path, _) = result.daemon_chroot.expect("should have daemon_chroot");
        assert_eq!(chroot_path, PathBuf::from("/var/chroot"));
    }

    #[test]
    fn parse_global_daemon_chroot_default_is_none() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.daemon_chroot.is_none());
    }

    #[test]
    fn parse_module_filter_single_rule() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\nfilter = - *.tmp\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].filter, vec!["- *.tmp"]);
    }

    /// A repeated `filter` directive REPLACES the earlier one.
    ///
    /// upstream: loadparm.c:516-608 do_parameter() assigns every P_STRING
    /// through `string_set()`, which frees the old value first, so the last
    /// occurrence is the one that survives. Measured against the real 3.5.0
    /// daemon: with `filter = - foo` then `filter = - bar`, upstream serves
    /// `foo` and hides only `bar`.
    #[test]
    fn parse_module_filter_last_directive_wins() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\nfilter = - *.tmp\nfilter = + *.rs\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].filter, vec!["+ *.rs"]);
    }

    /// The non-vacuity companion to the last-wins cells: several rules inside
    /// ONE directive value are all kept. Without this, "last wins" could be
    /// satisfied by a parser that simply dropped rules, and the two cells
    /// would not distinguish replacement from loss.
    #[test]
    fn parse_module_filter_one_directive_keeps_its_whole_value() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\nfilter = - *.tmp + *.rs\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].filter, vec!["- *.tmp + *.rs"]);
    }

    #[test]
    fn parse_module_exclude_single_rule() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\nexclude = *.log\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].exclude, vec!["*.log"]);
    }

    #[test]
    fn parse_module_include_single_rule() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\ninclude = *.rs\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].include, vec!["*.rs"]);
    }

    /// Three `exclude` directives leave only the third, for the same
    /// `string_set()` reason as the `filter` cell above.
    #[test]
    fn parse_module_exclude_last_directive_wins() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\nexclude = *.log\nexclude = *.tmp\nexclude = /cache/\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].exclude, vec!["/cache/"]);
    }

    /// `include` takes the same rule; kept separate because the three
    /// directives are three independent arms and a fix to one need not reach
    /// the others.
    #[test]
    fn parse_module_include_last_directive_wins() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\ninclude = *.rs\ninclude = *.toml\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].include, vec!["*.toml"]);
    }

    /// The GLOBAL-section arms are a separate three, in a separate file
    /// (`global_directives/dispatch.rs`), and they had the same defect. A
    /// module that overrides nothing inherits the default, so the last global
    /// `exclude` is the one every module sees.
    ///
    /// upstream: loadparm.c - a P_LOCAL parameter in the global section writes
    /// the default that `init_section()`/`copy_section()` hand to every module.
    /// The assignment is the same `string_set()`, so repeats replace here too.
    #[test]
    fn parse_global_exclude_last_directive_wins() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "exclude = *.log\nexclude = *.tmp\n[mod]\npath = {}\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].exclude, vec!["*.tmp"]);
    }

    #[test]
    fn parse_global_filter_last_directive_wins() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "filter = - *.log\nfilter = - *.tmp\n[mod]\npath = {}\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].filter, vec!["- *.tmp"]);
    }

    #[test]
    fn parse_global_include_last_directive_wins() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "include = *.rs\ninclude = *.toml\n[mod]\npath = {}\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].include, vec!["*.toml"]);
    }

    /// SCOPE BOUNDARY, and a negative control for the whole change: a module's
    /// own value REPLACES the inherited global default, and that was already
    /// correct before this fix. Measured against the real 3.5.1 daemon with
    /// `exclude = foo` global + `exclude = bar` in the module: both upstream
    /// and oc serve `foo` and hide only `bar`.
    ///
    /// If a future edit made the module arm extend the inherited default
    /// instead of replacing it, this cell fails while the last-wins cells above
    /// stay green - which is the distinction they cannot draw on their own.
    #[test]
    fn parse_module_exclude_replaces_the_inherited_global_default() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "exclude = *.log\n[mod]\npath = {}\nexclude = *.tmp\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].exclude, vec!["*.tmp"]);
    }

    /// The SECOND negative control: last-wins binds PER DIRECTIVE NAME. One
    /// name does not clear another's slot.
    ///
    /// Every last-wins cell above repeats the SAME directive, so none of them
    /// can see a cross-name effect. If `filter` overwrote what `exclude` had
    /// stored, a per-arm assignment would be wrong in a way the rest of the
    /// table is blind to - so this is measured, not assumed.
    ///
    /// Measured against the real 3.5.0 daemon, both orders and in the global
    /// section too: with `exclude = foo` and `filter = - bar` on one module,
    /// upstream hides BOTH and serves only the third file. `string_set()` keys
    /// on the parameter (loadparm.c:516-608), so each name owns its own slot.
    #[test]
    fn parse_module_directives_of_different_names_keep_separate_slots() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\nexclude = *.log\nfilter = - *.tmp\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].exclude, vec!["*.log"]);
        assert_eq!(result.modules[0].filter, vec!["- *.tmp"]);
    }

    #[test]
    fn parse_module_filter_empty_value_ignored() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\nfilter =\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules[0].filter.is_empty());
    }

    #[test]
    fn parse_module_exclude_empty_value_ignored() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\nexclude =\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules[0].exclude.is_empty());
    }

    #[test]
    fn parse_module_filter_default_empty() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules[0].filter.is_empty());
        assert!(result.modules[0].exclude.is_empty());
        assert!(result.modules[0].include.is_empty());
    }

    #[test]
    fn parse_module_filter_per_module_isolation() {
        let dir = TempDir::new().expect("create temp dir");
        let p1 = dir.path().join("d1");
        let p2 = dir.path().join("d2");
        fs::create_dir(&p1).expect("create dir");
        fs::create_dir(&p2).expect("create dir");

        let config = format!(
            "[mod1]\npath = {}\nexclude = *.tmp\n\n[mod2]\npath = {}\n",
            p1.display(),
            p2.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].exclude, vec!["*.tmp"]);
        assert!(result.modules[1].exclude.is_empty());
    }

    #[test]
    fn parse_global_rsync_port() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("port = 8730\n[mod]\npath = {}\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).unwrap();
        assert_eq!(result.rsync_port.unwrap().0, 8730);
    }

    #[test]
    fn parse_global_rsync_port_default() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).unwrap();
        assert!(result.rsync_port.is_none());
    }

    #[test]
    fn parse_global_rsync_port_atoi_leniency() {
        // upstream: loadparm.c:568-570 - `port` is P_INTEGER, parsed with
        // atoi(), so "abc" yields 0 (the default port) rather than an error.
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("port = abc\n[mod]\npath = {}\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.rsync_port.map(|(port, _)| port), Some(0));
    }

    #[test]
    fn parse_global_rsync_port_duplicate_last_wins() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "port = 8730\nport = 9999\n[mod]\npath = {}\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.rsync_port.map(|(port, _)| port), Some(9999));
    }

    #[test]
    fn parse_module_log_file_absolute() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let log_file_path = abs("/var/log/rsync-mod.log");
        let config = format!(
            "[mod]\npath = {}\nlog file = {log_file_path}\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).unwrap();
        assert_eq!(
            result.modules[0].log_file,
            Some(PathBuf::from(&log_file_path))
        );
    }

    /// A relative `log file` is kept verbatim, so the daemon opens it against
    /// its own working directory.
    ///
    /// upstream: log.c:316 log_init() assigns `lp_log_file(module_id)` -
    /// loadparm.c's stored string - to `logfile_name`, and log.c:259
    /// logfile_open() opens that string unchanged. Rebasing it on the config
    /// file's directory prefixes a path that is already relative to the
    /// daemon's cwd, and the resulting open fails with ENOENT.
    #[test]
    fn parse_module_log_file_relative_is_kept_verbatim() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\nlog file = rsync-mod.log\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).unwrap();
        assert_eq!(
            result.modules[0].log_file,
            Some(PathBuf::from("rsync-mod.log"))
        );
    }

    /// The global `log file` half takes the same rule as the module half.
    ///
    /// upstream reads both through one accessor (`lp_log_file`), so the
    /// daemon-wide log opened at startup and the per-module log opened after
    /// `log_init(1)` must name the same file for the same config line.
    #[test]
    fn parse_global_log_file_relative_is_kept_verbatim() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "log file = rsyncd.log\n\n[mod]\npath = {}\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            result.log_file.as_ref().map(|(path, _)| path.as_path()),
            Some(Path::new("rsyncd.log"))
        );
        assert_eq!(
            result.modules[0].log_file,
            Some(PathBuf::from("rsyncd.log"))
        );
    }

    #[test]
    fn parse_module_log_file_duplicate_last_wins() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\nlog file = {}\nlog file = {}\n",
            path.display(),
            abs("/a.log"),
            abs("/b.log")
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            result.modules[0].log_file,
            Some(PathBuf::from(abs("/b.log")))
        );
    }

    #[test]
    fn parse_module_log_file_default_none() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).unwrap();
        assert!(result.modules[0].log_file.is_none());
    }

    /// Modules may legitimately serve the filesystem root.
    ///
    /// upstream: loadparm.c stores `path = /` verbatim (P_PATH only strips
    /// trailing slashes when `len > 1`, so the bare `/` is preserved), and
    /// clientserver.c serves it directly when `use chroot = no`. oc-rsync
    /// must accept the same form for wire-compatible daemon configs.
    #[test]
    #[cfg(unix)]
    fn parse_module_path_root_without_chroot() {
        let config = "[root]\npath = /\nuse chroot = no\n";
        let file = write_config(config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.modules.len(), 1);
        assert_eq!(result.modules[0].name, "root");
        assert_eq!(result.modules[0].path, PathBuf::from("/"));
        assert!(!result.modules[0].use_chroot);
    }

    /// Upstream tolerates `path = /` with `use chroot = yes` as well: the
    /// resulting `chroot("/")` is a no-op rather than an error, and the parser
    /// must not reject the configuration on that basis.
    #[test]
    #[cfg(unix)]
    fn parse_module_path_root_with_chroot() {
        let config = "[root]\npath = /\nuse chroot = yes\n";
        let file = write_config(config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.modules.len(), 1);
        assert_eq!(result.modules[0].path, PathBuf::from("/"));
        assert!(result.modules[0].use_chroot);
    }

    /// `&include` of a missing file must name the unresolved path. The error
    /// surfaces the include site (parent file + line) and the underlying I/O
    /// failure rather than the generic `expected 'key = value'` rejection.
    #[test]
    fn parse_amp_include_missing_file_reports_path() {
        let dir = TempDir::new().expect("create temp dir");
        let missing = dir.path().join("does_not_exist.conf");

        let main_config = format!("&include {}\n", missing.display());
        let main_file = write_config(&main_config);

        let err = parse_config_modules(main_file.path()).expect_err("should fail");
        let message = err.to_string();
        assert!(
            message.contains(&missing.display().to_string()),
            "error must name the missing include path: {message}"
        );
        assert!(
            message.contains("&include"),
            "error must name the &include directive: {message}"
        );
        assert!(
            !message.contains("expected 'key = value'"),
            "error must not fall back to the generic key=value rejection: {message}"
        );
    }

    /// Circular includes spelled with the upstream `&include` syntax must be
    /// detected and the offending file path must appear in the error.
    #[test]
    fn parse_amp_include_circular_detected() {
        let dir = TempDir::new().expect("create temp dir");
        let parent_path = dir.path().join("parent.conf");
        let child_path = dir.path().join("child.conf");

        let parent_content = format!("&include {}\n", child_path.display());
        let child_content = format!("&include {}\n", parent_path.display());
        fs::write(&parent_path, &parent_content).expect("write parent");
        fs::write(&child_path, &child_content).expect("write child");

        let err = parse_config_modules(&parent_path).expect_err("should fail");
        let message = err.to_string();
        assert!(
            message.contains("recursive include"),
            "error must flag the recursive include: {message}"
        );
        assert!(
            message.contains(&parent_path.display().to_string())
                || message.contains(
                    &parent_path
                        .canonicalize()
                        .unwrap_or_else(|_| parent_path.clone())
                        .display()
                        .to_string(),
                ),
            "error must name the offending file: {message}"
        );
    }

    /// An `&include` directive placed after a module section is opened must
    /// preserve declaration order: the parent module appears first, then any
    /// modules pulled in by the included file.
    #[test]
    fn parse_amp_include_preserves_module_order() {
        let dir = TempDir::new().expect("create temp dir");
        let parent_path = dir.path().join("parent");
        let child_path = dir.path().join("child");
        let inc_path = dir.path().join("inc.conf");
        fs::create_dir(&parent_path).expect("create parent dir");
        fs::create_dir(&child_path).expect("create child dir");

        let included = format!("[child_mod]\npath = {}\n", child_path.display());
        fs::write(&inc_path, &included).expect("write included");

        let main_config = format!(
            "[parent_mod]\npath = {}\n&include {}\n",
            parent_path.display(),
            inc_path.display(),
        );
        let main_file = write_config(&main_config);

        let result = parse_config_modules(main_file.path()).expect("parse succeeds");
        assert_eq!(result.modules.len(), 2);
        assert_eq!(result.modules[0].name, "parent_mod");
        assert_eq!(result.modules[1].name, "child_mod");
    }

    /// `&merge` shares the inclusion path with `&include`; missing-file errors
    /// must name both the `&merge` directive and the unresolved path.
    #[test]
    fn parse_amp_merge_missing_file_reports_path() {
        let dir = TempDir::new().expect("create temp dir");
        let missing = dir.path().join("absent.inc");

        let main_config = format!("&merge {}\n", missing.display());
        let main_file = write_config(&main_config);

        let err = parse_config_modules(main_file.path()).expect_err("should fail");
        let message = err.to_string();
        assert!(
            message.contains(&missing.display().to_string()),
            "error must name the missing merge path: {message}"
        );
        assert!(
            message.contains("&merge"),
            "error must name the &merge directive: {message}"
        );
    }

    /// An empty `&include` value reports the directive the user wrote so
    /// `&include\n` does not masquerade as a legacy `include =` failure.
    #[test]
    fn parse_amp_include_empty_value_names_directive() {
        let file = write_config("&include =\n");
        let err = parse_config_modules(file.path()).expect_err("should fail");
        let message = err.to_string();
        assert!(
            message.contains("'&include'") && message.contains("must not be empty"),
            "error must name the &include directive: {message}"
        );
    }

    /// Parameter-name matching must fold whitespace and case exactly like
    /// upstream `strwiEQ` (loadparm.c:405), so every spacing/case variant of a
    /// label collapses to the same canonical form. This is why `read only`,
    /// `readonly`, and `Read Only` all address the same parameter.
    #[test]
    fn normalize_param_name_folds_whitespace_and_case() {
        assert_eq!(normalize_param_name("read only"), "readonly");
        assert_eq!(normalize_param_name("readonly"), "readonly");
        assert_eq!(normalize_param_name("Read Only"), "readonly");
        assert_eq!(normalize_param_name("READONLY"), "readonly");
        assert_eq!(normalize_param_name("  read   only  "), "readonly");
        assert_eq!(normalize_param_name("read\tonly"), "readonly");
        // upstream isSpace()==C isspace() also folds the vertical tab.
        assert_eq!(normalize_param_name("read\u{0B}only"), "readonly");
    }

    /// `strwiEQ` skips only whitespace - never underscores or hyphens - and the
    /// generated labels already have underscores rewritten to spaces
    /// (daemon-parm.awk). An underscore is therefore significant: `read_only`
    /// stays distinct from the `read only` parameter and must NOT be folded away.
    #[test]
    fn normalize_param_name_preserves_underscore_and_hyphen() {
        assert_eq!(normalize_param_name("read_only"), "read_only");
        assert_eq!(normalize_param_name("Read_Only"), "read_only");
        assert_eq!(normalize_param_name("post-xfer exec"), "post-xferexec");
    }

    /// Whitespace- and case-variant spellings of a parameter name resolve to
    /// the same directive, matching upstream 3.4.4 which accepts `readonly`,
    /// `Read   Only`, and `read<TAB>only` as synonyms for `read only`.
    #[test]
    fn parse_module_read_only_whitespace_insensitive() {
        for spelling in ["readonly", "Read   Only", "read\tonly", "READ ONLY"] {
            let dir = TempDir::new().expect("create temp dir");
            let path = dir.path().join("data");
            fs::create_dir(&path).expect("create dir");

            let config = format!("[mod]\npath = {}\n{spelling} = no\n", path.display());
            let file = write_config(&config);
            let result = parse_config_modules(file.path()).expect("parse succeeds");
            assert!(
                !result.modules[0].read_only,
                "'{spelling}' must resolve to the read only parameter",
            );
        }
    }

    /// An underscore in a parameter name is significant. Upstream 3.4.4 logs
    /// `Unknown Parameter encountered: "read_only"` and ignores the line
    /// (loadparm.c:488 map_parameter()), so `read_only` must NOT set the read only parameter,
    /// which retains its default of true.
    #[test]
    fn parse_module_read_only_underscore_is_not_a_synonym() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("[mod]\npath = {}\nread_only = no\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(
            result.modules[0].read_only,
            "underscore name must be ignored, leaving read only at its default",
        );
    }

    /// The whitespace-insensitive match is shared by every parameter, not just
    /// booleans: a multi-word string directive spelled without its space still
    /// resolves. `hostsallow` must populate the same list as `hosts allow`.
    #[test]
    fn parse_module_hosts_allow_whitespace_insensitive() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "[mod]\npath = {}\nHOSTS  ALLOW = 10.0.0.0/8 192.168.0.0/16\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            result.modules[0].hosts_allow.len(),
            2,
            "'HOSTS  ALLOW' must resolve to the hosts allow parameter",
        );
    }

    /// Regression guard for the config-parser consolidation: the daemon once
    /// carried a second, weaker `rsyncd.conf` parser whose name matching only
    /// lowercased the directive (never folding interior whitespace), so it
    /// rejected the collapsed spelling `maxconnections`. The surviving parser
    /// folds whitespace exactly like upstream `strwiEQ`, so every spacing
    /// variant of an integer directive - like the multi-word `max connections`
    /// - resolves to the same parameter and yields an identical value.
    #[test]
    fn parse_module_max_connections_whitespace_insensitive() {
        for spelling in ["max connections", "maxconnections", "Max  Connections"] {
            let dir = TempDir::new().expect("create temp dir");
            let path = dir.path().join("data");
            fs::create_dir(&path).expect("create dir");

            let config = format!("[mod]\npath = {}\n{spelling} = 10\n", path.display());
            let file = write_config(&config);
            let result = parse_config_modules(file.path()).expect("parse succeeds");
            assert_eq!(
                result.modules[0].max_connections,
                MaxConnections::Limited(NonZeroU32::new(10).expect("non-zero")),
                "'{spelling}' must resolve to the max connections parameter",
            );
        }
    }

    // upstream: daemon-parm.txt classifies each parameter P_GLOBAL or P_LOCAL.
    // The `Globals:` block is valid only before the first module; everything in
    // the `Locals:` block may be set per-module. This test pins that boundary so
    // a parameter cannot silently drift across it: the daemon-wide params stay
    // global-only, while representative P_LOCAL params - including the ones oc
    // currently accepts only in the global section (reverse lookup, lock file,
    // syslog tag, syslog facility) - are never treated as global-only.
    //
    // The parser always normalizes a directive key (folding whitespace, lower-
    // casing) before classifying it, so this test feeds each name through
    // `normalize_param_name` exactly as production does; a multi-word name like
    // `daemon chroot` only ever reaches `is_global_only_directive` in its folded
    // `daemonchroot` form.
    #[test]
    fn global_only_classification_matches_upstream_parm_table() {
        for global in [
            "address",
            "daemon chroot",
            "daemon gid",
            "daemon uid",
            "motd file",
            "pid file",
            "socket options",
            "listen backlog",
            "port",
            "proxy protocol",
            "proxy protocol hosts",
        ] {
            assert!(
                is_global_only_directive(&normalize_param_name(global)),
                "'{global}' is P_GLOBAL in upstream daemon-parm.txt and must be global-only",
            );
        }

        for local in [
            "path",
            "read only",
            "uid",
            "gid",
            "hosts allow",
            "reverse lookup",
            "lock file",
            "syslog tag",
            "syslog facility",
        ] {
            assert!(
                !is_global_only_directive(&normalize_param_name(local)),
                "'{local}' is P_LOCAL in upstream daemon-parm.txt and is valid per-module",
            );
        }
    }

    // upstream: loadparm.c:do_parameter - a P_LOCAL parameter set inside a module
    // overrides the global default for that module only. This is the semantic the
    // P_GLOBAL/P_LOCAL split protects: the value must reach the module, not be
    // rejected as a global-only directive.
    #[test]
    fn local_param_in_module_overrides_global_default() {
        let dir = TempDir::new().expect("create temp dir");
        let inherited = dir.path().join("inherited");
        let overridden = dir.path().join("overridden");
        fs::create_dir(&inherited).expect("create inherited dir");
        fs::create_dir(&overridden).expect("create overridden dir");

        let config = format!(
            "read only = yes\n\
             [inherited]\n\
             path = {}\n\
             [overridden]\n\
             path = {}\n\
             read only = no\n",
            inherited.display(),
            overridden.display(),
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.modules.len(), 2);
        assert!(
            result.modules[0].read_only,
            "module without an override inherits the global P_LOCAL default",
        );
        assert!(
            !result.modules[1].read_only,
            "module-level P_LOCAL directive overrides the global default",
        );
    }

    // WHY: upstream daemon-parm.txt marks `uid`/`gid` P_LOCAL, so a value in the
    // global section is the default `lp_uid(module_id)`/`lp_gid(module_id)` every
    // module inherits (clientserver.c:873,884). A root daemon only drops a module
    // to `nobody` when that per-module value is unset (`am_root ? NOBODY_USER`).
    // Regression guard: mapping the global `uid`/`gid` to the process-wide daemon
    // drop instead made a root daemon silently run every uid-less module as
    // nobody even under `uid = 0`, leaving nobody-owned files upstream keeps as
    // root. The default MUST reach the module so the drop resolves to root.
    #[test]
    fn global_uid_gid_seed_module_default() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!("uid = 0\ngid = 0\n[mod]\npath = {}\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(
            result.modules[0].uid,
            Some(0),
            "module without an explicit uid inherits the global P_LOCAL uid default",
        );
        assert_eq!(
            result.modules[0].gid,
            Some(GidSetting::List(vec![0])),
            "module without an explicit gid inherits the global P_LOCAL gid default",
        );
        assert!(
            result.daemon_uid.is_none() && result.daemon_gid.is_none(),
            "bare `uid`/`gid` are P_LOCAL and must NOT arm the process-wide daemon drop",
        );
    }

    // WHY: upstream clientserver.c:875 - an explicit per-module `uid` overrides
    // the inherited global default, exactly like every other P_LOCAL parameter.
    #[test]
    fn module_uid_overrides_global_uid_default() {
        let dir = TempDir::new().expect("create temp dir");
        let inherited = dir.path().join("inherited");
        let overridden = dir.path().join("overridden");
        fs::create_dir(&inherited).expect("create inherited dir");
        fs::create_dir(&overridden).expect("create overridden dir");

        let config = format!(
            "uid = 0\n[inherited]\npath = {}\n[overridden]\npath = {}\nuid = 1000\n",
            inherited.display(),
            overridden.display(),
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.modules[0].uid, Some(0), "inherits global default");
        assert_eq!(result.modules[1].uid, Some(1000), "module override wins");
    }

    // WHY: upstream daemon-parm.txt marks `daemon_uid`/`daemon_gid` P_GLOBAL;
    // `daemon uid` sets the process-wide drop oc's listener applies once before
    // the accept loop (upstream applies it per connection, clientserver.c:1606),
    // and must NOT leak into per-module uid defaults. Keeps the two identity
    // mechanisms cleanly separated.
    #[test]
    fn daemon_uid_directive_is_process_wide_not_module_default() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");

        let config = format!(
            "daemon uid = 0\ndaemon gid = 0\n[mod]\npath = {}\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(
            result.modules[0].uid, None,
            "`daemon uid` is P_GLOBAL and must not seed the per-module uid default",
        );
        assert_eq!(
            result.modules[0].gid, None,
            "`daemon gid` must not seed module gid"
        );
        assert!(
            result.daemon_uid.is_some(),
            "`daemon uid` must arm the process-wide daemon drop",
        );
    }

    /// upstream: authenticate.c:379-380 - `if (!users || !*users) return "";`
    /// An empty `auth users` loads and leaves the module open; it is not a
    /// configuration error.
    #[test]
    fn parse_empty_module_auth_users_means_no_restriction() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");
        let config = format!("[mod]\npath = {}\nauth users =\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("empty auth users must load");
        assert!(!result.modules[0].requires_authentication());
    }

    /// `auth users` is P_LOCAL (daemon-parm.txt:20), so a module's empty value
    /// replaces the inherited global list rather than falling back to it.
    #[test]
    fn parse_empty_module_auth_users_overrides_the_global_list() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");
        let config = format!(
            "auth users = alice\n[mod]\npath = {}\nauth users =\n",
            path.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(!result.modules[0].requires_authentication());
    }

    /// A global empty `auth users` loads and imposes nothing.
    #[test]
    fn parse_empty_global_auth_users_means_no_restriction() {
        let dir = TempDir::new().expect("create temp dir");
        let path = dir.path().join("data");
        fs::create_dir(&path).expect("create dir");
        let config = format!("auth users =\n[mod]\npath = {}\n", path.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("empty global must load");
        assert!(!result.modules[0].requires_authentication());
    }

    /// A global `auth users` is a P_LOCAL default (daemon-parm.txt:20): every
    /// module that omits its own `auth users` must inherit it and therefore
    /// require authentication (authenticate.c:352 auth_server reads
    /// lp_auth_users). Before this was wired, the global directive was silently
    /// dropped and such modules were left open - a fail-open security hole. A
    /// module that declares its own `auth users` still overrides the default.
    #[test]
    fn parse_global_auth_users_inherited_as_module_default() {
        let dir = TempDir::new().expect("create temp dir");
        let secrets = dir.path().join("rsyncd.secrets");
        fs::write(&secrets, "alice:pw\ncarol:pw\n").expect("write secrets");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&secrets, fs::Permissions::from_mode(0o600))
                .expect("chmod secrets");
        }

        let open = dir.path().join("open");
        let own = dir.path().join("own");
        fs::create_dir(&open).expect("create open dir");
        fs::create_dir(&own).expect("create own dir");

        let config = format!(
            "auth users = alice\nsecrets file = {secrets}\n\
             [inherits]\npath = {open}\n\
             [overrides]\npath = {own}\nauth users = carol\n",
            secrets = secrets.display(),
            open = open.display(),
            own = own.display(),
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        let inherits = result
            .modules
            .iter()
            .find(|m| m.name == "inherits")
            .expect("inherits module parsed");
        assert_eq!(
            inherits.auth_users.len(),
            1,
            "module without its own 'auth users' must inherit the global default and require auth",
        );
        assert_eq!(inherits.auth_users[0].username, "alice");
        assert!(
            inherits.secrets_file.is_some(),
            "inherited auth must also inherit the global secrets file",
        );

        let overrides = result
            .modules
            .iter()
            .find(|m| m.name == "overrides")
            .expect("overrides module parsed");
        assert_eq!(
            overrides.auth_users.len(),
            1,
            "module with its own 'auth users' keeps exactly its list",
        );
        assert_eq!(
            overrides.auth_users[0].username, "carol",
            "a module-level 'auth users' overrides the global default",
        );
    }

    /// A section name keeps its internal whitespace, collapsed to one space per
    /// run, because that is the name clients must send to reach the module.
    ///
    /// upstream: params.c:Section() - the `isspace(c)` arm writes a single ' '
    /// per whitespace region and then eats the rest of that region, so
    /// `[my   module]` is the module `my module`. Verified against rsync 3.4.4:
    /// the daemon starts without a warning and lists the name as `my module`.
    #[test]
    fn parse_section_name_collapses_internal_whitespace_run() {
        let dir = TempDir::new().expect("create temp dir");
        let mpath = dir.path().join("data");
        fs::create_dir(&mpath).expect("create module dir");

        let config = format!("[my   module]\npath = {}\n", mpath.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.modules.len(), 1);
        assert_eq!(
            result.modules[0].name, "my module",
            "a whitespace run inside a section name collapses to exactly one space",
        );
    }

    /// Whitespace between the brackets and the name is not part of the name.
    ///
    /// upstream: params.c:Section() - `EatWhitespace()` consumes the run after
    /// the '[' and the `end`/`i` split drops the run before the ']'.
    #[test]
    fn parse_section_name_trims_surrounding_whitespace() {
        let dir = TempDir::new().expect("create temp dir");
        let mpath = dir.path().join("data");
        fs::create_dir(&mpath).expect("create module dir");

        let config = format!("[   spaced module \t ]\npath = {}\n", mpath.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.modules.len(), 1);
        assert_eq!(result.modules[0].name, "spaced module");
    }

    /// Tabs and mixed runs collapse just like plain spaces.
    ///
    /// upstream: params.c:Section() branches on C `isspace()`, which treats a
    /// tab, a form feed, and a vertical tab exactly like a space, so the run is
    /// replaced by a single 0x20 regardless of what it was made of.
    #[test]
    fn parse_section_name_collapses_tabs_and_mixed_runs() {
        let dir = TempDir::new().expect("create temp dir");
        let mpath = dir.path().join("data");
        fs::create_dir(&mpath).expect("create module dir");

        let config = format!("[a\t \x0Bb \x0C c]\npath = {}\n", mpath.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.modules.len(), 1);
        assert_eq!(result.modules[0].name, "a b c");
    }

    /// Collapsing is applied to the raw header text, never to a name that is
    /// already free of whitespace.
    ///
    /// upstream: params.c:Section() copies every non-`isspace()` byte verbatim.
    #[test]
    fn collapse_section_name_matches_upstream_scanner() {
        assert_eq!(collapse_section_name("my   module"), "my module");
        assert_eq!(collapse_section_name("  padded  "), "padded");
        assert_eq!(collapse_section_name("a\t\tb"), "a b");
        assert_eq!(collapse_section_name("plain"), "plain");
        assert_eq!(collapse_section_name("   "), "");
    }

    /// Collapsing must not turn an all-whitespace header into a nameless module.
    ///
    /// upstream: params.c:Section() rejects a zero-length name outright
    /// ("Empty section name in config file."), and after collapsing `[   ]` has
    /// exactly that.
    #[test]
    fn parse_whitespace_only_section_name_is_rejected() {
        let file = write_config("[   ]\npath = /tmp\n");
        let error = parse_config_modules(file.path()).expect_err("empty name is rejected");
        assert!(
            error.to_string().contains("module name must be non-empty"),
            "unexpected error: {error}",
        );
    }

    /// REGRESSION GUARD: module lookup stays byte-exact against the collapsed
    /// name. Do not add whitespace-insensitive or case-insensitive matching.
    ///
    /// The collapse only changes how the `[section]` header is scanned; it does
    /// not make the name fuzzy. Verified against rsync 3.4.4 with a module
    /// declared as `[my   module]`: requesting `my module` transfers (exit 0)
    /// while `mymodule`, `my   module`, `MY MODULE`, and `MyModule` each get
    /// `@ERROR: Unknown module '<name>'` (exit 5). `strwiEQ` governs parameter
    /// name matching (loadparm.c:405), never module lookup, which compares with
    /// `strcmp` - mirrored by the `module.name == request` test in
    /// `module_access/request.rs`.
    #[test]
    fn parse_section_name_lookup_stays_exact() {
        let dir = TempDir::new().expect("create temp dir");
        let mpath = dir.path().join("data");
        fs::create_dir(&mpath).expect("create module dir");

        let config = format!("[my   module]\npath = {}\n", mpath.display());
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        let lookup = |request: &str| result.modules.iter().any(|module| module.name == request);

        assert!(lookup("my module"), "the collapsed name must resolve");
        for request in ["mymodule", "my   module", "MY MODULE", "MyModule"] {
            assert!(
                !lookup(request),
                "'{request}' must not resolve to 'my module' - lookup is exact",
            );
        }
    }

    /// A directive repeated inside one module section keeps its last value and
    /// the config still loads.
    ///
    /// upstream: loadparm.c:516-608 do_parameter() has no seen-set and no
    /// duplicate check - it resolves the parameter pointer from parm_table and
    /// assigns unconditionally (`case P_STRING: string_set(parm_ptr,
    /// parmvalue)`). rsync 3.4.4 starts and serves the second `path` for a
    /// module that declares `path` twice, so rejecting the file would refuse a
    /// configuration upstream accepts.
    #[test]
    fn repeated_module_directive_keeps_last_value() {
        let dir = TempDir::new().expect("create temp dir");
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        fs::create_dir(&first).expect("create first");
        fs::create_dir(&second).expect("create second");

        let config = format!(
            "[data]\npath = {}\npath = {}\n",
            first.display(),
            second.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.modules.len(), 1);
        assert_eq!(result.modules[0].name, "data");
        assert_eq!(result.modules[0].path, second);
    }

    /// A repeated `[section]` header re-opens the module the first header
    /// created, so the two blocks merge into one module.
    ///
    /// upstream: loadparm.c:add_a_section:452-472 - "it might already exist":
    /// `if (name) { i = getsectionbyname(name); if (i >= 0) return i; }` returns
    /// the existing section index instead of adding a second one. rsync 3.4.4
    /// starts and serves a single `data` module for a file that names `[data]`
    /// twice.
    #[test]
    fn repeated_section_header_merges_into_one_module() {
        let dir = TempDir::new().expect("create temp dir");
        let data = dir.path().join("data");
        let other = dir.path().join("other");
        fs::create_dir(&data).expect("create data");
        fs::create_dir(&other).expect("create other");

        let config = format!(
            "[data]\npath = {}\ncomment = first\n[other]\npath = {}\n[data]\ncomment = second\nread only = no\n",
            data.display(),
            other.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.modules.len(), 2);
        let merged = result
            .modules
            .iter()
            .find(|module| module.name == "data")
            .expect("data module");
        assert_eq!(merged.path, data);
        assert_eq!(merged.comment.as_deref(), Some("second"));
        assert!(!merged.read_only);
        assert_eq!(
            result.modules.iter().filter(|m| m.name == "data").count(),
            1,
            "the second header must re-open the module, not declare a new one"
        );
    }

    /// A repeated global directive replaces the previous value rather than
    /// accumulating alongside it.
    ///
    /// upstream: `motd_file` is a P_STRING slot written by
    /// loadparm.c:589-591 `string_set(parm_ptr, parmvalue)`, so the daemon
    /// greets with the last file only. rsync 3.4.4 prints "two" for a config
    /// whose first `motd file` holds "one" and whose second holds "two";
    /// printing "one two" would send bytes upstream never sends.
    #[test]
    fn repeated_global_motd_file_replaces_previous_value() {
        let dir = TempDir::new().expect("create temp dir");
        let first = dir.path().join("first.motd");
        let second = dir.path().join("second.motd");
        fs::write(&first, "one\n").expect("write first motd");
        fs::write(&second, "two\n").expect("write second motd");

        let config = format!(
            "motd file = {}\nmotd file = {}\n",
            first.display(),
            second.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert_eq!(result.motd_lines, vec!["two".to_owned()]);
    }

    // The QUIC listener presents ONE certificate on a UDP socket shared by every
    // module, so its identity is a property of the listener, not of any module.
    // These tests pin that: the directives store on the global config, resolve
    // their paths exactly like the other global path directives, and are refused
    // inside a module section where a per-module certificate could not be served.
    #[cfg(feature = "quic")]
    #[test]
    fn parse_quic_cert_and_key_files_into_global_config() {
        let config = format!(
            "quic cert file = {}\nquic key file = {}\n",
            abs("/etc/oc-rsync/quic/server.pem"),
            abs("/etc/oc-rsync/quic/server.key"),
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        let (cert, _) = result.quic_cert_file.expect("quic cert file stored");
        let (key, _) = result.quic_key_file.expect("quic key file stored");
        assert_eq!(cert, PathBuf::from(abs("/etc/oc-rsync/quic/server.pem")));
        assert_eq!(key, PathBuf::from(abs("/etc/oc-rsync/quic/server.key")));
    }

    // Whitespace between the words is folded, so the spaced directive matches the
    // same parameter as `pid file` / `secrets file` do - the naming convention the
    // design note requires (docs/design/quic-transport-policy.md, decision A).
    #[cfg(feature = "quic")]
    #[test]
    fn parse_quic_directives_fold_internal_whitespace() {
        let config = format!(
            "quic  cert\tfile = {}\nquic\tkey  file = {}\n",
            abs("/srv/cert.pem"),
            abs("/srv/key.pem"),
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        assert!(result.quic_cert_file.is_some());
        assert!(result.quic_key_file.is_some());
    }

    // A relative path resolves against the config file's directory, exactly like
    // `pid file` / `lock file`; the shared `resolve_config_relative_path` is reused.
    #[cfg(feature = "quic")]
    #[test]
    fn parse_quic_cert_file_resolves_relative_to_config_dir() {
        let dir = TempDir::new().expect("create temp dir");
        let config_path = dir.path().join("rsyncd.conf");
        std::fs::write(&config_path, "quic cert file = quic/server.pem\n").expect("write config");

        let result = parse_config_modules(&config_path).expect("parse succeeds");
        let (cert, _) = result.quic_cert_file.expect("quic cert file stored");
        assert_eq!(cert, dir.path().join("quic/server.pem"));
    }

    #[cfg(feature = "quic")]
    #[test]
    fn parse_quic_cert_file_in_module_scope_is_config_error() {
        let config = format!(
            "[data]\npath = {}\nquic cert file = {}\n",
            abs("/srv/data"),
            abs("/etc/oc-rsync/quic/server.pem"),
        );
        let file = write_config(&config);
        let error = parse_config_modules(file.path())
            .expect_err("module-scoped quic cert file is a config error");
        assert!(
            error.to_string().contains("global-only"),
            "unexpected error: {error}"
        );
    }

    #[cfg(feature = "quic")]
    #[test]
    fn parse_quic_key_file_in_module_scope_is_config_error() {
        let config = format!(
            "[data]\npath = {}\nquic key file = {}\n",
            abs("/srv/data"),
            abs("/etc/oc-rsync/quic/server.key"),
        );
        let file = write_config(&config);
        let error = parse_config_modules(file.path())
            .expect_err("module-scoped quic key file is a config error");
        assert!(
            error.to_string().contains("global-only"),
            "unexpected error: {error}"
        );
    }

    #[cfg(feature = "quic")]
    #[test]
    fn parse_quic_cert_file_empty_value_is_config_error() {
        let file = write_config("quic cert file =\n");
        parse_config_modules(file.path())
            .expect_err("empty quic cert file directive is a config error");
    }

    // `quic client ca file` (mutual TLS, oc extension) stores on the global
    // config exactly like `quic cert file` / `quic key file`, so the listener
    // can require and verify a client certificate against it.
    #[cfg(feature = "quic")]
    #[test]
    fn parse_quic_client_ca_file_into_global_config() {
        let config = format!(
            "quic client ca file = {}\n",
            abs("/etc/oc-rsync/quic/clients.pem"),
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");

        let (ca, _) = result
            .quic_client_ca_file
            .expect("quic client ca file stored");
        assert_eq!(ca, PathBuf::from(abs("/etc/oc-rsync/quic/clients.pem")));
    }

    // A per-module `quic client ca file` cannot be honoured (the QUIC listener
    // is shared across modules), so it is a hard config error like the other
    // QUIC identity directives.
    #[cfg(feature = "quic")]
    #[test]
    fn parse_quic_client_ca_file_in_module_scope_is_config_error() {
        let config = format!(
            "[data]\npath = {}\nquic client ca file = {}\n",
            abs("/srv/data"),
            abs("/etc/oc-rsync/quic/clients.pem"),
        );
        let file = write_config(&config);
        let error = parse_config_modules(file.path())
            .expect_err("module-scoped quic client ca file is a config error");
        assert!(
            error.to_string().contains("global-only"),
            "unexpected error: {error}"
        );
    }

    #[cfg(feature = "quic")]
    #[test]
    fn parse_quic_client_ca_file_empty_value_is_config_error() {
        let file = write_config("quic client ca file =\n");
        parse_config_modules(file.path())
            .expect_err("empty quic client ca file directive is a config error");
    }

    /// Creates the `data` directory every section-model test module serves.
    fn section_model_data_dir(dir: &TempDir) -> String {
        let data = dir.path().join("data");
        fs::create_dir_all(&data).expect("create data dir");
        data.display().to_string()
    }

    fn module_named<'a>(result: &'a ParsedConfigModules, name: &str) -> &'a ModuleDefinition {
        result
            .modules
            .iter()
            .find(|module| module.name == name)
            .unwrap_or_else(|| panic!("module '{name}' present"))
    }

    #[test]
    fn string_global_copied_at_section_creation_beats_a_later_global() {
        // upstream: loadparm.c:397-401 init_section() copies `Vars.l` into the
        // new section, and FN_LOCAL_STRING (loadparm.c:350-351) returns that
        // copy whenever it is non-NULL. A `hosts allow` in force when `[early]`
        // was created is the one it enforces; a later global rewrite must not
        // widen or narrow its access list.
        let dir = TempDir::new().expect("create temp dir");
        let data = section_model_data_dir(&dir);
        let file = write_config(&format!(
            "use chroot = no\nhosts allow = 10.0.0.1\n[early]\npath = {data}\n\
             [global]\nhosts allow = 10.0.0.2 10.0.0.3\n[late]\npath = {data}\n"
        ));

        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(module_named(&result, "early").hosts_allow.len(), 1);
        assert_eq!(module_named(&result, "late").hosts_allow.len(), 2);
    }

    #[test]
    fn string_global_with_builtin_default_is_not_taken_from_a_later_global() {
        // upstream: daemon-parm.txt gives `log format` a non-NULL default, so
        // the section's init_section() copy is never NULL and FN_LOCAL_STRING
        // never falls back to the final `Vars.l` for it.
        let dir = TempDir::new().expect("create temp dir");
        let data = section_model_data_dir(&dir);
        let file = write_config(&format!(
            "use chroot = no\n[early]\npath = {data}\n[global]\nlog format = %f\n"
        ));

        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            module_named(&result, "early").log_format.as_deref(),
            Some("%o %h [%a] %m (%u) %f %l")
        );
    }

    #[test]
    fn refuse_options_copied_at_section_creation_beats_a_later_global() {
        // upstream: `refuse options` is a NULL-default P_LOCAL string, so the
        // value copied at section creation wins over the final global one.
        let dir = TempDir::new().expect("create temp dir");
        let data = section_model_data_dir(&dir);
        let file = write_config(&format!(
            "use chroot = no\nrefuse options = delete\n[early]\npath = {data}\n\
             [global]\nrefuse options = compress\n"
        ));

        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            module_named(&result, "early").refuse_options,
            vec!["delete"]
        );
    }

    #[test]
    fn secrets_file_declared_after_an_auth_module_is_its_fallback() {
        // upstream: `secrets file` is a NULL-default P_LOCAL string. A module
        // created before any global `secrets file` has a NULL copy, so
        // FN_LOCAL_STRING reads the final global value when the client
        // authenticates (authenticate.c:216). The config is valid upstream.
        let dir = TempDir::new().expect("create temp dir");
        let data = section_model_data_dir(&dir);
        let secrets = dir.path().join("rsyncd.secrets");
        fs::write(&secrets, "alice:pw\n").expect("write secrets");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&secrets, fs::Permissions::from_mode(0o600))
                .expect("chmod secrets");
        }
        let file = write_config(&format!(
            "use chroot = no\n[auth]\npath = {data}\nauth users = alice\n\
             [global]\nsecrets file = {}\n",
            secrets.display()
        ));

        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            module_named(&result, "auth").secrets_file.as_deref(),
            Some(secrets.as_path())
        );
    }

    #[test]
    fn included_file_globals_reach_the_modules_it_declares() {
        // upstream: params.c:include_config - `&include` pushes `Vars`, parses
        // the file into it, then pops. A `[mod]` the included file declares
        // after its own `hosts allow` / `auth users` copies them at creation,
        // and keeps them after `]pop` restores the includer's globals.
        let dir = TempDir::new().expect("create temp dir");
        let data = section_model_data_dir(&dir);
        let included = write_config(&format!(
            "hosts allow = 10.0.0.1\nread only = no\n[inc]\npath = {data}\n"
        ));
        let file = write_config(&format!(
            "use chroot = no\n&include {}\n[after]\npath = {data}\n",
            included.path().display()
        ));

        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let inc = module_named(&result, "inc");
        assert_eq!(
            inc.hosts_allow.len(),
            1,
            "the included file's own hosts allow"
        );
        assert!(!inc.read_only, "the included file's own read only");
        let after = module_named(&result, "after");
        assert!(
            after.hosts_allow.is_empty(),
            "`]pop` drops the included globals"
        );
        assert!(after.read_only, "`]pop` drops the included globals");
    }

    #[test]
    fn merged_file_local_defaults_and_globals_stay_in_force() {
        // upstream: params.c:include_config(val, 0) - `&merge` sends no
        // `]push`/`]pop`, so every parameter the merged file sets, P_GLOBAL or
        // P_LOCAL, stays in the shared `Vars` for the rest of the parse.
        let dir = TempDir::new().expect("create temp dir");
        let data = section_model_data_dir(&dir);
        let merged = write_config(
            "read only = no\nhosts deny = 10.9.9.9\ntimeout = 77\npid file = /run/merged.pid\n\
             reverse lookup = no\nlist = no\n",
        );
        let file = write_config(&format!(
            "use chroot = no\n&merge {}\n[mod]\npath = {data}\n",
            merged.path().display()
        ));

        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let module = module_named(&result, "mod");
        assert!(!module.read_only);
        assert!(!module.listable);
        assert!(!module.reverse_lookup);
        assert_eq!(module.hosts_deny.len(), 1);
        assert_eq!(module.timeout.map(NonZeroU64::get), Some(77));
        assert_eq!(
            result.pid_file.as_ref().map(|(path, _)| path.clone()),
            Some(PathBuf::from("/run/merged.pid"))
        );
        assert_eq!(
            result.daemon_timeout.as_ref().map(|(timeout, _)| *timeout),
            Some(NonZeroU64::new(77))
        );
    }

    #[test]
    fn merge_inside_a_module_keeps_applying_to_that_module() {
        // upstream: &merge does not touch bInGlobalSection/iSectionIndex
        // (params.c:include_config:441-446 only sends `]push` for &include), so
        // the merged file's parameters and the includer's following lines keep
        // applying to `[mod]`, and never become globals for `[other]`.
        let dir = TempDir::new().expect("create temp dir");
        let data = section_model_data_dir(&dir);
        let merged = write_config("hosts allow = 10.0.0.1\n");
        let file = write_config(&format!(
            "use chroot = no\n[mod]\npath = {data}\n&merge {}\nread only = no\n\
             [other]\npath = {data}\n",
            merged.path().display()
        ));

        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let module = module_named(&result, "mod");
        assert_eq!(module.hosts_allow.len(), 1);
        assert!(!module.read_only);
        let other = module_named(&result, "other");
        assert!(other.hosts_allow.is_empty());
        assert!(other.read_only);
    }

    #[test]
    fn include_inside_a_module_resumes_in_the_global_section() {
        // upstream: loadparm.c:do_section:616-617 - `]pop` sets
        // bInGlobalSection, so after an `&include` inside `[mod]` the
        // includer's following lines are globals that later sections copy.
        let dir = TempDir::new().expect("create temp dir");
        let data = section_model_data_dir(&dir);
        let included = write_config("# nothing\n");
        let file = write_config(&format!(
            "use chroot = no\n[mod]\npath = {data}\n&include {}\nread only = no\n\
             [other]\npath = {data}\n",
            included.path().display()
        ));

        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(module_named(&result, "mod").read_only);
        assert!(!module_named(&result, "other").read_only);
    }

    #[test]
    fn section_header_in_an_included_file_reopens_an_existing_module() {
        // upstream: loadparm.c:add_a_section - getsectionbyname() searches the
        // whole section list with strwiEQ, so `[MOD]` in an included file
        // re-opens the includer's `[mod]` instead of adding a second module.
        let dir = TempDir::new().expect("create temp dir");
        let data = section_model_data_dir(&dir);
        let included = write_config("[MOD]\ncomment = from include\n");
        let file = write_config(&format!(
            "use chroot = no\n[mod]\npath = {data}\n&include {}\n",
            included.path().display()
        ));

        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules.len(), 1);
        assert_eq!(result.modules[0].name, "mod");
        assert_eq!(result.modules[0].comment.as_deref(), Some("from include"));
    }

    #[test]
    fn line_without_equals_is_skipped_not_fatal() {
        // upstream: params.c:Parameter() - a line that ends before any '=' is
        // logged as "Ignoring badly formed line" and parsing continues, so a
        // stray line must not stop the daemon from starting.
        let dir = TempDir::new().expect("create temp dir");
        let data = section_model_data_dir(&dir);
        let file = write_config(&format!(
            "use chroot = no\nthis line has no equals sign\n[mod]\npath = {data}\n"
        ));

        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules.len(), 1);
    }

    #[test]
    fn text_after_a_section_header_is_ignored() {
        // upstream: params.c:Section() - EatComment() discards the rest of the
        // line once the ']' closes the name.
        let dir = TempDir::new().expect("create temp dir");
        let data = section_model_data_dir(&dir);
        let file = write_config(&format!(
            "use chroot = no\n[mod] trailing words\npath = {data}\n"
        ));

        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].name, "mod");
    }

    #[test]
    fn unknown_amp_directive_fails_the_load() {
        // upstream: params.c:parse_directives - only &include and &merge exist;
        // any other name logs "Unknown directive" and fails pm_process(), so a
        // misspelt `&incldue` cannot silently drop the file it names.
        let file = write_config("&incldue /nonexistent.conf\n");
        let error = parse_config_modules(file.path()).expect_err("unknown directive");
        assert!(
            error.to_string().contains("Unknown directive: &incldue."),
            "{error}"
        );
    }

    #[test]
    fn amp_directive_without_a_separator_is_skipped() {
        // upstream: params.c:Parameter() - a directive name that runs into the
        // end of the line never reaches parse_directives(); it is a badly
        // formed line and is skipped.
        let dir = TempDir::new().expect("create temp dir");
        let data = section_model_data_dir(&dir);
        let file = write_config(&format!("&include\n[mod]\npath = {data}\n"));

        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules.len(), 1);
    }

    #[test]
    fn empty_parameter_name_fails_the_load() {
        // upstream: params.c:Parameter() - "Invalid parameter name in config
        // file." returns False, which fails the whole load.
        let file = write_config("= value\n");
        parse_config_modules(file.path()).expect_err("empty parameter name");
    }

    #[test]
    fn empty_values_are_accepted_everywhere() {
        // upstream: loadparm.c:do_parameter - P_STRING/P_PATH values are
        // stored with string_set() and never checked for emptiness, and an
        // empty P_ENUM leaves the setting unchanged. Every line below loads.
        let dir = TempDir::new().expect("create temp dir");
        let data = section_model_data_dir(&dir);
        let file = write_config(&format!(
            "use chroot = no\nrefuse options =\nmotd file =\npid file =\nsecrets file =\n\
             incoming chmod =\noutgoing chmod =\nlock file =\nsyslog facility =\n\
             syslog tag =\naddress =\nuid =\ngid =\ndaemon uid =\ndaemon gid =\n\
             socket options =\ndaemon chroot =\n[mod]\npath = {data}\nsecrets file =\n\
             incoming chmod =\noutgoing chmod =\nlog file =\nexclude from =\n\
             include from =\nlock file =\nsyslog tag =\nsyslog facility =\n\
             refuse options =\nuid =\ngid =\n"
        ));

        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let module = &result.modules[0];
        assert!(module.refuse_options.is_empty());
        assert!(module.incoming_chmod.is_none());
        assert!(module.log_file.is_none());
        assert!(result.pid_file.is_none());
    }

    #[test]
    fn empty_value_clears_an_earlier_global() {
        // upstream: string_set() overwrites the earlier value with "", which
        // every consumer treats as unset (clientserver.c:1683 create_pid_file
        // and :1937 `*lp_bind_address()`).
        let file =
            write_config("pid file = /run/first.pid\npid file =\naddress = 127.0.0.1\naddress =\n");

        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.pid_file.is_none());
        assert!(result.bind_address.is_none());
    }

    #[test]
    fn empty_chmod_in_a_module_clears_the_global_default() {
        // upstream: clientserver.c:1339-1347 `if (*p && ...)` - an empty
        // module `incoming chmod` overrides the global one with no chmod.
        let dir = TempDir::new().expect("create temp dir");
        let data = section_model_data_dir(&dir);
        let file = write_config(&format!(
            "use chroot = no\nincoming chmod = Dg+s\n[mod]\npath = {data}\nincoming chmod =\n"
        ));

        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules[0].incoming_chmod.is_none());
    }

    #[test]
    fn missing_secrets_file_is_not_a_config_error() {
        // upstream: authenticate.c:198-226 check_secret() opens the secrets
        // file per login, so a file that does not exist yet fails only that
        // login. The daemon must still start and serve its other modules.
        let dir = TempDir::new().expect("create temp dir");
        let data = section_model_data_dir(&dir);
        let missing = dir.path().join("not-yet.secrets");
        let file = write_config(&format!(
            "use chroot = no\nsecrets file = {missing}\n[auth]\npath = {data}\n\
             auth users = alice\n[mod_own]\npath = {data}\nauth users = bob\n\
             secrets file = {missing}\n",
            missing = missing.display()
        ));

        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            module_named(&result, "auth").secrets_file.as_deref(),
            Some(missing.as_path())
        );
    }

    #[test]
    fn auth_users_without_any_secrets_file_is_not_a_config_error() {
        // upstream: authenticate.c:216-217 - with no secrets file every login
        // fails with "no secrets file"; the config itself still loads.
        let dir = TempDir::new().expect("create temp dir");
        let data = section_model_data_dir(&dir);
        let file = write_config(&format!(
            "use chroot = no\n[auth]\npath = {data}\nauth users = alice\n"
        ));

        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules[0].secrets_file.is_none());
        assert_eq!(result.modules[0].auth_users.len(), 1);
    }

    #[test]
    fn name_parameter_renames_the_module() {
        // upstream: daemon-parm.txt `STRING name` is P_LOCAL; lp_number() and
        // the listing (clientserver.c:1439) use the section's `name` value.
        let dir = TempDir::new().expect("create temp dir");
        let data = section_model_data_dir(&dir);
        let file = write_config(&format!(
            "use chroot = no\nname = ignored\n[foo]\npath = {data}\nname = bar\n"
        ));

        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules.len(), 1);
        assert_eq!(result.modules[0].name, "bar");
    }

    #[test]
    fn proxy_protocol_hosts_is_a_global_only_parameter() {
        // upstream: daemon-parm.txt lists `proxy_protocol_hosts` under
        // Globals, so loadparm.c:do_parameter reports it in a module section
        // as a global parameter and ignores it.
        assert!(is_global_only_directive("proxyprotocolhosts"));
    }

    #[test]
    fn invalid_global_syslog_facility_keeps_the_earlier_value() {
        // upstream: loadparm.c:593-604 `case P_ENUM` - a value that is neither
        // a facility name nor a positive number leaves the setting unchanged,
        // and a positive number is stored as the raw facility.
        let file = write_config("syslog facility = local3\nsyslog facility = bogus\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            result
                .syslog_facility
                .map(|(facility, _)| facility)
                .as_deref(),
            Some("local3")
        );

        let file = write_config("syslog facility = 19abc\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            result
                .syslog_facility
                .map(|(facility, _)| facility)
                .as_deref(),
            Some("19")
        );
    }

    #[test]
    fn relative_motd_secrets_and_lock_files_are_stored_verbatim() {
        // upstream: clientserver.c:199-204 (motd), authenticate.c:216
        // (secrets) and connection.c claim_connection (lock) open the value as
        // given, so a relative path resolves against the daemon's cwd - never
        // against the directory the config file lives in.
        let dir = TempDir::new().expect("create temp dir");
        let data = section_model_data_dir(&dir);
        let file = write_config(&format!(
            "use chroot = no\nsecrets file = rel.secrets\nlock file = rel.lock\n\
             [mod]\npath = {data}\nlock file = mod.lock\n"
        ));

        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            result.global_secrets_file.map(|(path, _)| path),
            Some(PathBuf::from("rel.secrets"))
        );
        assert_eq!(
            result.lock_file.map(|(path, _)| path),
            Some(PathBuf::from("rel.lock"))
        );
        assert_eq!(
            result.modules[0].lock_file.as_deref(),
            Some(Path::new("mod.lock"))
        );
    }

    #[test]
    fn unresolvable_uid_and_gid_load_and_are_refused_per_module() {
        // upstream: clientserver.c:873-910 resolves `uid`/`gid` when a client
        // selects the module, so a name the host does not know yet still
        // loads, refuses only that module, and `uid` is reported before `gid`.
        let dir = TempDir::new().expect("create temp dir");
        let data = section_model_data_dir(&dir);
        let file = write_config(&format!(
            "use chroot = no\n[u]\npath = {data}\nuid = oc_no_such_user_zz\ngid = oc_no_such_group_zz\n\
             [g]\npath = {data}\ngid = 0, oc_no_such_group_zz\n[star]\npath = {data}\ngid = 0 *\n\
             [ok]\npath = {data}\nuid = 0\ngid = 0\n"
        ));

        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(
            module_named(&result, "u").unresolved_id,
            Some(UnresolvedId::Uid("oc_no_such_user_zz".to_owned()))
        );
        assert_eq!(
            module_named(&result, "g").unresolved_id,
            Some(UnresolvedId::Gid("oc_no_such_group_zz".to_owned()))
        );
        assert_eq!(
            module_named(&result, "star").unresolved_id,
            Some(UnresolvedId::Gid("*".to_owned()))
        );
        let ok = module_named(&result, "ok");
        assert_eq!(ok.unresolved_id, None);
        assert_eq!(ok.uid, Some(0));
    }

    #[test]
    fn a_later_resolvable_uid_replaces_an_unresolvable_one() {
        // upstream: do_parameter() overwrites the stored string, so only the
        // last `uid` line is resolved at connect time.
        let dir = TempDir::new().expect("create temp dir");
        let data = section_model_data_dir(&dir);
        let file = write_config(&format!(
            "use chroot = no\nuid = oc_no_such_user_zz\n[m]\npath = {data}\nuid = 0\n"
        ));

        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(result.modules[0].unresolved_id, None);
        assert_eq!(result.modules[0].uid, Some(0));
    }

    #[test]
    fn malformed_host_tokens_load_and_never_match() {
        // upstream: access.c stores the list verbatim; a malformed mask is
        // logged per connection and never matches, while `addr/a.b.c.d`
        // masks are honoured.
        let dir = TempDir::new().expect("create temp dir");
        let data = section_model_data_dir(&dir);
        let file = write_config(&format!(
            "use chroot = no\n[m]\npath = {data}\nhosts allow = 10.0.0.0/99 bad/x 192.168.0.0/255.255.0.0\n"
        ));

        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let allow = &result.modules[0].hosts_allow;
        assert_eq!(allow[0], HostPattern::Unmatchable("10.0.0.0/99".to_owned()));
        assert_eq!(allow[1], HostPattern::Unmatchable("bad/x".to_owned()));
        let peer = IpAddr::V4(Ipv4Addr::new(192, 168, 7, 9));
        assert!(allow[2].matches(peer, "host"));
        assert!(!allow[2].matches(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), "host"));
        assert!(!allow[0].matches(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), "host"));
    }

    #[test]
    fn module_without_path_loads_and_a_global_path_is_its_default() {
        // upstream: `path` is P_LOCAL (a global value is copied into later
        // sections) and a section with no path still loads; rsync_module()
        // refuses it with `@ERROR: no path setting.` (clientserver.c:917-921).
        let dir = TempDir::new().expect("create temp dir");
        let data = section_model_data_dir(&dir);
        let file = write_config("use chroot = no\n[nopath]\ncomment = none\n");
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert!(result.modules[0].path.as_os_str().is_empty());

        // A path is a NULL-default string, so a global set after the section
        // is still its fallback (FN_LOCAL_STRING, loadparm.c:350-351).
        let file = write_config(&format!(
            "use chroot = no\n[early]\n[global]\npath = {data}\n[late]\n"
        ));
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        assert_eq!(module_named(&result, "early").path, PathBuf::from(&data));
        assert_eq!(module_named(&result, "late").path, PathBuf::from(&data));
    }

    // upstream: loadparm.c:350 FN_LOCAL_STRING returns the module's own value
    // whenever it is non-NULL, and `lock file =` / `syslog tag =` store "" -
    // so an empty module value must NOT fall back to the global one. With a
    // `max connections` limit, upstream then fails claim_connection("") and
    // answers "@ERROR: failed to open lock file" (verified against a live
    // 3.5.1 daemon).
    #[test]
    fn empty_module_lock_file_and_syslog_tag_store_empty_not_global() {
        let dir = TempDir::new().expect("create temp dir");
        let data = dir.path().join("data");
        fs::create_dir(&data).expect("create data dir");
        let global_lock = dir.path().join("global.lock");
        let config = format!(
            "lock file = {}\n\
             syslog tag = globaltag\n\
             [m]\n\
             path = {}\n\
             max connections = 1\n\
             lock file =\n\
             syslog tag =\n",
            global_lock.display(),
            data.display()
        );
        let file = write_config(&config);
        let result = parse_config_modules(file.path()).expect("parse succeeds");
        let module = module_named(&result, "m").clone();
        assert_eq!(module.lock_file.as_deref(), Some(Path::new("")));
        assert_eq!(module.syslog_tag.as_deref(), Some(""));

        let global = Some(std::sync::Arc::new(ConnectionLimiter::open(global_lock)));
        let runtimes =
            build_module_runtimes(vec![module], global.as_ref()).expect("build runtimes");
        match runtimes[0].try_acquire_connection() {
            Err(ModuleConnectionError::Io(_)) => {}
            _ => panic!("an empty module lock file must fail to open, not use the global one"),
        }
    }

    /// Measured on rsync 3.5.2 with `MYV=myval` in the daemon's environment:
    /// `[%MYV%]` lists as `myval`, `comment = ...%MYV%...` lists the value, and
    /// `pid file = %MYV%.pid` writes `myval.pid` - while every `RSYNC_*` name
    /// in a comment stays verbatim, because nothing has set it at that read.
    #[test]
    fn parameters_read_before_module_selection_expand_from_the_environment() {
        let _lock = crate::test_env::ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _value = crate::test_env::EnvGuard::set("OC_CFG_VALUE", std::ffi::OsStr::new("myval"));
        let _name = crate::test_env::EnvGuard::remove("RSYNC_MODULE_NAME");
        let file = write_config(
            "pid file = /run/%OC_CFG_VALUE%.pid\n\
             socket options = %OC_CFG_VALUE%\n\
             daemon uid = %OC_CFG_VALUE%\n\
             [%OC_CFG_VALUE%]\n\
             path = /srv\n\
             comment = %RSYNC_MODULE_NAME%-%OC_CFG_VALUE%-%%\n",
        );
        let parsed = parse_config_modules(file.path()).expect("config parses");
        assert_eq!(parsed.modules[0].name, "myval");
        assert_eq!(
            parsed.modules[0].comment.as_deref(),
            Some("%RSYNC_MODULE_NAME%-myval-%%")
        );
        assert_eq!(
            parsed.pid_file.map(|(path, _)| path),
            Some(PathBuf::from("/run/myval.pid"))
        );
        assert_eq!(
            parsed.socket_options.map(|(value, _)| value).as_deref(),
            Some("myval")
        );
        assert_eq!(
            parsed.daemon_uid.map(|(value, _)| value).as_deref(),
            Some("myval")
        );
    }

    /// Every parameter that is not a string expands `%VAR%` from the
    /// environment while the config loads, then parses the result: global
    /// and module bools, bool3s, integers and the enum.
    ///
    /// upstream: loadparm.c:543-552 do_parameter() - `default: parmvalue =
    /// expand_vars(parmvalue, 0)` for every type but P_PATH and P_STRING.
    #[test]
    fn typed_parameters_expand_environment_variables_at_load() {
        let _lock = crate::test_env::ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _num = crate::test_env::EnvGuard::set("OC_CFG_NUM", std::ffi::OsStr::new("7"));
        let _no = crate::test_env::EnvGuard::set("OC_CFG_NO", std::ffi::OsStr::new("no"));
        let _yes = crate::test_env::EnvGuard::set("OC_CFG_YES", std::ffi::OsStr::new("yes"));
        let _fac = crate::test_env::EnvGuard::set("OC_CFG_FAC", std::ffi::OsStr::new("local3"));
        let file = write_config(
            "listen backlog = %OC_CFG_NUM%\n\
             port = 1%OC_CFG_NUM%\n\
             proxy protocol = %OC_CFG_YES%\n\
             timeout = %OC_CFG_NUM%\n\
             [m]\n\
             path = /srv\n\
             read only = %OC_CFG_NO%\n\
             use chroot = %OC_CFG_NO%\n\
             numeric ids = %OC_CFG_YES%\n\
             max connections = %OC_CFG_NUM%\n\
             max verbosity = %OC_CFG_NUM%\n\
             syslog facility = %OC_CFG_FAC%\n",
        );
        let parsed = parse_config_modules(file.path()).expect("config parses");
        assert_eq!(parsed.listen_backlog.map(|(value, _)| value), Some(7));
        assert_eq!(parsed.rsync_port.map(|(value, _)| value), Some(17));
        assert_eq!(parsed.proxy_protocol.map(|(value, _)| value), Some(true));
        let module = &parsed.modules[0];
        assert_eq!(module.timeout, NonZeroU64::new(7));
        assert!(!module.read_only);
        assert!(!module.use_chroot);
        assert_eq!(module.numeric_ids, Some(true));
        assert_eq!(module.max_connections, MaxConnections::from_configured(7));
        assert_eq!(module.max_verbosity, 7);
        assert_eq!(module.syslog_facility.as_deref(), Some("local3"));
    }

    /// A typed parameter whose value names a variable is not parsed while the
    /// config loads; a module inherits such a value from the global section
    /// unless it assigns the parameter itself.
    ///
    /// upstream: loadparm.c:544-547 delays the expansion of every string, and
    /// loadparm.c:350 FN_LOCAL_STRING falls back to the global value.
    #[test]
    fn typed_parameters_naming_a_variable_wait_for_the_connection() {
        let file = write_config(
            "uid = %RSYNC_USER_NAME%\n\
             hosts allow = %RSYNC_HOST_ADDR%\n\
             auth users = %RSYNC_MODULE_NAME%\n\
             secrets file = /etc/secrets\n\
             [inherits]\n\
             path = /srv/a\n\
             [overrides]\n\
             path = /srv/b\n\
             uid = 0\n\
             hosts allow = 10.0.0.0/8\n\
             gid = %RSYNC_USER_NAME%\n\
             gid = 0\n",
        );
        let parsed = parse_config_modules(file.path()).expect("config parses");

        let mut inherits = parsed.modules[0].clone();
        assert!(inherits.hosts_allow.is_empty());
        assert_eq!(inherits.uid, None);
        assert_eq!(
            inherits.secrets_file,
            Some(PathBuf::from("/etc/secrets")),
            "a deferred `auth users` still inherits the global secrets file"
        );
        assert_eq!(
            inherits.deferred.take(DeferredParam::Uid).as_deref(),
            Some("%RSYNC_USER_NAME%")
        );
        assert_eq!(
            inherits.deferred.take(DeferredParam::HostsAllow).as_deref(),
            Some("%RSYNC_HOST_ADDR%")
        );
        assert_eq!(
            inherits.deferred.take(DeferredParam::AuthUsers).as_deref(),
            Some("%RSYNC_MODULE_NAME%")
        );

        let mut overrides = parsed.modules[1].clone();
        assert_eq!(overrides.uid, Some(0));
        assert_eq!(overrides.hosts_allow.len(), 1);
        assert_eq!(overrides.deferred.take(DeferredParam::Uid), None);
        assert_eq!(overrides.deferred.take(DeferredParam::HostsAllow), None);
        assert_eq!(
            overrides.deferred.take(DeferredParam::Gid),
            None,
            "the later plain `gid` replaces the deferred one"
        );
    }

    /// Parses `config` with one data directory substituted for `{data}`.
    fn parse_with_data(config: &str) -> ParsedConfigModules {
        let dir = TempDir::new().expect("create temp dir");
        let data = section_model_data_dir(&dir);
        let file = write_config(&config.replace("{data}", &data));
        parse_config_modules(file.path()).expect("parse succeeds")
    }

    /// An empty module `secrets file` is set, not unset: the module refuses
    /// every login with "no secrets file" instead of reading the global file.
    ///
    /// upstream: loadparm.c:385-388 `string_set()` stores `""`; loadparm.c:351
    /// `FN_LOCAL_STRING` returns the section's `""`; authenticate.c:216-217
    /// `if (!fname || !*fname) return "no secrets file";`.
    #[test]
    fn empty_module_secrets_file_overrides_the_global_one() {
        let result = parse_with_data(&format!(
            "use chroot = no\nsecrets file = {secrets}\n\
             [empty]\npath = {{data}}\nauth users = alice\nsecrets file =\n\
             [inherits]\npath = {{data}}\nauth users = alice\n",
            secrets = abs("/etc/rsyncd.secrets")
        ));
        assert_eq!(module_named(&result, "empty").secrets_file, None);
        assert_eq!(
            module_named(&result, "inherits").secrets_file,
            Some(PathBuf::from(abs("/etc/rsyncd.secrets")))
        );
    }

    /// An empty module `uid`/`gid` drops the global one, so a root daemon
    /// runs the module as nobody and sets no gid.
    ///
    /// upstream: clientserver.c:873 `p = *lp_uid(module_id) ? lp_uid(module_id)
    /// : am_root ? NOBODY_USER : NULL;` and :884 `*lp_gid(module_id) ? ... : NULL`.
    #[test]
    fn empty_module_uid_and_gid_override_the_global_ones() {
        let result = parse_with_data(
            "use chroot = no\nuid = 0\ngid = 0\n\
             [empty]\npath = {data}\nuid =\ngid =\n\
             [inherits]\npath = {data}\n",
        );
        let empty = module_named(&result, "empty");
        assert_eq!(empty.uid, None);
        assert_eq!(empty.gid, None);
        let inherits = module_named(&result, "inherits");
        assert_eq!(inherits.uid, Some(0));
        assert!(inherits.gid.is_some());
    }

    /// An empty module `exclude`, `include` or `filter` adds no rules and
    /// replaces the global ones.
    ///
    /// upstream: clientserver.c:973-992 parses `lp_filter`, `lp_include_from`,
    /// `lp_include`, `lp_exclude_from`, `lp_exclude` of the module; an empty
    /// string yields no rule.
    #[test]
    fn empty_module_rule_lists_clear_the_global_ones() {
        let result = parse_with_data(
            "use chroot = no\nexclude = *.tmp\ninclude = *.rs\nfilter = - *.o\n\
             [empty]\npath = {data}\nexclude =\ninclude =\nfilter =\n\
             [inherits]\npath = {data}\n",
        );
        let empty = module_named(&result, "empty");
        assert!(empty.exclude.is_empty());
        assert!(empty.include.is_empty());
        assert!(empty.filter.is_empty());
        let inherits = module_named(&result, "inherits");
        assert_eq!(inherits.exclude, vec!["*.tmp"]);
        assert_eq!(inherits.include, vec!["*.rs"]);
        assert_eq!(inherits.filter, vec!["- *.o"]);
    }

    /// The remaining module string parameters with a NULL default: an empty
    /// value overrides the global one (log.c:317-320 then opens no log file).
    #[test]
    fn empty_module_strings_override_the_global_ones() {
        let result = parse_with_data(&format!(
            "use chroot = no\ncomment = shared\nlog file = {log}\n\
             exclude from = {ex}\ninclude from = {inc}\n\
             [empty]\npath = {{data}}\ncomment =\nlog file =\n\
             exclude from =\ninclude from =\n\
             [inherits]\npath = {{data}}\n",
            log = abs("/var/log/rsyncd.log"),
            ex = abs("/etc/ex.rules"),
            inc = abs("/etc/inc.rules"),
        ));
        let empty = module_named(&result, "empty");
        assert_eq!(empty.comment, None);
        assert_eq!(empty.log_file, None);
        assert_eq!(empty.exclude_from, None);
        assert_eq!(empty.include_from, None);
        let inherits = module_named(&result, "inherits");
        assert_eq!(inherits.comment.as_deref(), Some("shared"));
        assert_eq!(
            inherits.log_file,
            Some(PathBuf::from(abs("/var/log/rsyncd.log")))
        );
        assert_eq!(
            inherits.exclude_from,
            Some(PathBuf::from(abs("/etc/ex.rules")))
        );
        assert_eq!(
            inherits.include_from,
            Some(PathBuf::from(abs("/etc/inc.rules")))
        );
    }

    /// An empty `log format` is the empty format, not the built-in default:
    /// it writes no per-file rows (log.c:1066) but still `deleting` lines
    /// (log.c:1207-1210). Both the module and the global arm store it.
    #[test]
    fn empty_log_format_replaces_the_default_format() {
        let result = parse_with_data(
            "use chroot = no\n\
             [module]\npath = {data}\nlog format =\n\
             [default]\npath = {data}\n\
             [global]\nlog format =\n\
             [global_empty]\npath = {data}\n",
        );
        assert_eq!(
            module_named(&result, "module").log_format.as_deref(),
            Some("")
        );
        assert_eq!(
            module_named(&result, "default").log_format.as_deref(),
            Some("%o %h [%a] %m (%u) %f %l")
        );
        assert_eq!(
            module_named(&result, "global_empty").log_format.as_deref(),
            Some("")
        );
    }

    /// An empty global value is set too: a later `[global]` section that
    /// empties `exclude` gives every module declared after it no rules, while
    /// a module declared before keeps the value it copied.
    ///
    /// upstream: loadparm.c:397-401 `init_section()` copies `Vars.l`, `""`
    /// included, and loadparm.c:351 prefers the copied value.
    #[test]
    fn empty_global_value_clears_an_earlier_global_value() {
        let result = parse_with_data(
            "use chroot = no\nexclude = *.tmp\ndont compress =\n\
             [before]\npath = {data}\n\
             [global]\nexclude =\n\
             [after]\npath = {data}\n",
        );
        assert_eq!(module_named(&result, "before").exclude, vec!["*.tmp"]);
        assert!(module_named(&result, "after").exclude.is_empty());
        // loadparm.c:46 seeds the built-in list only when nothing set it.
        assert_eq!(module_named(&result, "after").dont_compress, None);
    }
}
