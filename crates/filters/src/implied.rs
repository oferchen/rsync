//! Implied-include validation for received file-list names (CVE-2022-29154).
//!
//! When an rsync client pulls from a remote sender, it records each requested
//! source argument as an "implied include". The receiver then validates every
//! incoming file-list name against that set and refuses any name it never
//! asked for. This stops a malicious or buggy sender from injecting extra
//! files that would be written outside the intended destination.
//!
//! The rule set built here mirrors upstream `add_implied_include()`; the
//! per-name test in [`ImpliedIncludes::covers`] mirrors the receiver-side
//! `check_filter(&implied_filter_list, ...)` call.
//!
//! # Upstream Reference
//!
//! - `exclude.c:476` `add_implied_include()` - turns each requested source arg
//!   into one or more `FILTRULE_INCLUDE` rules (basename/relative handling,
//!   parent-dir implication for `--relative`, a trailing `/**` (`--recursive`)
//!   or `/*` (`--dirs`) rule, wildcard args producing `FILTRULE_WILD` rules).
//! - `flist.c:1368-1369` `recv_file_entry()` - rejects any received name for which
//!   `check_filter(&implied_filter_list, ...) <= 0` (no include match).
//! - `options.c:2675-2678` - `trust_sender_args` disables the mechanism for
//!   local/`--trust-sender`/server/old-style/`files-from-host` transfers; the
//!   caller reflects that by not building the list at all in those cases.

use std::collections::HashSet;
use std::path::Path;

use crate::compiled::{CompiledRule, path_match_bytes};
use crate::{FilterError, FilterRule};

/// Transfer options that shape how source args become implied-include rules.
///
/// These correspond to the upstream globals consulted by `add_implied_include`:
/// `relative_paths`, `recurse`, `xfer_dirs`, and the daemon-module flag.
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub struct ImpliedIncludeOptions {
    /// `--relative` (`relative_paths`): keep the path after a `/./` pivot and
    /// imply every parent directory instead of reducing the arg to its
    /// basename.
    pub relative: bool,
    /// `--recursive` (`recurse`): also add a trailing `arg/**` rule so the
    /// requested directory's whole subtree is accepted.
    pub recurse: bool,
    /// `--dirs` (`xfer_dirs`): add a trailing `arg/*` rule accepting the
    /// requested directory's immediate contents.
    pub dirs: bool,
    /// The source arg is a daemon `module/path` spec: strip the leading module
    /// name (everything up to and including the first `/`).
    ///
    /// upstream: `exclude.c:494-499` `skip_daemon_module`.
    pub skip_daemon_module: bool,
}

/// Set of implied-include rules built from a client's requested source args.
///
/// Construct with [`ImpliedIncludes::from_args`], then test each received
/// file-list name with [`ImpliedIncludes::covers`]. An empty set means the
/// mechanism is inactive and no name should be rejected.
#[derive(Debug, Default)]
pub struct ImpliedIncludes {
    opts: ImpliedIncludeOptions,
    rules: Vec<CompiledRule>,
    seen: HashSet<Vec<u8>>,
    /// Pattern text of every rule as upstream spells it, the key its
    /// `--relative` parent walk compares with `strcmp` (`exclude.c:599-604`).
    upstream_patterns: HashSet<Vec<u8>>,
    /// Whether an arg contributed a rule accepting the transfer root's own
    /// contents (upstream: the `/**` / `/*` patterns `is_implied_parent_dir()`
    /// scans for at `exclude.c:1155-1164`). Only the empty-arg branch of
    /// [`add_arg`](Self::add_arg) can produce them.
    root_content: bool,
    /// `who_am_i()` for upstream's `--debug=FILTER3` record trace, set only by
    /// [`trace_args`](Self::trace_args) once that level is active.
    trace_who: Option<&'static str>,
}

impl ImpliedIncludes {
    /// Creates an empty set for the given transfer options.
    #[must_use]
    pub fn new(opts: ImpliedIncludeOptions) -> Self {
        Self {
            opts,
            rules: Vec::new(),
            seen: HashSet::new(),
            upstream_patterns: HashSet::new(),
            root_content: false,
            trace_who: None,
        }
    }

    /// Builds the implied-include set from `args` under `opts`.
    ///
    /// Args are raw bytes: upstream records each requested source arg as the
    /// `char *` it received (`exclude.c:476` `add_implied_include()`), so a
    /// non-UTF-8 operand byte is an ordinary pattern byte here.
    ///
    /// # Errors
    ///
    /// Returns [`FilterError`] only if an implied pattern cannot be compiled
    /// even after literal escaping (not expected in practice).
    pub fn from_args<I, S>(opts: ImpliedIncludeOptions, args: I) -> Result<Self, FilterError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<[u8]>,
    {
        let mut this = Self::new(opts);
        for arg in args {
            this.add_arg(arg.as_ref())?;
        }
        Ok(this)
    }

