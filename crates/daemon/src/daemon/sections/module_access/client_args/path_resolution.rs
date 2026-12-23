// Resolution of the client's positional path args into on-disk receiver
// destinations and sender source paths, with glob expansion and module-root
// containment of alt-basis (`--link-dest` / `--copy-dest` / `--compare-dest`)
// directories.
/// Extracts the positional path arguments sent by the client after the `.`
/// separator and strips the leading module-name component from each so the
/// receiver can resolve them relative to the on-disk module path.
///
/// Mirrors upstream `read_args()` (io.c:1487) and `glob_expand_module()`
/// (util1.c:884): everything before a standalone `.` in the wire arg list is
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
        // upstream: util1.c:893-894 - `if (strncmp(arg, base, base_len) == 0)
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
/// upstream: `util1.c:1235 sanitize_path(dest, p, rootdir, depth, flags)`, whose
/// documented contract is to "ALWAYS collapse `..` elements (except for those at
/// the start of the string up to `depth` deep)". The daemon reaches it via
/// `options.c:2414` `sanitize_path(NULL, argv[i], "", 0, SP_KEEP_DOT_DIRS)`,
/// gated on `sanitize_paths`, which `clientserver.c:1067-1068` sets whenever the
/// module root is not the chroot root (`module_dirlen != 0`). **The depth there
/// is 0**, so `util1.c:1283`'s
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
/// "through next slash" (`util1.c:1298-1299`), so the slash is already in the output
/// buffer by the time the next component is examined and discarded. That is why
/// `sub/.` sanitizes to `sub/` and not to `sub`: the surviving trailing slash is
/// upstream's DOTDIR marker, which `flist.c:2835-2845` turns into `DOTDIR_NAME`
/// and `flist.c:2937` then reads as the `name_type != NORMAL_NAME` disjunct of
/// `link_stat()`'s follow decision. Rejoining the kept components discards that
/// slash, so `rsync://host/mod/sym-to-dir/.` was `lstat`ed and shipped as a
/// symlink where upstream follows it and ships the directory's CONTENTS.
/// Delegating to the shared `sanitize_path` keeps the two from drifting again.
///
/// The result is the name as this platform stores it, so on Windows it names
/// neither a drive nor a data stream.
///
/// The empty string, not `"."`, means "collapsed to nothing" here; upstream
/// spells that case `"."` (`util1.c:1301-1303`) and the callers below turn the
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
/// `util1.c:1238`:
///
/// ```c
/// int drop_dot_dirs = !relative_paths || !(flags & SP_KEEP_DOT_DIRS);
/// ```
///
/// The daemon's argv call (`options.c:2414`) always passes `SP_KEEP_DOT_DIRS`,
/// so on this path `drop_dot_dirs == !relative_paths` exactly - the flag is
/// gated on the transfer's `--relative`, never on the daemon-ness of the
/// process. Hard-coding the drop conflated the two axes and destroyed the
/// `/./` pivot before `flist.c:2863`'s `strstr(fbuf, "/./")` could split it,
/// so a `rsync://host/mod/sub/./file` pull shipped `sub/file` where upstream
/// ships `file`, and the receiver refused the unrequested `sub`
/// (`flist.c:1370`).
///
/// This is the single owner of that decision: both resolvers below take
/// `relative_paths` from their one caller and pass it straight through, so
/// there is no second place where a `.` component could be dropped.
fn collapse_module_relative(tail: &str, relative_paths: bool) -> String {
    // Outside Windows only `/` separates, as in upstream's `sanitize_path`,
    // which tests `== '/'` at every separator check. There `\` is a legal byte
    // of a name: reading it as a separator would relocate a file named `a\b`.
    //
    // On Windows a `\` separates too once the path is opened. Here it is folded
    // only when the tail has a `..`, which must not climb: a wildcard is not
    // expanded yet, and `\` escapes in it. `join_module_relative` folds the rest.
    //
    // upstream: `util1.c:1238` `drop_dot_dirs = !relative_paths || !(flags &
    // SP_KEEP_DOT_DIRS)`. The daemon's `options.c:2414` call always passes
    // `SP_KEEP_DOT_DIRS`, so the surviving condition is `!relative_paths`.
    let tail = climbing_separators(tail);
    let collapsed = if relative_paths {
        filters::sanitize_path::sanitize_path_keep_dot_dirs(&tail)
    } else {
        filters::sanitize_path::sanitize_path(&tail)
    };
    if collapsed == "." {
        String::new()
    } else {
        protocol::flist::stored_name(&collapsed).into_owned()
    }
}

