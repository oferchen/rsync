// Resolution of the client's positional path args into on-disk receiver
// destinations and sender source paths, with glob expansion and module-root
// containment of alt-basis (`--link-dest` / `--copy-dest` / `--compare-dest`)
// directories.
/// Extracts the positional path arguments sent by the client after the `.`
/// separator and strips the leading module-name component from each so the
/// receiver can resolve them relative to the on-disk module path.
///
/// Mirrors upstream `read_args()` (io.c:1588) and `glob_expand_module()`
/// (util1.c:1017): everything before a standalone `.` in the wire arg list is
/// options/flags; everything after is the client's positional paths. Each
/// positional begins with the module name (e.g. `upload/realdir/` when the
/// module is `upload`), which is the prefix `glob_expand_module()` strips
/// before the path is handed to the server-side option parser.
///
/// Returns the stripped relative paths in original order. A path that does
/// not start with the module name is returned as-is so the caller can still
/// see it (this matches upstream's loose prefix match - it only strips when
/// the prefix is present).
fn extract_module_relative_paths(client_args: &[String], module_name: &str) -> Vec<String> {
    let mut dot_seen = false;
    let mut out = Vec::new();
    for arg in client_args {
        if !dot_seen {
            if arg == "." {
                dot_seen = true;
            }
            continue;
        }
        // upstream: util1.c:1026-1027 - `if (strncmp(arg, base, base_len) == 0)
        // arg += base_len;` - strips the bare module name. The remainder may
        // be empty (then represents the module root), start with `/`
        // (subpath), or be the rest of a longer arg sharing the prefix.
        let stripped = if let Some(rest) = arg.strip_prefix(module_name) {
            // Only strip when the next char is `/` or end-of-string so we do
            // not chop the prefix of a sibling module that merely shares a
            // string prefix (e.g. `uploads/` vs module `upload`).
            if rest.is_empty() || rest.starts_with('/') {
                rest.trim_start_matches('/').to_owned()
            } else {
                arg.clone()
            }
        } else {
            arg.clone()
        };
        out.push(stripped);
    }
    out
}

/// Collapses a module-relative client tail the way upstream's `sanitize_path()`
/// does for a daemon connection, returning a `/`-joined relative path.
///
/// upstream: `util1.c:1357 sanitize_path(dest, p, rootdir, depth, flags)`, whose
/// documented contract is to "ALWAYS collapse `..` elements (except for those at
/// the start of the string up to `depth` deep)". The daemon reaches it via
/// `options.c:2885` `sanitize_path(NULL, argv[i], "", 0, SP_KEEP_DOT_DIRS)`,
/// gated on `sanitize_paths`, which `clientserver.c:1107-1108` sets whenever the
/// module root is not the chroot root (`module_dirlen != 0`). **The depth there
/// is 0**, so `util1.c:1405`'s
/// `if (depth <= 0 || sanp != start)` arm always wins: a `..` either backs up
/// over one already-emitted component or, with nothing to back up over, is
/// discarded. There is no arm that refuses.
///
/// That is why collapsing is safe rather than permissive: the output is closed
/// under the module root by construction. `a/../b` becomes `b`, and `../etc`
/// becomes `etc` - both still resolve beneath the module directory. Upstream
/// serves both; refusing them rejects requests upstream accepts.
///
/// Joins with a literal `/` on every host, matching upstream's `pathjoin()`
/// rather than `PathBuf::join`, which would emit `\` on Windows for a path that
/// is about to be compared against module-relative wire names.
///
/// ⚠ A dropped `.` or `..` component leaves the separator that PRECEDED it in
/// place. Upstream does not walk components and rejoin them; it copies each one
/// "through next slash" (`util1.c:1420-1421`), so the slash is already in the output
/// buffer by the time the next component is examined and discarded. That is why
/// `sub/.` sanitizes to `sub/` and not to `sub`: the surviving trailing slash is
/// upstream's DOTDIR marker, which `flist.c:2912-2922` turns into `DOTDIR_NAME`
/// and `flist.c:3030` then reads as the `name_type != NORMAL_NAME` disjunct of
/// `link_stat()`'s follow decision. Rejoining the kept components discards that
/// slash, so `rsync://host/mod/sym-to-dir/.` was `lstat`ed and shipped as a
/// symlink where upstream follows it and ships the directory's CONTENTS.
/// Delegating to the shared `sanitize_path` keeps the two from drifting again.
///
/// The result is the name as this platform stores it, so on Windows it names
/// neither a drive nor a data stream.
///
/// The empty string, not `"."`, means "collapsed to nothing" here; upstream
/// spells that case `"."` (`util1.c:1423-1425`) and the callers below turn the
/// empty string into the module root, which is the same destination.
///
/// Deliberately NOT `lexically_normalize`, which walks the same components but
/// PRESERVES an unpoppable leading `..` so its caller's `starts_with` containment
/// check can reject an escaping alt-basis path. Four differences - input type,
/// output type, separator policy, leading-`..` policy - so they are two
/// functions with two contracts, not one to be deduplicated.
///
/// # The `relative_paths` axis
///
/// `relative_paths` is the ONE thing that decides whether a `.` component
/// survives. Upstream keeps that decision in a single expression,
/// `util1.c:1360`:
///
/// ```c
/// int drop_dot_dirs = !relative_paths || !(flags & SP_KEEP_DOT_DIRS);
/// ```
///
/// The daemon's argv call (`options.c:2885`) always passes `SP_KEEP_DOT_DIRS`,
/// so on this path `drop_dot_dirs == !relative_paths` exactly - the flag is
/// gated on the transfer's `--relative`, never on the daemon-ness of the
/// process. Hard-coding the drop conflated the two axes and destroyed the
/// `/./` pivot before `flist.c:2951`'s `strstr(fbuf, "/./")` could split it,
/// so a `rsync://host/mod/sub/./file` pull shipped `sub/file` where upstream
/// ships `file`, and the receiver refused the unrequested `sub`
/// (`flist.c:1393`).
///
/// This is the single owner of that decision: both resolvers below take
/// `relative_paths` from their one caller and pass it straight through, so
/// there is no second place where a `.` component could be dropped.
fn collapse_module_relative(tail: &std::ffi::OsStr, relative_paths: bool) -> OsString {
    // Outside Windows only `/` separates, as in upstream's `sanitize_path`,
    // which tests `== '/'` at every separator check. There `\` is a legal byte
    // of a name: reading it as a separator would relocate a file named `a\b`.
    //
    // On Windows a `\` separates too once the path is opened. Here it is folded
    // only when the tail has a `..`, which must not climb.
    // `join_module_relative` folds the rest.
    //
    // upstream: `util1.c:1360` `drop_dot_dirs = !relative_paths || !(flags &
    // SP_KEEP_DOT_DIRS)`. The daemon's `options.c:2885` call always passes
    // `SP_KEEP_DOT_DIRS`, so the surviving condition is `!relative_paths`.
    let tail = climbing_separators(tail);
    let tail = filters::path_pattern_bytes(std::path::Path::new(&*tail));
    let collapsed = if relative_paths {
        filters::sanitize_path::sanitize_path_keep_dot_dirs_bytes(&tail)
    } else {
        filters::sanitize_path::sanitize_path_bytes_default(&tail, 0)
    };
    if collapsed == b"." {
        OsString::new()
    } else {
        let collapsed = filters::pattern_path(&collapsed);
        match collapsed.to_str() {
            Some(name) => protocol::flist::stored_name(name).into_owned().into(),
            None => collapsed.into_owned().into(),
        }
    }
}