    /// Prints upstream's `--debug=FILTER3` trace of recording `args` under
    /// `opts`: one `[who] add_implied_include(<pattern>)` line per rule
    /// upstream adds, in upstream's order. Below FILTER3 it returns at once
    /// without building anything.
    ///
    /// The receiver rebuilds its set for every received sub-list, so the trace
    /// is a separate call made once where upstream records the args.
    ///
    /// upstream: `exclude.c:476` `add_implied_include()`.
    ///
    /// # Errors
    ///
    /// Returns [`FilterError`] under the same condition as
    /// [`Self::from_args`].
    pub fn trace_args<I, S>(
        opts: ImpliedIncludeOptions,
        args: I,
        who: &'static str,
    ) -> Result<(), FilterError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<[u8]>,
    {
        if !logging::debug_gte(logging::DebugFlag::Filter, 3) {
            return Ok(());
        }
        let mut this = Self::new(opts);
        this.trace_who = Some(who);
        for arg in args {
            this.add_arg(arg.as_ref())?;
        }
        Ok(())
    }
    /// Adds the implied-include rules for a single requested source `arg`
    /// (raw bytes, see [`Self::from_args`]).
    ///
    /// upstream: `exclude.c:476` `add_implied_include()`.
    ///
    /// # Errors
    ///
    /// Returns [`FilterError`] if a synthesized pattern cannot be compiled even
    /// after literal escaping.
    pub fn add_arg(&mut self, arg: &[u8]) -> Result<(), FilterError> {
        let mut arg = arg;

        // upstream: exclude.c:494-499 - strip the daemon module name.
        if self.opts.skip_daemon_module {
            arg = arg
                .iter()
                .position(|&b| b == b'/')
                .map_or(b"", |idx| &arg[idx + 1..]);
        }

        // upstream: exclude.c:500-505 - --relative keeps the path after a
        // "/./" pivot; otherwise the arg is reduced to its basename.
        if self.opts.relative {
            if let Some(idx) = arg.windows(3).position(|w| w == b"/./") {
                arg = &arg[idx + 3..];
            }
        } else if let Some(idx) = arg.iter().rposition(|&b| b == b'/') {
            arg = &arg[idx + 1..];
        }

        // upstream: exclude.c:506-507 - a bare "." arg contributes no name rule.
        if arg == b"." {
            arg = b"";
        }

        // upstream: exclude.c:509-516 - `strpbrk(arg, "*[?")` decides whether
        // the arg builds FILTRULE_WILD rules; the check runs on the arg AFTER
        // the module/basename strip and BEFORE the escaping transform.
        let saw_wild = arg.iter().any(|b| matches!(b, b'*' | b'[' | b'?'));

        // upstream: exclude.c:509-574 - normalise the arg into an anchored
        // pattern, collapsing "//", "/./" and trailing "/" the way the C loop
        // does. Empty and "." segments are dropped.
        let segments: Vec<&[u8]> = arg
            .split(|&b| b == b'/')
            .filter(|seg| !seg.is_empty() && *seg != b".")
            .collect();

        if !segments.is_empty() {
            let joined = segments.join(&b'/');
            // upstream: exclude.c:521-533 - the char loop rewrites backslashes:
            // in a wild arg, a `\` that does not escape a wildcard char is
            // doubled so wildmatch keeps it literal; in a non-wild arg, a `\]`
            // drops the `\` ("a \] in a non-wild filter causes a problem").
            // Rules whose text carries no live wildcard are matched literally
            // (FILTRULE_WILD unset upstream, compile-time literalisation here),
            // so the raw single-backslash spelling is the literal form.
            let base = if saw_wild {
                anchor(&escape_backslashes_for_wild(&joined))
            } else {
                anchor(&drop_nonwild_bracket_escapes(&joined))
            };
            self.push_rule(&base, &base, false)?;

            // upstream: exclude.c:592-624 - with --relative every parent
            // directory of the arg is implied as a directory-only include.
            // A parent rule is FILTRULE_WILD only for a wild arg whose
            // sub-path holds `*[?\` (exclude.c:612); a parent without a live
            // wildcard is matched literally either way, and its literal name
            // keeps single backslashes (with `\]` reduced to `]`).
            if self.opts.relative {
                // upstream: exclude.c:594-608 - the walk runs deepest-first
                // and stops at the first parent whose pattern text is already
                // listed. The strcmp ignores FILTRULE_WILD, so a wild arg's
                // parent `/\\` (the name `\`) counts as present once a
                // non-wild arg listed `/\\` (the name `\\`), and vice versa.
                for depth in (1..segments.len()).rev() {
                    let raw = segments[..depth].join(&b'/');
                    let upstream = anchor(&if saw_wild {
                        escape_backslashes_for_wild(&raw)
                    } else {
                        drop_nonwild_bracket_escapes(&raw)
                    });
                    if self.upstream_patterns.contains(&upstream) {
                        break;
                    }
                    let raw_is_wild =
                        saw_wild && raw.iter().any(|b| matches!(b, b'*' | b'[' | b'?'));
                    let mut parent = if raw_is_wild {
                        upstream.clone()
                    } else {
                        anchor(&drop_nonwild_bracket_escapes(&raw))
                    };
                    parent.push(b'/');
                    self.push_rule(&parent, &upstream, true)?;
                }
            }
        }

        // upstream: exclude.c:633-667 - --recursive adds "arg/**" and --dirs
        // adds "arg/*" (an empty arg yields "/**" or "/*", accepting the tree).
        // Appending the wildcard suffix makes the rule wild, so a non-wild
        // base's backslashes are doubled first (exclude.c:640-647) to stay
        // literal under wildmatch.
        if self.opts.recurse || self.opts.dirs {
            let base = if segments.is_empty() {
                Vec::new()
            } else {
                let joined = segments.join(&b'/');
                if saw_wild {
                    anchor(&escape_backslashes_for_wild(&joined))
                } else {
                    anchor(&double_backslashes(&drop_nonwild_bracket_escapes(&joined)))
                }
            };
            let suffix: &[u8] = if self.opts.recurse { b"**" } else { b"*" };
            let pattern = [base.as_slice(), b"/", suffix].concat();
            self.push_rule(&pattern, &pattern, false)?;
            // upstream: exclude.c:1155-1164 - `/**` / `/*` are the only implied
            // patterns that accept the transfer root's own contents, and only an
            // empty (root) arg produces them.
            self.root_content |= segments.is_empty();
        }

        Ok(())
    }