/// [`as_opened`] for a name in which a `..` would climb on this platform, else
/// `name`.
///
/// On Windows a `..` behind a `\` climbs once the path is opened, but
/// `sanitize_path()` folds only what `/` separates. The name is split as text:
/// `Path` reads no `/` in a name that begins with `\\?\`.
fn climbing_separators(name: &str) -> std::borrow::Cow<'_, str> {
    if name.split(['/', '\\']).any(|part| part == "..") {
        as_opened(name)
    } else {
        std::borrow::Cow::Borrowed(name)
    }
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
/// upstream: flist.c:2831-2845 send_file_list()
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

/// Resolves the receiver's on-disk destination directory from the client's
/// positional path args.
///
/// Mirrors the post-`change_dir(module_chdir)` behaviour upstream relies on:
/// after upstream's `glob_expand_module()` strips the module name, the
/// receiver's `get_local_name()` (main.c:714) interprets the remaining path
/// as relative to the module root on disk. Because oc-rsync does not chdir
/// per connection, we resolve that join explicitly.
///
/// Returns the module path itself when no positional was supplied or when
/// the stripped tail is empty (push directly into the module root).
///
/// `..` segments in the tail are COLLAPSED, never refused, mirroring
/// upstream's `sanitize_path()` contract - see [`collapse_module_relative`]
/// for the anchor table and why the collapse is closed under the module root.
fn resolve_receiver_dest(
    module_path: &std::path::Path,
    client_args: &[String],
    module_name: &str,
    relative_paths: bool,
) -> std::path::PathBuf {
    let positionals = extract_module_relative_paths(client_args, module_name);
    // upstream: main.c:1247-1248 - `do_server_recv()` calls
    // `get_local_name(flist, argv[0])` on the FIRST remaining positional (after
    // the `.` placeholder has been consumed at lines 1209-1212). For a receiver that
    // translates to the last wire positional - the destination.
    let Some(last) = positionals.last() else {
        return module_path.to_path_buf();
    };
    let tail = last.trim();
    if tail.is_empty() || tail == "." {
        return module_path.to_path_buf();
    }
    // A leading separator is stripped first for the same reason upstream's
    // `sanitize_path` consumes one before walking (`util1.c:1247` `p++`): an
    // absolute client path is interpreted against the module root, not the
    // host root. Collapsing then folds away every `.` and `..`, so the joined
    // destination is under `module_path` by construction on any host.
    let collapsed = collapse_module_relative(tail.trim_start_matches('/'), relative_paths);
    if collapsed.is_empty() {
        return module_path.to_path_buf();
    }
    // Preserve a trailing `/`. upstream main.c:755 `get_local_name()` computes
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
/// per-arg `dir/fn` split (flist.c:2850-2861) chops the last `/` so the wire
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
/// `change_dir(module_chdir, CD_NORMAL)` (clientserver.c:1059) and scans
/// through the confined `secure_opendir()` (flist.c:2257-2320).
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
/// - `util1.c:884 glob_expand_module()` - strips the module name from each arg
/// - `clientserver.c:1059 change_dir(module_chdir, CD_NORMAL)` - relativises args
/// - `flist.c:2850-2861 send_file_list()` - `dir/fn` split per positional
fn resolve_sender_sources(
    module_path: &std::path::Path,
    client_args: &[String],
    module_name: &str,
    relative_paths: bool,
) -> Vec<std::path::PathBuf> {
    let positionals = extract_module_relative_paths(client_args, module_name);
    if positionals.is_empty() {
        return vec![module_root_dotdir(module_path)];
    }
    let mut sources = Vec::with_capacity(positionals.len());
    let mut all_empty = true;
    for raw in &positionals {
        let tail = raw.trim();
        if tail.is_empty() || tail == "." {
            sources.push(module_root_dotdir(module_path));
            continue;
        }
        all_empty = false;
        // Collapse `.` and `..` exactly as upstream's `sanitize_path` does at
        // depth 0 - see [`collapse_module_relative`]. The result is LEXICALLY
        // beneath the module root, so there is no traversing spelling left to
        // refuse; where it RESOLVES is decided by the sender's confined open
        // and its anchored directory scan, not here.
        let collapsed = collapse_module_relative(tail.trim_start_matches('/'), relative_paths);
        let trimmed = collapsed.as_str();
        if trimmed.is_empty() {
            sources.push(module_root_dotdir(module_path));
            continue;
        }
        // `trimmed` already carries the trailing slash whenever upstream's
        // sanitize would leave one, so the sender can detect a dotdir-style
        // source (upstream flist.c:2835-2845 appends `.` and sets DOTDIR_NAME
        // for any `fbuf[len-1] == '/'`). That covers the shapes the RAW tail
        // does not end with: `sym-to-dir/.` and `sym-to-dir/x/..` both sanitize
        // to `sym-to-dir/`, and without the marker flist.c:2937's
        // `copy_dirlinks || name_type != NORMAL_NAME` follow decision fails
        // over, so a symlinked directory ships as a symlink instead of its
        // contents. Upstream rsync joins module-relative paths with a literal
        // `/` regardless of host OS (util1.c pathjoin()), so build the result
        // the same way instead of going through PathBuf::join, which on Windows
        // inserts `\` and on macOS leaves a trailing `/` that doubles when we
        // re-append.
        // upstream flist.c tests `fbuf[len-1] == '/'` only - a trailing `\` is
        // part of the NAME on Unix, not a dotdir marker.
        push_expanded_source(module_path, trimmed, &mut sources);
    }
    if all_empty {
        return vec![module_root_dotdir(module_path)];
    }
    sources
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
/// upstream: `flist.c:2835-2845` - `fbuf[len - 1] == '/'` enters the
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
/// DOTDIR marker `flist.c:2824-2834` tests with `fbuf[len-1] == '/'` - and a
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
/// upstream: util1.c:757 - `strpbrk(arg, "*?[")` is the metaset. None of the
/// three bytes can be a separator, so testing the whole tail decides exactly
/// the same set of positionals as testing each segment would.
fn tail_has_glob_metachar(tail: &str) -> bool {
    tail.bytes().any(|b| matches!(b, b'*' | b'?' | b'['))
}

/// Expands one module-relative positional into `out`, glob-expanding it when
/// it carries a metacharacter and otherwise passing `joined` straight through.
///
/// upstream: util1.c:884 `glob_expand_module()` runs each module-relative
/// positional through `glob_expand()` (util1.c:835), whose `glob_match()`
/// (util1.c:736) walks the arg one `/`-separated segment at a time and matches
/// each segment against the directory's entries with `wildmatch()`. Without
/// this expansion, a request like `rsync rsync://host/mod/f*` walks a literal
/// path `<module>/f*` that does not exist, the sender returns 0 entries, and
/// the server sits in `recv_filter_list -> read_int(0)` waiting for the
/// receiver's phase-transition NDX while the receiver is still waiting for the
/// file list - a wire-level deadlock that surfaced as the upstream `daemon`
/// testsuite timing out on subtest 4 (test-from/f*) and subtest 5 (the same
/// with -U).
///
/// Upstream behaviour, mirrored here:
///   * Only positionals containing a glob metacharacter are expanded
///     (util1.c:757). Plain paths fall straight through.
///   * A pattern that matches nothing is preserved verbatim, matching
///     `glob_expand()`'s `glob.argc == save_argc` branch at util1.c:867
///     (the literal arg surfaces downstream as a normal `link_stat`
///     failure instead of a silent drop).
///   * Expansion is rooted at the module path so the resulting absolute
///     paths land inside the module's tree, the same containment
///     guarantee that the chroot / Landlock allowlist enforces. The
///     `..` collapse in the caller runs before this, so a pattern
///     reaching the globber is already confined to the module root.
fn push_expanded_source(
    module_path: &std::path::Path,
    tail: &str,
    out: &mut Vec<std::path::PathBuf>,
) {
    let joined = join_module_relative(module_path, tail);
    if !tail_has_glob_metachar(tail) {
        out.push(joined);
        return;
    }
    let matches = expand_relative_glob(module_path, tail);
    if matches.is_empty() {
        out.push(joined);
    } else {
        out.extend(matches);
    }
}

/// Expands a module-relative wire tail that may carry glob metacharacters in
/// any segment, rooted at `base`. Returns the matching absolute paths.
///
/// ⚠ Segments are split on `/` and ONLY on `/`, on every platform.
///
/// upstream: util1.c:752 - `glob_match()` finds each segment boundary with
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
fn expand_relative_glob(base: &std::path::Path, tail: &str) -> Vec<std::path::PathBuf> {
    let mut current = vec![base.to_path_buf()];
    for segment in tail.split('/') {
        // upstream: util1.c:752 - consecutive slashes leave an empty span,
        // and a `.` segment addresses the directory already reached.
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            // The caller's `collapse_module_relative` has already folded these
            // away; a survivor would climb out of the module, so refuse the
            // expansion and let the caller keep the literal arg.
            return Vec::new();
        }
        let mut next = Vec::new();
        if tail_has_glob_metachar(segment) {
            for dir in &current {
                let entries = match fast_io::literal_path(dir).and_then(std::fs::read_dir) {
                    Ok(it) => it,
                    Err(_) => continue,
                };
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    if let Some(name_str) = name.to_str() {
                        // upstream: util1.c:763-767 - the readdir() loop skips
                        // only `.` and `..`; other dotfiles are matched like
                        // any name (this is wildmatch, not POSIX glob(3), so
                        // there is no leading-dot special case). read_dir()
                        // never yields `.`/`..`, so no explicit skip is needed.
                        if glob_match_segment(segment, name_str) {
                            next.push(join_module_relative(dir, name_str));
                        }
                    }
                }
            }
            next.sort();
        } else {
            for dir in &current {
                next.push(join_module_relative(dir, segment));
            }
        }
        if next.is_empty() {
            return Vec::new();
        }
        current = next;
    }
    current
}