/// [`as_opened`] for a name in which a `..` would climb on this platform, else
/// `name`.
///
/// On Windows a `..` behind a `\` climbs once the path is opened, but
/// `sanitize_path()` folds only what `/` separates. The name is split as text:
/// `Path` reads no `/` in a name that begins with `\\?\`.
fn climbing_separators(name: &std::ffi::OsStr) -> std::borrow::Cow<'_, std::ffi::OsStr> {
    if cfg!(windows) {
        let text = name.to_string_lossy();
        if text.split(['/', '\\']).any(|part| part == "..") {
            return std::borrow::Cow::Owned(as_opened(&text).into_owned().into());
        }
    }
    std::borrow::Cow::Borrowed(name)
}

/// Returns `name` with only `/` as separator, as this platform opens it.
///
/// On Windows `hid\.\f` and `hid\\f` open `hid/f`, and a rule must be asked
/// about that name. A `.` or empty part next to a `\` is dropped here. One
/// between two `/` stays for `sanitize_path()`, because `/./` is where
/// `--relative` splits, and `\.\` must not become such a place. Not for a
/// pattern, where `\` escapes.
///
/// A last `\` is dropped too: `dir\` names the directory and, unlike `dir/`,
/// does not ask for its contents.
/// upstream: flist.c:2908-2922 send_file_list()
fn as_opened(name: &str) -> std::borrow::Cow<'_, str> {
    if !cfg!(windows) || !name.contains('\\') {
        return std::borrow::Cow::Borrowed(name);
    }
    let parts: Vec<String> = name
        .split('/')
        .map(|part| {
            if !part.contains('\\') {
                return part.to_owned();
            }
            let named: Vec<&str> = part
                .split('\\')
                .filter(|name| !matches!(*name, "" | "."))
                .collect();
            named.join("/")
        })
        .collect();
    std::borrow::Cow::Owned(parts.join("/"))
}