    /// Returns `true` when no rules were built (mechanism inactive).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Tests whether `path` is covered by any implied-include rule.
    ///
    /// Equivalent to upstream `check_filter(&implied_filter_list, ...) > 0`:
    /// the list holds only include rules, so a match means the name was
    /// requested and a non-match means it should be rejected. Matching uses
    /// `check_descendants = false`, giving exactly upstream `rule_matches()`
    /// semantics (no synthetic `pattern/**` descendant matchers).
    ///
    /// `path` is a local path: on Windows its `\` separators are folded to
    /// `/` first. A received file-list name must go through
    /// [`Self::covers_name`] instead.
    #[must_use]
    pub fn covers(&self, path: &Path, is_dir: bool) -> bool {
        self.covers_name(&path_match_bytes(path), is_dir)
    }

    /// [`Self::covers`] for a name held as raw bytes - a received file-list
    /// name. The bytes are matched exactly as given on every platform:
    /// upstream runs this check on the received `thisname` before any path
    /// translation (flist.c:1368-1374), so a `\` in a wire name is a name
    /// byte, never a separator.
    #[must_use]
    pub fn covers_name(&self, name: &[u8], is_dir: bool) -> bool {
        self.rules
            .iter()
            .any(|rule| rule.matches_bytes(name, is_dir, false, None))
    }

    /// Returns `true` when `path` is only reachable as a *parent* of something
    /// the client requested - i.e. every implied rule it matches is
    /// directory-only, and none names it as a requested leaf.
    ///
    /// The receiver uses this to refuse a malicious sender that marks such a
    /// directory as a content dir: the honest encoding of an implied parent is
    /// `XMIT_TOP_DIR | XMIT_NO_CONTENT_DIR`, so trusting the sender's byte would
    /// let `--delete` sweep pre-existing siblings under the parent.
    ///
    /// An empty set returns `false` (the mechanism is inactive, as upstream's
    /// `!implied_filter_list.head` early return does). The transfer root is
    /// parent-only unless an empty source arg contributed a root-content rule.
    ///
    /// Upstream skips per-dir-merge and CVS-ignore rules, and considers only
    /// include rules; the implied list holds neither by construction (every rule
    /// is an anchored `FilterRule::include`), so no filtering is needed here.
    ///
    /// upstream: `exclude.c:1144` `is_implied_parent_dir()`.
    #[must_use]
    pub fn is_parent_only_dir(&self, path: &Path) -> bool {
        self.is_parent_only_name(&path_match_bytes(path))
    }

    /// [`Self::is_parent_only_dir`] for a directory name held as raw bytes - a
    /// received file-list name, matched exactly as given (see
    /// [`Self::covers_name`]).
    #[must_use]
    pub fn is_parent_only_name(&self, name: &[u8]) -> bool {
        if self.rules.is_empty() {
            return false;
        }

        // upstream: exclude.c:1151-1165 - the receiver's synthetic transfer-root
        // entry is exempt from the requested-name filter, so it is treated as
        // parent-only unless a root-content rule exists.
        if name == b"." || name == b"/." {
            return !self.root_content;
        }

        let mut parent_match = false;
        for rule in &self.rules {
            if !rule.matches_bytes(name, true, false, None) {
                continue;
            }
            // upstream: exclude.c:1174-1177 - only FILTRULE_DIRECTORY, set by a
            // written trailing `/` (exclude.c:287-290), makes a match
            // parent-only. A trailing `***` is FILTRULE_WILD3_SUFFIX
            // (exclude.c:340-345) and names the directory itself as content.
            if rule.has_trailing_slash() {
                parent_match = true;
                continue;
            }
            // upstream: exclude.c:1178-1180 - a non-directory include rule names
            // a leaf the client asked for, so the dir is legitimately content.
            return false;
        }
        parent_match
    }

    /// Compiles and stores one anchored include rule, de-duplicating repeats.
    ///
    /// When the pattern contains a live (unescaped) `[`, an additional rule with
    /// every such `[` escaped is stored so the *literal* bracketed name is also
    /// accepted. A remote shell may return a file matching the literal brackets
    /// when a `[foo]` glob idiom failed to expand, so upstream adds both the
    /// wildcard rule and the escaped-literal rule.
    ///
    /// upstream: `exclude.c:409` `maybe_add_literal_brackets_rule()`, invoked
    /// after each implied rule with a live `[` (exclude.c:590-591, 622-623, 665-666).
    ///
    /// `upstream` is the text upstream stores for the rule; it differs from
    /// `pattern` only for a parent rule, which has no bracket companion then.
    fn push_rule(
        &mut self,
        pattern: &[u8],
        upstream: &[u8],
        directory_only: bool,
    ) -> Result<(), FilterError> {
        let companion = escape_live_brackets(upstream);
        if let Some(who) = self.trace_who {
            trace_add_implied_include(who, upstream, directory_only);
            if let Some(escaped) = &companion {
                trace_add_implied_include(who, escaped, directory_only);
            }
        }
        if let Some(escaped) = companion {
            self.upstream_patterns.insert(escaped);
        }
        self.upstream_patterns.insert(upstream.to_vec());
        if self.seen.insert(pattern.to_vec()) {
            let compiled = CompiledRule::new(FilterRule::include(pattern.to_vec()))?;
            debug_assert_eq!(compiled.has_trailing_slash(), directory_only);
            self.rules.push(compiled);
        }
        if let Some(escaped) = escape_live_brackets(pattern)
            && self.seen.insert(escaped.clone())
        {
            let compiled = CompiledRule::new(FilterRule::include(escaped))?;
            debug_assert_eq!(compiled.has_trailing_slash(), directory_only);
            self.rules.push(compiled);
        }
        Ok(())
    }
}