/// Single-segment glob matcher, delegated to the same `wildmatch()` port the
/// filter engine uses.
///
/// upstream: `util1.c:768` - the daemon glob matches each dirent with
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
fn glob_match_segment(pattern: &str, name: &str) -> bool {
    filters::wildmatch(pattern.as_bytes(), name.as_bytes())
}

/// A client's alt-basis directory in the spelling this platform opens.
///
/// On Windows `x\..\secret` and `C:secret` open `secret` below the module, and
/// a rule must be asked about that name. Elsewhere the value is unchanged.
fn basis_as_opened(given: &std::path::Path) -> std::path::PathBuf {
    let spelled = filters::pattern_path(&wire_spelling(given)).into_owned();
    #[cfg(windows)]
    let spelled =
        std::path::PathBuf::from(&*protocol::flist::stored_name(&spelled.to_string_lossy()));
    spelled
}

/// Clamps a client-supplied alt-basis path (`--link-dest` / `--copy-dest` /
/// `--compare-dest`) to the served module through upstream's own
/// `sanitize_path()`.
///
/// upstream: `main.c:1250-1255` - a daemon receiver passes every `basis_dir[]`
/// through `sanitize_path(NULL, dir, NULL, curr_dir_depth, SP_DEFAULT)` before
/// `check_alt_basis_dirs()` runs. That call **rewrites**; it never rejects. A
/// `--link-dest=../sibling` sent against the module root becomes `sibling`,
/// which then fails to exist and draws the `arg does not exist` warning at
/// `main.c:914` - so the operator learns their basis was out of tree instead of
/// silently getting a full copy. `curr_dir_depth` is the destination's depth
/// below the module root, so a client pushing into `mod/sub/` may legitimately
/// climb one level to `mod/sibling`; the budget is exactly "up to the module
/// root, no further".
///
/// `module_dir` is upstream's `module_dir`: the module's REAL path, never the
/// `.` a transfer entered before its privilege drop is served under. It is
/// the rootdir `sanitize_path()` puts in place of a leading `/`
/// (`util1.c:1242-1248`), so `/etc` addresses `<module>/etc`.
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
/// (`util1.c:1256`).
///
/// upstream: `util1.c:1242` picks the rooted arm on the literal byte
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
/// upstream: `main.c:1256-1257` runs `partial_dir` through the very same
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
    // upstream: util1.c:50 + :1486 - `curr_dir_depth` is the destination's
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
/// upstream: `options.c:2472-2473` -
/// `backup_dir = sanitize_path(NULL, backup_dir, NULL, 0, SP_DEFAULT)`. An
/// ABSOLUTE value becomes rooted at `module_dir`, while a RELATIVE one stays
/// relative with every `..` collapsed or dropped at depth 0.
///
/// A relative value is not anchored here, for the same reason
/// [`sanitize_partial_dir`] does not anchor one. Upstream anchors it at the
/// receiver's cwd, and `get_local_name()` (`main.c:845-872`) sets that cwd to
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
/// upstream: `options.c:2696-2697` sanitizes the value like `--backup-dir`, so
/// an ABSOLUTE value re-roots at `module_dir`. Unlike `--backup-dir`, the list
/// is opened while parsing arguments, when the cwd is still the module root
/// (`clientserver.c:1059`), so a RELATIVE value resolves below the module. oc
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