/// Resolves the receiver's on-disk destination directory from the paths of the
/// request, see [`expand_request_paths`].
///
/// Mirrors the post-`change_dir(module_chdir)` behaviour upstream relies on:
/// after upstream's `glob_expand_module()` strips the module name, the
/// receiver's `get_local_name()` (main.c:743) interprets the remaining path
/// as relative to the module root on disk. Because oc-rsync does not chdir
/// per connection, we resolve that join explicitly.
///
/// Returns the module path itself when no path was supplied or when the first
/// one is empty (push directly into the module root).
///
/// `..` segments in the tail are COLLAPSED, never refused, mirroring
/// upstream's `sanitize_path()` contract - see [`collapse_module_relative`]
/// for the anchor table and why the collapse is closed under the module root.
fn resolve_receiver_dest(
    module_path: &std::path::Path,
    paths: &[OsString],
    relative_paths: bool,
) -> std::path::PathBuf {
    // upstream: main.c:1361-1362 - `do_server_recv()` calls
    // `get_local_name(flist, argv[0])` on the FIRST path. A wildcard that
    // matches several names writes to the one the directory lists first.
    let Some(first) = paths.first() else {
        return module_path.to_path_buf();
    };
    // Collapsing folds away every `.` and `..` and a leading `/`, so the joined
    // destination is under `module_path` by construction on any host.
    let collapsed = collapse_module_relative(first, relative_paths);
    if collapsed.is_empty() {
        return module_path.to_path_buf();
    }
    // Preserve a trailing `/`. upstream main.c:784 `get_local_name()` computes
    // `trailing_slash = cp && !cp[1]` from the dest arg and takes the
    // make-a-directory branch on `file_total > 1 || trailing_slash`: it mkdirs
    // the dest, chdirs into it and returns a NULL local_name, so a single
    // source file lands INSIDE. Without the slash the dest names the file
    // itself. oc's local path already implements the upstream rule correctly
    // (measured); only the daemon was losing the input to it.
    //
    // The slash is read off `collapsed`, NOT off `tail`: upstream's
    // `sanitize_path` is what decides whether the sanitized arg ends in `/`,
    // and it emits one for shapes the raw tail does not end with - `sub/.` and
    // `sub/x/..` both sanitize to `sub/`. Testing the raw tail dropped those.
    //
    // `join_module_relative` rather than `PathBuf::join`: the latter both
    // normalises a trailing separator away and emits `\` at the boundary on
    // Windows, and the trailing `/` is the DOTDIR marker the engine reads.
    join_module_relative(module_path, &collapsed)
}

/// Resolves the sender's on-disk source paths from the client's positional
/// path args for a pull request (Generator role).
///
/// Mirrors upstream's `glob_expand_module()` + `chdir(module_chdir)` ordering:
/// once the module name has been stripped, upstream's daemon-mode sender sees
/// argv positionals as paths relative to the module root, and the sender's
/// per-arg `dir/fn` split (flist.c:2938-2949) chops the last `/` so the wire
/// emits `fn` as the file-list name. We don't chdir, so each positional is
/// resolved by joining the stripped tail with `module_path`. The trailing
/// slash (if any) is preserved so the sender's existing dotdir branch can
/// trigger when the client wrote `module/sub/` instead of `module/sub`.
///
/// Returns `[module_path]` when no positional was supplied or when every
/// stripped tail is empty, matching the pre-existing "pull from module root"
/// behaviour exactly.
///
/// Sub-paths containing `..`, and host-absolute sub-paths, are COLLAPSED
/// against the module root rather than refused - see
/// [`collapse_module_relative`]. A crafted `rsync://host/mod/../etc/...` URL
/// therefore resolves to `<module>/etc/...`, which is the same containment
/// upstream gets from `sanitize_path` at depth 0.
///
/// ⚠ That collapse is LEXICAL, so it contains exactly the shapes it folds -
/// `.`, `..` and a host-absolute spelling - and nothing else. It is NOT a
/// statement about where the returned path RESOLVES: a symlink is resolved by
/// the kernel at syscall time and no string operation can see it. Upstream
/// does not rely on the collapse alone either; it also enters the module with
/// `change_dir(module_chdir, CD_NORMAL)` (clientserver.c:1099) and scans
/// through the confined `secure_opendir()` (flist.c:2334-2404).
///
/// Resolved containment for these operands is therefore owned by the sender,
/// not by this function: the content open goes through the confined source
/// open, and the file-list scan is anchored on the transfer's confinement root
/// rather than read by absolute path. Do not read this collapse as a reason to
/// leave a downstream operation unconfined - it was read that way once, and an
/// out-of-module directory reached by a module-root symlink was enumerated
/// into the file list.
///
/// # Upstream Reference
///
/// - `util1.c:1017 glob_expand_module()` - strips the module name from each arg
/// - `clientserver.c:1099 change_dir(module_chdir, CD_NORMAL)` - relativises args
/// - `flist.c:2938-2949 send_file_list()` - `dir/fn` split per positional
fn resolve_sender_sources(
    module_path: &std::path::Path,
    paths: &[OsString],
    relative_paths: bool,
) -> Vec<std::path::PathBuf> {
    if paths.iter().all(|path| path == ".") {
        return vec![module_root_dotdir(module_path)];
    }
    // Collapse `.` and `..` exactly as upstream's `sanitize_path` does at depth
    // 0 - see [`collapse_module_relative`]. The result is LEXICALLY beneath the
    // module root, so there is no traversing spelling left to refuse; where it
    // RESOLVES is decided by the sender's confined open and its anchored
    // directory scan, not here.
    //
    // It carries a trailing slash whenever upstream's sanitize would leave one,
    // so the sender can detect a dotdir-style source (upstream
    // flist.c:2912-2922 appends `.` and sets DOTDIR_NAME for any `fbuf[len-1]
    // == '/'`). That covers `sym-to-dir/.` and `sym-to-dir/x/..`, which both
    // sanitize to `sym-to-dir/`; without the marker flist.c:3030's
    // `copy_dirlinks || name_type != NORMAL_NAME` follow decision fails over,
    // so a symlinked directory ships as a symlink instead of its contents.
    // upstream flist.c tests `fbuf[len-1] == '/'` only - a trailing `\` is
    // part of the NAME on Unix, not a dotdir marker.
    let collapsed = paths
        .iter()
        .map(|path| collapse_module_relative(path, relative_paths));
    collapsed
        .map(|path| join_module_relative(module_path, path))
        .collect()
}