/// Emits one `--debug=FILTER3` record line for a rule upstream stores as
/// `pattern`.
///
/// upstream: `exclude.c:589`, `:619` and `:664` print the name, parent and
/// `/**` / `/*` rules; `exclude.c:444` prints each literal-bracket companion
/// right after its rule. A parent is stored without its slash and flagged
/// `FILTRULE_DIRECTORY`, so the parent line (`%s/`) and a parent companion's
/// line both append `/`. The pattern is raw bytes, so the line is emitted
/// as bytes.
fn trace_add_implied_include(who: &str, pattern: &[u8], directory: bool) {
    let mut line = Vec::with_capacity(who.len() + pattern.len() + 26);
    line.push(b'[');
    line.extend_from_slice(who.as_bytes());
    line.extend_from_slice(b"] add_implied_include(");
    line.extend_from_slice(pattern);
    if directory {
        line.push(b'/');
    }
    line.push(b')');
    logging::emit_line(logging::LogCode::Info, &line);
}

/// Prepends the anchoring `/` to a pattern body.
fn anchor(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 1);
    out.push(b'/');
    out.extend_from_slice(body);
    out
}

/// Doubles every backslash so a wild rule keeps it literal under wildmatch.
///
/// upstream: `exclude.c:640-647` - appending the `/**` / `/*` suffix makes a
/// non-wild base wild, so its backslashes are doubled first.
fn double_backslashes(arg: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(arg.len() + 4);
    for &b in arg {
        if b == b'\\' {
            out.push(b'\\');
        }
        out.push(b);
    }
    out
}

/// Rewrites a wild arg's backslashes the way upstream's implied-include char
/// loop does: a `\` escaping a wildcard char (`*`, `[`, `?`) is kept as the
/// escape, a `\]` pair is kept verbatim, and every other `\` (including a
/// trailing one) is doubled so wildmatch treats it as a literal backslash.
///
/// upstream: `exclude.c:521-533` - `case '\\'` inside `add_implied_include()`
/// with `saw_wild` set.
fn escape_backslashes_for_wild(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 4);
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            match bytes.get(i + 1) {
                Some(b']') => {
                    out.extend_from_slice(b"\\]");
                    i += 2;
                    continue;
                }
                Some(b'*' | b'[' | b'?') => out.push(b'\\'),
                _ => out.extend_from_slice(b"\\\\"),
            }
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    out
}