/// Returns the module root path with a trailing `/` appended (idempotent).
///
/// The trailing slash signals "transfer contents" through
/// `non_relative_walk_base` in the engine - it keeps `base == path` so the
/// walk emits a `.` entry for the root and child names without the module
/// basename prefix. A sub-path positional (e.g. `<mod>/foo`) is left
/// without a trailing slash so the engine's last-`/` split assigns the
/// parent as the base, giving wire-side entries `foo` and `foo/one`
/// instead of the post-strip-prefix `.` and `one` that would otherwise
/// trip the receiver's "rejecting unrequested file-list name" check.
///
/// upstream: `flist.c:2912-2922` - `fbuf[len - 1] == '/'` enters the
/// `DOTDIR_NAME` branch, which is how the daemon distinguishes
/// "transfer module contents" from "transfer a named sub-path".
fn module_root_dotdir(module_path: &std::path::Path) -> std::path::PathBuf {
    join_module_relative(module_path, "")
}

/// Joins a module-relative `tail` onto `module_path` with a literal `/`.
///
/// upstream: `util1.c` `pathjoin()` builds module-relative paths with a literal
/// `/` on every host. `PathBuf::join` cannot express that contract: it inserts
/// the PLATFORM separator at the boundary (`\` on Windows) and normalises a
/// trailing separator away. The trailing `/` is load-bearing here - it is the
/// DOTDIR marker `flist.c:2912-2922` tests with `fbuf[len-1] == '/'` - and a
/// `\` is part of the NAME on Unix, never a separator.
///
/// An empty `tail` yields the module root with exactly one trailing separator,
/// which is the dotdir spelling `module_root_dotdir` needs.
///
/// Every name from a client that is opened below the module is joined here:
/// operands, wildcard matches, option directories and filter files. On Windows
/// `PathBuf::join` would let a `tail` such as `\x` or `C:\x` replace the module.
/// Here it can neither do that nor climb.
fn join_module_relative(
    module_path: &std::path::Path,
    tail: impl AsRef<std::ffi::OsStr>,
) -> std::path::PathBuf {
    let tail = tail.as_ref();
    #[cfg(windows)]
    let (module_path, tail) = &windows_module_join(module_path, &tail.to_string_lossy());
    let mut buf = module_path.as_os_str().to_owned();
    if !buf
        .as_encoded_bytes()
        .last()
        .is_some_and(|b| *b == b'/' || *b == b'\\')
    {
        buf.push("/");
    }
    buf.push(tail);
    std::path::PathBuf::from(buf)
}

/// The two halves of [`join_module_relative`] in the form Windows joins safely.
///
/// A `\\?\` root reads only `\` as a separator and takes no `.` or empty part.
/// Below any other root a `/./` stays, because `--relative` splits there.
#[cfg(windows)]
fn windows_module_join(root: &std::path::Path, tail: &str) -> (std::path::PathBuf, String) {
    use std::path::Component;

    let literal = matches!(
        root.components().next(),
        Some(Component::Prefix(prefix)) if prefix.kind().is_verbatim()
    );
    let tail = as_opened(tail);
    let sanitized = if literal {
        filters::sanitize_path::sanitize_path(&tail)
    } else {
        filters::sanitize_path::sanitize_path_keep_dot_dirs(&tail)
    };
    let name = protocol::flist::stored_name(&sanitized);
    let name = name.trim_start_matches(['/', '\\']);
    let name = if name == "." { "" } else { name };
    if literal {
        (root.join(""), name.replace('/', "\\"))
    } else {
        (root.to_path_buf(), name.to_owned())
    }
}

/// Returns `true` if `tail` contains a shell glob metacharacter recognised
/// by upstream's daemon glob.
///
/// upstream: util1.c:890 - `strpbrk(arg, "*?[")` is the metaset. None of the
/// three bytes can be a separator, so testing the whole tail decides exactly
/// the same set of positionals as testing each segment would.
fn tail_has_glob_metachar(tail: &str) -> bool {
    tail.bytes().any(|b| matches!(b, b'*' | b'?' | b'['))
}

/// The words behind the first `.` of a request, with the module's name removed
/// and wildcards expanded.
#[derive(Debug, Default)]
struct RequestPaths {
    words: Vec<OsString>,
    /// Where the operands begin. The words before them belong to the options:
    /// they follow a `.` that is the value of an option.
    first_operand: usize,
}

impl RequestPaths {
    /// The paths that the transfer reads or writes.
    fn operands(&self) -> &[OsString] {
        &self.words[self.first_operand..]
    }
}

/// Returns the paths of a request below the module, with their wildcards
/// expanded. A session does this ONCE: the hooks, the sources of a pull and the
/// destination of a push all take their paths from this list, so they cannot
/// differ when the module changes in between.
///
/// The `.` parts stay, because `--relative` is not known to upstream here;
/// [`collapse_module_relative`] drops them later.
///
/// upstream: io.c:1630-1633 `read_args()` runs each path through
/// `glob_expand_module()` (util1.c:1017) for both directions, and options.c:2882
/// cleans the results again once the options are parsed. It starts at the first
/// `.` (io.c:1642-1643), also where that is the value of an option.
fn expand_request_paths(
    client_args: &[String],
    module_name: &str,
    module_root: &std::path::Path,
    rules: Option<&filters::FilterSet>,
) -> RequestPaths {
    let tails = extract_module_relative_paths(client_args, module_name);
    let expand = |tails: &[String]| -> Vec<OsString> {
        tails
            .iter()
            .flat_map(|tail| expand_request_path(module_root, rules, tail))
            .collect()
    };
    let first_dot = split_at_operands(client_args).0.len();
    let of_options = operand_marker(client_args) - first_dot;
    let (of_options, operands) = tails.split_at(of_options.min(tails.len()));
    let mut words = expand(of_options);
    let first_operand = words.len();
    words.extend(expand(operands));
    RequestPaths {
        words,
        first_operand,
    }
}

/// Cleans a path below the module and expands it if it carries a glob
/// metacharacter. A pattern that matches nothing is kept, so it surfaces as a
/// normal `link_stat` failure instead of a silent drop.
///
/// The `..` collapse runs before the expansion, so a pattern is already
/// confined to the module root.
///
/// upstream: util1.c:968-1014 `glob_expand()`
fn expand_request_path(
    module_root: &std::path::Path,
    rules: Option<&filters::FilterSet>,
    tail: &str,
) -> Vec<OsString> {
    let tail = climbing_separators(tail.as_ref());
    let path = filters::sanitize_path::sanitize_path_keep_dot_dirs(&tail.to_string_lossy());
    if tail_has_glob_metachar(&path) {
        let pattern = protocol::flist::stored_name(&path);
        let matches = expand_relative_glob(module_root, rules, &pattern);
        if !matches.is_empty() {
            return matches;
        }
    }
    vec![path.into()]
}

/// Expands a module-relative wire tail that may carry glob metacharacters in
/// any segment. Returns the matches as paths below `base`, spelled as the
/// client spelled the pattern: a leading or inner `./` and a trailing `/`
/// stay, because the sender reads them. A file is no match where the pattern
/// goes on after it, and neither is a name that the module's `rules` hide.
///
/// The matches come in the order of the directory, as in upstream.
///
/// Splits on `/` ONLY, because upstream does: `util1.c:885` is
/// `strchr(arg, '/')`; there is no `\` arm, and `wildmatch()` itself is
/// byte-oriented with a single explicit `'/'` check (lib/wildmatch.c:101-102).
/// A `\` in the pattern is wildmatch's ESCAPE character (lib/wildmatch.c:86
/// outside a class, :154 inside one), so consuming it as a separator destroys
/// the escape and silently changes which files the daemon serves.
///
/// This must therefore NOT walk `std::path::Component`s: `Path::components()`
/// splits on `\` as well as `/` on Windows, which is precisely that
/// conflation. There, `mod/a\*` was split into the segments `a` and `*` and
/// served every entry of the directory `a`, where upstream matches the single
/// segment `a\*` and serves only the file literally named `a*`. Upstream has
/// no platform-conditional separator handling here, so neither does this.
fn expand_relative_glob(
    base: &std::path::Path,
    rules: Option<&filters::FilterSet>,
    tail: &str,
) -> Vec<OsString> {
    let mut glob = ModuleGlob {
        base,
        rules,
        matches: Vec::new(),
    };
    glob.search(OsString::new(), tail);
    glob.matches
}

/// One wildcard expansion below a module's root.
struct ModuleGlob<'a> {
    base: &'a std::path::Path,
    /// The module's own rules. A name they hide is no match.
    rules: Option<&'a filters::FilterSet>,
    matches: Vec<OsString>,
}