/// Reduces every `\]` pair in a non-wild arg to a bare `]`.
///
/// upstream: `exclude.c:524-526` - "A `\]` in a non-wild filter causes a
/// problem, so drop the `\`". All other backslashes stay single: a non-wild
/// rule is matched literally, so they mean themselves.
fn drop_nonwild_bracket_escapes(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && bytes.get(i + 1) == Some(&b']') {
            out.push(b']');
            i += 2;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

/// Escapes every live (unescaped) `[` in `pattern` as `\[`, returning `None`
/// when the pattern has no live `[`.
///
/// upstream: `exclude.c:409` `maybe_add_literal_brackets_rule()` - a `\`
/// consumes the following byte (so an already-escaped `\[` is left alone), and
/// each remaining `[` is prefixed with a backslash so it matches literally.
fn escape_live_brackets(pattern: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(pattern.len() + 4);
    let mut cut = 0;
    let mut i = 0;
    let mut changed = false;
    while i < pattern.len() {
        if pattern[i] == b'\\' && i + 1 < pattern.len() {
            // Skip the escape pair verbatim so `\[` is not re-escaped.
            i += 2;
        } else if pattern[i] == b'[' {
            out.extend_from_slice(&pattern[cut..i]);
            out.push(b'\\');
            cut = i;
            changed = true;
            i += 1;
        } else {
            i += 1;
        }
    }
    if !changed {
        return None;
    }
    out.extend_from_slice(&pattern[cut..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::{ImpliedIncludeOptions, ImpliedIncludes, escape_live_brackets};
    use std::path::Path;

    fn covers(implied: &ImpliedIncludes, name: &str, is_dir: bool) -> bool {
        implied.covers(Path::new(name), is_dir)
    }

    #[test]
    fn recursive_pull_accepts_request_and_subtree_but_rejects_injection() {
        // `oc-rsync -r host:dir dest` requests only `dir`; the sender must not
        // be able to smuggle an unrelated `evil` (CVE-2022-29154).
        let opts = ImpliedIncludeOptions {
            recurse: true,
            ..Default::default()
        };
        let implied = ImpliedIncludes::from_args(opts, ["dir"]).unwrap();
        assert!(!implied.is_empty());
        assert!(covers(&implied, "dir", true));
        assert!(covers(&implied, "dir/file", false));
        assert!(covers(&implied, "dir/sub/deep", false));
        assert!(!covers(&implied, "evil", false));
        assert!(!covers(&implied, "dirEVIL", false));
    }

    #[test]
    fn non_recursive_pull_rejects_children_like_upstream() {
        // Without -r/-d upstream adds only `/dir`; a child arriving anyway is
        // an injection and must be rejected.
        let implied =
            ImpliedIncludes::from_args(ImpliedIncludeOptions::default(), ["dir"]).unwrap();
        assert!(covers(&implied, "dir", true));
        assert!(!covers(&implied, "dir/file", false));
    }

    #[test]
    fn non_relative_pull_reduces_arg_to_basename() {
        // `host:a/b` (no --relative) is sent as top-level `b`, so `b` is
        // implied and the parent `a` is not a valid received name.
        let opts = ImpliedIncludeOptions {
            recurse: true,
            ..Default::default()
        };
        let implied = ImpliedIncludes::from_args(opts, ["a/b"]).unwrap();
        assert!(covers(&implied, "b", true));
        assert!(covers(&implied, "b/c", false));
        assert!(!covers(&implied, "a", true));
        assert!(!covers(&implied, "a/evil", false));
    }

    #[test]
    fn relative_pull_implies_every_parent_directory() {
        // `-R host:a/b/c` keeps the full path and implies parents `a` and
        // `a/b` as directories.
        let opts = ImpliedIncludeOptions {
            relative: true,
            recurse: true,
            ..Default::default()
        };
        let implied = ImpliedIncludes::from_args(opts, ["a/b/c"]).unwrap();
        assert!(covers(&implied, "a", true));
        assert!(covers(&implied, "a/b", true));
        assert!(covers(&implied, "a/b/c", true));
        assert!(covers(&implied, "a/b/c/leaf", false));
        // A parent implied as a directory must not admit an unrequested file
        // sitting beside the requested path.
        assert!(!covers(&implied, "a/evil", false));
        assert!(!covers(&implied, "a/b/evil", false));
    }

    #[test]
    fn relative_pull_honours_dot_pivot() {
        // `-R host:src/./dir` pivots at "/./"; only `dir` and its subtree are
        // implied, not `src`.
        let opts = ImpliedIncludeOptions {
            relative: true,
            recurse: true,
            ..Default::default()
        };
        let implied = ImpliedIncludes::from_args(opts, ["src/./dir"]).unwrap();
        assert!(covers(&implied, "dir", true));
        assert!(covers(&implied, "dir/file", false));
        assert!(!covers(&implied, "src", true));
    }

    #[test]
    fn wildcard_arg_stays_active_and_wildcard_aware() {
        // upstream does NOT disable the check for wildcard args: it emits
        // a FILTRULE_WILD rule (exclude.c:579). A `d*` request admits matching
        // names and still rejects non-matching injections.
        let opts = ImpliedIncludeOptions {
            recurse: true,
            ..Default::default()
        };
        let implied = ImpliedIncludes::from_args(opts, ["d*"]).unwrap();
        assert!(covers(&implied, "data", true));
        assert!(covers(&implied, "data/file", false));
        assert!(!covers(&implied, "evil", false));
    }

    #[test]
    fn bare_star_arg_admits_everything() {
        // A top-level `*` naturally matches every name via `/ *` + `/ */**`,
        // reproducing upstream's effectively-permissive behaviour for `*`.
        let opts = ImpliedIncludeOptions {
            recurse: true,
            ..Default::default()
        };
        let implied = ImpliedIncludes::from_args(opts, ["*"]).unwrap();
        assert!(covers(&implied, "anything", false));
        assert!(covers(&implied, "any/thing", false));
    }

    #[test]
    fn trailing_slash_source_admits_bare_child_names() {
        // A trailing-slash source (`host:dir/`) transfers the directory's
        // CONTENTS, so the received names are bare children. upstream reduces
        // the arg to "" and (with -r) builds `/**`, admitting them. Regression
        // for over-rejecting `file`/`one` on a trailing-slash pull.
        let opts = ImpliedIncludeOptions {
            recurse: true,
            ..Default::default()
        };
        let implied = ImpliedIncludes::from_args(opts, ["/abs/A weird)name/"]).unwrap();
        assert!(covers(&implied, "file", false));
        assert!(covers(&implied, "one", false));
        assert!(covers(&implied, "sub/deep", false));
    }

    #[test]
    fn files_from_relative_entries_admit_requested_tree() {
        // --files-from implies --relative and disables recursion in favour of
        // --dirs (options.c:2313-2318, 2331-2332). `from/./` reduces to `/*`,
        // admitting every top-level name the whole-dir entry requested.
        let opts = ImpliedIncludeOptions {
            relative: true,
            recurse: false,
            dirs: true,
            skip_daemon_module: false,
        };
        let implied = ImpliedIncludes::from_args(
            opts,
            [
                "from/./",
                "from/./dir/subdir",
                "from/./dir/subdir/subsubdir2/",
                "from/./dir/subdir/foobar.baz",
            ],
        )
        .unwrap();
        // `from/./` -> `/*` admits every top-level requested name.
        assert!(covers(&implied, "empty", false));
        // Implied parent dirs and the listed paths.
        assert!(covers(&implied, "dir", true));
        assert!(covers(&implied, "dir/subdir", true));
        assert!(covers(&implied, "dir/subdir/foobar.baz", false));
        assert!(covers(&implied, "dir/subdir/subsubdir2", true));
        assert!(covers(&implied, "dir/subdir/subsubdir2/y", false));
    }

    #[test]
    fn files_from_without_whole_dir_entry_rejects_out_of_tree_name() {
        // Without a `from/./` whole-tree entry, a name outside every requested
        // path is still rejected - the check keeps its teeth under --files-from.
        let opts = ImpliedIncludeOptions {
            relative: true,
            recurse: false,
            dirs: true,
            skip_daemon_module: false,
        };
        let implied = ImpliedIncludes::from_args(opts, ["from/./dir/subdir"]).unwrap();
        assert!(covers(&implied, "dir", true));
        assert!(covers(&implied, "dir/subdir", true));
        assert!(covers(&implied, "dir/subdir/child", false));
        assert!(!covers(&implied, "empty", false));
        assert!(!covers(&implied, "other/evil", false));
    }

    #[test]
    fn dot_arg_with_recurse_accepts_whole_tree() {
        let opts = ImpliedIncludeOptions {
            recurse: true,
            ..Default::default()
        };
        let implied = ImpliedIncludes::from_args(opts, ["."]).unwrap();
        assert!(covers(&implied, "anything", false));
        assert!(covers(&implied, "deep/path/file", false));
    }

    #[test]
    fn daemon_module_prefix_is_stripped() {
        // A daemon `module/dir` arg drops the module name before building rules.
        let opts = ImpliedIncludeOptions {
            recurse: true,
            skip_daemon_module: true,
            ..Default::default()
        };
        let implied = ImpliedIncludes::from_args(opts, ["mod/dir"]).unwrap();
        assert!(covers(&implied, "dir", true));
        assert!(covers(&implied, "dir/file", false));
        assert!(!covers(&implied, "mod", true));
    }

    /// The three star suffixes under `-R -r`, from rsync 3.5.2's rules.
    ///
    /// upstream: exclude.c:340-345 gives `/a/***` FILTRULE_WILD3_SUFFIX and no
    /// FILTRULE_DIRECTORY, rule_matches() appends `/` to a directory under it
    /// (exclude.c:1034-1036), and is_implied_parent_dir() counts only
    /// FILTRULE_DIRECTORY rules as parent-only (exclude.c:1174-1180). So `a` is
    /// content under `a/***` and `a**`, but only the `/a/` parent under `a/**`.
    #[test]
    fn star_suffix_args_decide_parent_only_like_upstream() {
        let opts = ImpliedIncludeOptions {
            relative: true,
            recurse: true,
            ..Default::default()
        };

        let wild3 = ImpliedIncludes::from_args(opts, ["a/***"]).unwrap();
        assert!(covers(&wild3, "a", true));
        assert!(covers(&wild3, "a/x", false));
        assert!(covers(&wild3, "a/y/z", false));
        assert!(!covers(&wild3, "b", false));
        assert!(!wild3.is_parent_only_dir(Path::new("a")));

        let wild2 = ImpliedIncludes::from_args(opts, ["a/**"]).unwrap();
        assert!(covers(&wild2, "a", true));
        assert!(covers(&wild2, "a/x", false));
        assert!(!covers(&wild2, "b", false));
        assert!(wild2.is_parent_only_dir(Path::new("a")));

        let joined = ImpliedIncludes::from_args(opts, ["a**"]).unwrap();
        assert!(covers(&joined, "a", true));
        assert!(covers(&joined, "ab/c", false));
        assert!(!covers(&joined, "b", false));
        assert!(!joined.is_parent_only_dir(Path::new("a")));
    }

    /// A received name is matched as its bytes on every platform: rsync 3.5.2
    /// checks `thisname` before any path translation (flist.c:1368-1374), so a
    /// `\` in it is a name byte even where the local path syntax would read a
    /// separator. `a\` builds `/a\` and `/a\\/**` (exclude.c:640-646).
    #[test]
    fn wire_names_keep_their_backslash_bytes() {
        let opts = ImpliedIncludeOptions {
            recurse: true,
            ..Default::default()
        };
        let implied = ImpliedIncludes::from_args(opts, ["a\\"]).unwrap();
        assert!(implied.covers_name(b"a\\", true));
        assert!(implied.covers_name(b"a\\/x", false));
        assert!(!implied.covers_name(b"a/x", false));
        assert!(!implied.covers_name(b"a", true));
        assert!(!implied.is_parent_only_name(b"a\\"));
    }

    #[test]
    fn empty_args_leave_set_inactive() {
        let implied =
            ImpliedIncludes::from_args(ImpliedIncludeOptions::default(), Vec::<String>::new())
                .unwrap();
        assert!(implied.is_empty());
    }

    #[test]
    fn live_bracket_arg_also_admits_literal_name() {
        // upstream: exclude.c:409 maybe_add_literal_brackets_rule() - an arg
        // with a live `[` gets an extra escaped-bracket rule so the literal
        // name is admitted when the glob idiom failed to expand remotely. It is
        // stricter than a wildcard, never more permissive.
        let opts = ImpliedIncludeOptions {
            recurse: true,
            ..Default::default()
        };
        let implied = ImpliedIncludes::from_args(opts, ["a[b"]).unwrap();
        assert!(covers(&implied, "a[b", true));
        assert!(!covers(&implied, "evil", false));
    }

    // Windows splits a Path on `\` and NTFS names cannot contain one, so a
    // literal-backslash name only exists off Windows.
    #[cfg(not(windows))]
    #[test]
    fn backslash_name_round_trips_as_literal() {
        // A valid filename containing a literal backslash (an ordinary byte on
        // Unix) must be admitted by its own implied-include rule. upstream
        // records `back\slash.txt` as a NON-wild rule (no `*?[`) and matches it
        // with a literal strcmp (exclude.c:1064-1077), so the `\` stays literal.
        // Regression: oc's wildmatch treated `\s` as an escape, so the receiver
        // rejected the sender's own name as "unrequested file-list name",
        // aborting an oc<->oc SSH --files-from pull.
        let opts = ImpliedIncludeOptions {
            relative: true,
            dirs: true,
            ..Default::default()
        };
        let implied = ImpliedIncludes::from_args(opts, ["back\\slash.txt", "plain.txt"]).unwrap();
        assert!(covers(&implied, "back\\slash.txt", false));
        assert!(covers(&implied, "plain.txt", false));
        // The literal-backslash rule stays anchored: it must not admit an
        // unrelated injected name (CVE-2022-29154 teeth preserved).
        assert!(!covers(&implied, "evil", false));
    }

    // Windows splits a Path on `\` and NTFS names cannot contain one, so a
    // literal-backslash name only exists off Windows.
    #[cfg(not(windows))]
    #[test]
    fn wild_arg_backslash_is_doubled_to_stay_literal() {
        // upstream: exclude.c:527-530 - in a wildcard arg, a `\` that does not
        // escape a wildcard char is DOUBLED (`a\b*` -> `/a\\b*`), so wildmatch
        // treats it as a literal backslash. The rule therefore matches the
        // literal-backslash name and rejects the escape-interpreted one -
        // measured against upstream 3.5.0: a daemon pull of `mod/a\b*` where
        // the daemon serves `ab.txt` exits 4 with "rejecting unrequested
        // file-list name: ab.txt".
        let opts = ImpliedIncludeOptions {
            recurse: true,
            ..Default::default()
        };
        let implied = ImpliedIncludes::from_args(opts, ["a\\b*"]).unwrap();
        assert!(covers(&implied, "a\\b.txt", false));
        assert!(!covers(&implied, "ab.txt", false));
        // The doubled backslash also reaches the trailing `/**` rule.
        assert!(covers(&implied, "a\\bdir/inner", false));
        assert!(!covers(&implied, "abdir/inner", false));
    }

    #[test]
    fn wild_arg_backslash_before_wildcard_keeps_escape() {
        // upstream: exclude.c:527 - a `\` that escapes a wildcard char
        // (`*`, `[`, `?`) is NOT doubled: `a\*` stays `/a\*`, matching only
        // the literal name `a*`.
        let opts = ImpliedIncludeOptions {
            recurse: true,
            ..Default::default()
        };
        let implied = ImpliedIncludes::from_args(opts, ["a\\*"]).unwrap();
        assert!(covers(&implied, "a*", false));
        assert!(!covers(&implied, "ab.txt", false));
        assert!(!covers(&implied, "a\\b.txt", false));
    }

    #[test]
    fn nonwild_arg_backslash_bracket_drops_the_backslash() {
        // upstream: exclude.c:524-526 - "A \] in a non-wild filter causes a
        // problem, so drop the \". The non-wild rule text becomes `/a]b`,
        // matched literally.
        let opts = ImpliedIncludeOptions {
            recurse: true,
            ..Default::default()
        };
        let implied = ImpliedIncludes::from_args(opts, ["a\\]b"]).unwrap();
        assert!(covers(&implied, "a]b", true));
        assert!(!covers(&implied, "a\\]b", true));
    }

    // Windows splits a Path on `\` and NTFS names cannot contain one, so a
    // literal-backslash name only exists off Windows.
    #[cfg(not(windows))]
    #[test]
    fn nonwild_backslash_arg_recurse_rule_stays_literal() {
        // upstream: exclude.c:640-647 - appending `/**` to a non-wild arg
        // that contains backslashes doubles them first, so the wild rule
        // still means a LITERAL backslash.
        let opts = ImpliedIncludeOptions {
            recurse: true,
            ..Default::default()
        };
        let implied = ImpliedIncludes::from_args(opts, ["a\\b"]).unwrap();
        assert!(covers(&implied, "a\\b", true));
        assert!(covers(&implied, "a\\b/inner", false));
        assert!(!covers(&implied, "ab", true));
        assert!(!covers(&implied, "ab/inner", false));
    }

    // Windows splits a Path on `\` and NTFS names cannot contain one, so a
    // literal-backslash name only exists off Windows.
    #[cfg(not(windows))]
    #[test]
    fn relative_wild_arg_parent_with_bracket_escape_matches_literal_bracket() {
        // upstream: exclude.c:592-624 - parent-dir rules derive from the
        // TRANSFORMED pattern and are FILTRULE_WILD when the sub-path holds
        // `*[?\` (exclude.c:612), so `\]` in a wild arg's parent matches the
        // literal `]` name.
        let opts = ImpliedIncludeOptions {
            relative: true,
            recurse: true,
            ..Default::default()
        };
        let implied = ImpliedIncludes::from_args(opts, ["p\\]q/leaf*"]).unwrap();
        assert!(covers(&implied, "p]q", true));
        assert!(covers(&implied, "p]q/leafy", true));
        assert!(!covers(&implied, "p\\]q", true));
        // Parent with a plain backslash stays a literal backslash.
        let implied = ImpliedIncludes::from_args(opts, ["dir\\x/leaf*"]).unwrap();
        assert!(covers(&implied, "dir\\x", true));
        assert!(!covers(&implied, "dirx", true));
    }

    #[test]
    fn escape_live_brackets_escapes_only_live_brackets() {
        assert_eq!(
            escape_live_brackets(b"a[b").as_deref(),
            Some(b"a\\[b".as_slice())
        );
        assert_eq!(
            escape_live_brackets(b"/x[y]z/**").as_deref(),
            Some(b"/x\\[y]z/**".as_slice())
        );
        // Already-escaped `\[` is left alone; no live `[` means no rewrite.
        assert_eq!(escape_live_brackets(b"a\\[b"), None);
        assert_eq!(escape_live_brackets(b"plain/name"), None);
    }
}

/// Pins the `--debug=FILTER3` record trace against lines measured from rsync
/// 3.5.2 (`exclude.c:444,589,619,664`).
#[cfg(test)]
mod trace_tests {
    use super::{ImpliedIncludeOptions, ImpliedIncludes};

    fn trace(level: u8, opts: ImpliedIncludeOptions, args: &[&[u8]]) -> Vec<String> {
        logging::init(logging::VerbosityConfig::default());
        for step in 1..=level {
            logging::apply_debug_flag(&format!("filter{step}")).expect("filter debug flag");
        }
        drop(logging::drain_events());
        ImpliedIncludes::trace_args(opts, args.iter().copied(), "Receiver").expect("trace");
        logging::drain_events()
            .into_iter()
            .map(|event| match event {
                logging::DiagnosticEvent::Info { message, .. }
                | logging::DiagnosticEvent::Debug { message, .. } => message,
                logging::DiagnosticEvent::Bytes { message, .. } => {
                    String::from_utf8(message).expect("utf-8 trace line")
                }
            })
            .collect()
    }

    /// The `--files-from` entries of the oracle fixture: a nested path, a
    /// sibling under the same parents, a name with a live `[`, a name with a
    /// backslash, and a wild name with a backslash under two parents.
    const FILES_FROM: [&[u8]; 5] = [
        b"a/b/c/f",
        b"a/b/d",
        b"w[x]y/h",
        b"back\\sl",
        b"v[1]\\e/u/o",
    ];

    /// WHY: `--debug=FILTER3` shows which names the receiver will accept from
    /// the sender. Every rule upstream adds prints once, in the order it is
    /// added: the name, each new parent deepest-first with a `/`, the `/**`
    /// rule, each followed by its literal-bracket twin. A parent already
    /// recorded ends the walk, so `a/b/d` prints no parents. A wild name
    /// doubles a plain backslash; a non-wild one doubles it only in `/**`.
    /// Lines from `rsync -r --files-from` with rsync 3.5.2.
    #[test]
    fn filter3_prints_every_recorded_rule_like_upstream() {
        let opts = ImpliedIncludeOptions {
            relative: true,
            recurse: true,
            ..Default::default()
        };
        assert_eq!(
            trace(3, opts, &FILES_FROM),
            [
                "[Receiver] add_implied_include(/a/b/c/f)",
                "[Receiver] add_implied_include(/a/b/c/)",
                "[Receiver] add_implied_include(/a/b/)",
                "[Receiver] add_implied_include(/a/)",
                "[Receiver] add_implied_include(/a/b/c/f/**)",
                "[Receiver] add_implied_include(/a/b/d)",
                "[Receiver] add_implied_include(/a/b/d/**)",
                "[Receiver] add_implied_include(/w[x]y/h)",
                "[Receiver] add_implied_include(/w\\[x]y/h)",
                "[Receiver] add_implied_include(/w[x]y/)",
                "[Receiver] add_implied_include(/w\\[x]y/)",
                "[Receiver] add_implied_include(/w[x]y/h/**)",
                "[Receiver] add_implied_include(/w\\[x]y/h/**)",
                "[Receiver] add_implied_include(/back\\sl)",
                "[Receiver] add_implied_include(/back\\\\sl/**)",
                "[Receiver] add_implied_include(/v[1]\\\\e/u/o)",
                "[Receiver] add_implied_include(/v\\[1]\\\\e/u/o)",
                "[Receiver] add_implied_include(/v[1]\\\\e/u/)",
                "[Receiver] add_implied_include(/v\\[1]\\\\e/u/)",
                "[Receiver] add_implied_include(/v[1]\\\\e/)",
                "[Receiver] add_implied_include(/v\\[1]\\\\e/)",
                "[Receiver] add_implied_include(/v[1]\\\\e/u/o/**)",
                "[Receiver] add_implied_include(/v\\[1]\\\\e/u/o/**)",
            ]
        );
    }

    /// WHY: without `--relative` the arg is cut to its basename and no parent
    /// prints; `--dirs` adds `/*` instead of `/**`. Lines from
    /// `rsync -d host:src/a host:src/back\sl` with rsync 3.5.2.
    #[test]
    fn filter3_without_relative_prints_basename_and_dirs_rules() {
        let opts = ImpliedIncludeOptions {
            dirs: true,
            ..Default::default()
        };
        assert_eq!(
            trace(3, opts, &[b"src/a", b"src/back\\sl"]),
            [
                "[Receiver] add_implied_include(/a)",
                "[Receiver] add_implied_include(/a/*)",
                "[Receiver] add_implied_include(/back\\sl)",
                "[Receiver] add_implied_include(/back\\\\sl/*)",
            ]
        );
    }

    /// WHY: upstream gates every line on `DEBUG_GTE(FILTER, 3)`; FILTER2 is
    /// the `add_rule` level and must not print these.
    #[test]
    fn filter2_prints_no_implied_include_lines() {
        let opts = ImpliedIncludeOptions {
            relative: true,
            recurse: true,
            ..Default::default()
        };
        assert!(trace(2, opts, &FILES_FROM).is_empty());
    }
}

#[cfg(all(test, unix))]
mod upstream_parity;