impl ModuleGlob<'_> {
    /// Matches the segments of `pattern` below `found`.
    ///
    /// upstream: util1.c:869-915 `glob_match()`
    fn search(&mut self, mut found: OsString, mut pattern: &str) {
        while let Some(rest) = pattern.strip_prefix("./") {
            found.push("./");
            pattern = rest;
        }
        let (segment, rest) = match pattern.split_once('/') {
            Some((segment, rest)) => (segment, Some(rest)),
            None => (pattern, None),
        };
        if segment == ".." {
            // The callers have already folded these away; a survivor would
            // climb out of the module, so the caller keeps the literal arg.
            return;
        }
        if !tail_has_glob_metachar(segment) {
            found.push(segment);
            // An empty segment comes from a doubled or a trailing slash.
            let check = rest.is_some() && !segment.is_empty();
            self.reach(found, check, rest);
            return;
        }
        let Ok(entries) = self.opened(&found).and_then(fs::read_dir) else {
            return;
        };
        // upstream: util1.c:896-900 - the readdir() loop skips only `.` and
        // `..`, which read_dir() never yields; other dotfiles are matched like
        // any name (this is wildmatch, not POSIX glob(3)).
        for name in entries.flatten().map(|entry| entry.file_name()) {
            if glob_match_segment(segment, &name) {
                let mut found = found.clone();
                found.push(name);
                self.reach(found, true, rest);
            }
        }
    }

    /// Records `found`, or goes on with the `rest` of the pattern below it.
    ///
    /// upstream: util1.c:917-963 `call_glob_match()`
    fn reach(&mut self, mut found: OsString, check: bool, rest: Option<&str>) {
        if check {
            let Ok(metadata) = self.opened(&found).and_then(fs::metadata) else {
                return;
            };
            if rest.is_some() && !metadata.is_dir() || self.hides(&found, metadata.is_dir()) {
                return;
            }
        }
        if let Some(rest) = rest {
            found.push("/");
            self.search(found, rest);
        } else {
            self.matches.push(found);
        }
    }

    /// The path that opens `found`.
    fn opened(&self, found: &OsString) -> std::io::Result<std::path::PathBuf> {
        let path = join_module_relative(self.base, found);
        fast_io::literal_path(&path).map(std::borrow::Cow::into_owned)
    }

    /// Whether the module's rules hide `found`. They see its name without the
    /// `./` parts, which upstream leaves out of `filt_buf` (util1.c:874-879).
    fn hides(&self, found: &OsString, is_dir: bool) -> bool {
        let parts = std::path::Path::new(found).components();
        let name: std::path::PathBuf = parts
            .filter(|part| *part != std::path::Component::CurDir)
            .collect();
        self.rules
            .is_some_and(|rules| !rules.allows_name(&name, is_dir))
    }
}

/// Single-segment glob matcher, delegated to the same `wildmatch()` port the
/// filter engine uses.
///
/// upstream: `util1.c:901` - the daemon glob matches each dirent with
/// `wildmatch(arg, dname)`, NOT with POSIX `glob(3)`. That gives the segment
/// upstream's full pattern grammar: `\` escapes the next char both outside
/// and inside a `[...]` class (lib/wildmatch.c:86, 154-161), so `a\*` matches
/// only the literal name `a*` and `[\]]` is a class holding `]`. A segment
/// never contains `/`, so wildmatch's slash-restricted `*`/`?` semantics
/// reduce to plain single-segment globbing here.
///
/// This is the ONE owner of pattern interpretation on the daemon glob path;
/// [`expand_relative_glob`] only decides where the segment boundaries are, and
/// it draws them on `/` alone so a `\` always arrives here as the escape byte
/// upstream's `wildmatch()` expects rather than as a separator.
fn glob_match_segment(pattern: &str, name: &std::ffi::OsStr) -> bool {
    filters::wildmatch(pattern.as_bytes(), name.as_encoded_bytes())
}

/// Clamps a client-supplied alt-basis path (`--link-dest` / `--copy-dest` /
/// `--compare-dest`) to the served module through upstream's own
/// `sanitize_path()`.
///
/// upstream: `main.c:1364-1369` - a daemon receiver passes every `basis_dir[]`
/// through `sanitize_path(NULL, dir, NULL, curr_dir_depth, SP_DEFAULT)` before
/// `check_alt_basis_dirs()` runs. That call **rewrites**; it never rejects. A
/// `--link-dest=../sibling` sent against the module root becomes `sibling`,
/// which then fails to exist and draws the `arg does not exist` warning at
/// `main.c:971` - so the operator learns their basis was out of tree instead of
/// silently getting a full copy. `curr_dir_depth` is the destination's depth
/// below the module root, so a client pushing into `mod/sub/` may legitimately
/// climb one level to `mod/sibling`; the budget is exactly "up to the module
/// root, no further".
///
/// `module_dir` is upstream's `module_dir`: the module's REAL path, never the
/// `.` a transfer entered before its privilege drop is served under. It is
/// the rootdir `sanitize_path()` puts in place of a leading `/`
/// (`util1.c:1364-1370`), so `/etc` addresses `<module>/etc`.
///
/// A relative value stays relative upstream and resolves against `curr_dir`,
/// the destination. The daemon does not chdir into the destination, so the
/// sanitized value is anchored there explicitly: re-rooting
/// `/<destination>/<value>` at `module_dir` is the same `sanitize_path()` pass
/// over the path the kernel would walk, and the depth budget guarantees its
/// leading `..` stay inside the module.
fn clamp_basis_to_module(
    ref_path: &std::path::Path,
    resolve_base: &std::path::Path,
    module_dir: &std::path::Path,
) -> std::path::PathBuf {
    let below = destination_below_root(resolve_base, module_dir);
    let peer = wire_spelling(ref_path);
    if peer.first() == Some(&b'/') {
        return sanitize_operator_path(&peer, module_dir, 0);
    }
    let sanitized = sanitize_operator_path(&peer, module_dir, below.components().count());
    let mut anchored = vec![b'/'];
    anchored.extend_from_slice(&wire_spelling(&below));
    anchored.push(b'/');
    anchored.extend_from_slice(&wire_spelling(&sanitized));
    sanitize_operator_path(&anchored, module_dir, 0)
}

/// Runs a peer-supplied operator path through upstream's
/// `sanitize_path(NULL, path, NULL, depth, SP_DEFAULT)`, whose `NULL` rootdir
/// is `module_dir`.
///
/// The port is handed rootdir `/` and [`join_module_relative`] puts
/// `module_dir` in its place, with exactly one separator after it
/// (`util1.c:1378`).
///
/// upstream: `util1.c:1364` picks the rooted arm on the literal byte
/// `*p == '/'`, not on a platform notion of absoluteness, which is why this
/// takes the wire spelling rather than a `Path`.
///
/// On Windows the peer's `:` is replaced as in a transferred name, because a
/// relative value such as `./C:/x` would come back naming a drive.
fn sanitize_operator_path(
    peer: &[u8],
    module_dir: &std::path::Path,
    depth: usize,
) -> std::path::PathBuf {
    let peer = filters::pattern_path(peer);
    #[cfg(windows)]
    let peer = std::path::PathBuf::from(&*protocol::flist::stored_name(&peer.to_string_lossy()));
    let sanitized =
        filters::sanitize_path::sanitize_path_rooted(&peer, std::path::Path::new("/"), depth);
    match sanitized.strip_prefix("/") {
        Ok(tail) => join_module_relative(
            module_dir,
            tail.components().collect::<std::path::PathBuf>(),
        ),
        Err(_) => sanitized,
    }
}

/// A path as the `/`-separated byte string upstream's `sanitize_path()` walks.
///
/// On Unix these are the path's own bytes. Elsewhere a drive or UNC prefix
/// has no upstream meaning, so it reads as the leading `/` it stands in for:
/// a peer cannot name a drive the module does not contain, and a `C:pdir`
/// cannot survive as a relative value that `Path::join` would later let
/// replace the anchor.
///
/// The result has the same spelling when it is read again. A name after
/// `\\?\` may start with `/`, and `//x/y/secret` would be read as `secret` on
/// the share `x/y`.
fn wire_spelling(path: &std::path::Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        filters::path_pattern_bytes(path).into_owned()
    }
    #[cfg(not(unix))]
    {
        use std::path::Component;
        let mut out = String::new();
        for component in path.components() {
            match component {
                Component::Prefix(_) | Component::RootDir => {
                    if out.is_empty() {
                        out.push('/');
                    }
                }
                other => {
                    if !out.is_empty() && !out.ends_with('/') {
                        out.push('/');
                    }
                    let name = other.as_os_str().to_string_lossy();
                    out.push_str(name.trim_start_matches('/'));
                }
            }
        }
        out.into_bytes()
    }
}

/// Sanitises a client-supplied `--partial-dir` for a daemon receiver.
///
/// upstream: `main.c:1370-1371` runs `partial_dir` through the very same
/// `sanitize_path(NULL, partial_dir, NULL, curr_dir_depth, SP_DEFAULT)` call it
/// runs over `basis_dir[]`, so the *rewrite* is identical for both. What
/// differs is the CONSUMER, and that is why this does not anchor a relative
/// value the way [`clamp_basis_to_module`] does:
///
/// - an alt-basis dir is anchored ONCE, at the destination;
/// - `--partial-dir` is anchored PER FILE at `dirname(fname)`
///   (`util1.c` `partial_dir_fname()`, mirrored by `temp_guard.rs`
///   `partial_dir_fname`). Pre-joining the destination would pin every entry's
///   staging directory at the transfer root, so a nested entry would stage at
///   `<module_root>/pdir` where upstream stages at `<dest>/sub/pdir`.
///
/// So an ABSOLUTE value re-roots at `module_dir` exactly as a basis dir does,
/// and a RELATIVE value stays relative with only its `..` collapsed, for
/// `partial_dir_fname` to anchor per file.
///
/// Keeping a relative value relative also preserves the meaning of
/// `engine::remove_partial_dir`'s absolute-path guard, which reads the value's
/// own shape to decide whether the directory is operator-named.
fn sanitize_partial_dir(
    ref_path: &std::path::Path,
    resolve_base: &std::path::Path,
    module_dir: &std::path::Path,
) -> std::path::PathBuf {
    // upstream: util1.c:51 + :1608 - `curr_dir_depth` is the destination's
    // depth below the module root, "only set for a sanitizing daemon", counted
    // by `count_dir_elements()`. oc has no chdir, so the destination is passed
    // explicitly and its component count is the same number.
    let depth = destination_below_root(resolve_base, module_dir)
        .components()
        .count();
    sanitize_operator_path(&wire_spelling(ref_path), module_dir, depth)
}

/// Sanitises a client-supplied `--backup-dir` for a daemon receiver.
///
/// upstream: `options.c:2888-2889` -
/// `backup_dir = sanitize_path(NULL, backup_dir, NULL, 0, SP_DEFAULT)`. An
/// ABSOLUTE value becomes rooted at `module_dir`, while a RELATIVE one stays
/// relative with every `..` collapsed or dropped at depth 0.
///
/// A relative value is not anchored here, for the same reason
/// [`sanitize_partial_dir`] does not anchor one. Upstream anchors it at the
/// receiver's cwd, and `get_local_name()` (`main.c:899-926`) sets that cwd to
/// the operand's PARENT when the destination names a single file. oc's
/// receiver already anchors a relative value at its `dest_dir`
/// (`engine::compute_backup_path`, `engine::create_backup_dir_parents`), which
/// is upstream's post-`get_local_name()` cwd, so the join happens where the
/// transfer knows what the operand turned out to name.
fn sanitize_backup_dir(
    ref_path: &std::path::Path,
    module_dir: &std::path::Path,
) -> std::path::PathBuf {
    sanitize_operator_path(&wire_spelling(ref_path), module_dir, 0)
}

/// Anchors a client-requested server-local `--files-from` list at the module.
///
/// upstream: `options.c:3161-3162` sanitizes the value like `--backup-dir`, so
/// an ABSOLUTE value re-roots at `module_dir`. Unlike `--backup-dir`, the list
/// is opened while parsing arguments, when the cwd is still the module root
/// (`clientserver.c:1099`), so a RELATIVE value resolves below the module. oc
/// never `chdir()`s into the module, so that join happens here.
fn sanitize_files_from(
    ref_path: &std::path::Path,
    module_dir: &std::path::Path,
) -> std::path::PathBuf {
    module_dir.join(sanitize_backup_dir(ref_path, module_dir))
}

/// Whether an already-clamped basis directory resolves out of the module tree
/// through a symlink.
///
/// The clamp in [`clamp_basis_to_module`] is lexical, so a name that is
/// module-relative on paper - `cd` - can still land outside once `mod/cd` turns
/// out to be a symlink to `/outside`. That is the `alt-dest-symlink-race`
/// attack shape: the basis becomes a read-disclosure primitive through the
/// delta-rolling checksums.
///
/// upstream: `receiver.c:secure_basis_open()`, built on
/// `syscall.c:secure_relative_open()`, refuses this at basis-lookup time
/// rather than at argument-parse time. oc drops the basis here so the request never reaches the receiver; the receiver then
/// re-transfers, which is the same observable outcome as upstream refusing the
/// open.
///
/// A basis is allowed to be MISSING - that is upstream's `arg does not exist`
/// warning, not an escape - so an unresolvable path is kept, not dropped.
fn basis_resolves_outside_module(
    clamped: &std::path::Path,
    module_root_canonical: &std::path::Path,
) -> bool {
    clamped
        .canonicalize()
        .is_ok_and(|resolved| !resolved.starts_with(module_root_canonical))
}

/// The receiver's destination expressed relative to the module root - upstream's
/// `curr_dir_depth`, as a path rather than a count.
///
/// A RELATIVE destination is the one `resolve_receiver_dest` joins onto a
/// module served as `.` (entered before the privilege drop): it is already
/// spelled below the module root, which is the working directory, so its
/// components are the answer as they stand. It is never compared with
/// `module_root_canonical`, an absolute path it can never be a prefix of - and
/// canonicalizing it would only work once the destination exists, leaving a
/// fresh `--link-dest` push with a depth of 0.
///
/// A destination that does not sit under the root (which `resolve_receiver_dest`
/// does not produce) degrades to the root itself, which clamps harder rather
/// than escaping.
fn destination_below_root(
    resolve_base: &std::path::Path,
    module_root_canonical: &std::path::Path,
) -> std::path::PathBuf {
    // `has_root()`, not `is_relative()`: a `/srv/mod` spelling is relative on
    // Windows, where it has no drive prefix.
    if !resolve_base.has_root() {
        // Already `..`-collapsed by `resolve_receiver_dest`; only the `.`
        // spelling of the served root is left to drop.
        return resolve_base
            .components()
            .filter(|c| matches!(c, std::path::Component::Normal(_)))
            .collect();
    }
    // Both sides in the plain form: the canonical root is a `\\?\` path on
    // Windows and the destination is not, which would never be a prefix.
    let root = fast_io::plain_path(module_root_canonical);
    if let Ok(relative) = fast_io::plain_path(resolve_base).strip_prefix(&root) {
        return relative.to_path_buf();
    }
    // `resolve_base` can carry an uncanonicalised spelling of the same tree
    // when the module path is reached through a symlink, so compare canonical
    // forms before giving up.
    fast_io::literal_path(resolve_base)
        .and_then(std::fs::canonicalize)
        .ok()
        .and_then(|canonical| {
            fast_io::plain_path(&canonical)
                .strip_prefix(&root)
                .map(std::path::Path::to_path_buf)
                .ok()
        })
        .unwrap_or_default()
}
