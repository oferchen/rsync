use super::parse::{FilterParseError, ParsedFilterDirective, parse_filter_directive_line};
use crate::local_copy::LocalCopyError;
use crate::local_copy::filter_program::{
    DirMergeEnforcedKind, DirMergeOptions, DirMergeParser, FilterProgramError,
};
use filters::{FilterRule, RuleSource};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// How the merge file being parsed was NAMED.
///
/// This is upstream's `template` argument to `parse_filter_file()`, reduced to
/// the single bit `rule_src_where()` reads out of it. Upstream computes
/// `named_by_file = TEXT_FROM_FILE(template)` and then chooses at
/// exclude.c:1753:
///
/// ```c
/// rule_src_file = named_by_file ? NULL : src_name;
/// ```
///
/// so a merge file the OPERATOR named is reported by path and line, while one
/// named by another file's contents is not. The distinction is a security
/// boundary, not a formatting preference: the second path's name is itself
/// peer-controlled text.
///
/// upstream: exclude.c:67-69 TEXT_FROM_FILE + exclude.c:1738-1754
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MergeFileOrigin {
    /// Named by an argument - `-F`, or a `--filter=': NAME'` rule. Upstream's
    /// `named_by_file == 0` arm, which shows the file's own path and line.
    Argument,
    /// Named by another merge file's contents. Upstream's `named_by_file != 0`
    /// arm; the naming file was read and closed, so it reports
    /// `a file read earlier` (exclude.c:78) and never the path.
    NamedByFile,
}

impl MergeFileOrigin {
    /// The provenance to report for a rule read out of this merge file.
    ///
    /// `line` is the 1-based physical line number, or `None` for a
    /// whitespace-split file - upstream sets `rule_src_line = -1` there
    /// (exclude.c:1754) because a word has no line to name.
    fn rule_source<'a>(self, name: &'a str, line: Option<usize>) -> RuleSource<'a> {
        match self {
            Self::Argument => match line {
                Some(line) => RuleSource::File { name, line },
                None => RuleSource::FileWordSplit { name },
            },
            Self::NamedByFile => RuleSource::FileReadEarlier,
        }
    }
}

/// Wraps a `FilterProgramError` as a `LocalCopyError` with file path context,
/// reporting the failure through the standard `compile filter file` operation
/// label so callers see consistent error messages.
pub(crate) fn filter_program_local_error(
    path: &Path,
    error: &FilterProgramError,
) -> LocalCopyError {
    LocalCopyError::io(
        "compile filter file",
        path.to_path_buf(),
        io::Error::new(io::ErrorKind::InvalidData, error.to_string()),
    )
}

/// Resolves a per-directory merge file pattern against `base`.
///
/// Absolute patterns whose root component is `/` are stripped of that root and
/// joined onto `base`, mirroring upstream's treatment of root-anchored
/// `dir-merge` paths. Relative patterns are joined to `base` directly.
pub(crate) fn resolve_dir_merge_path(base: &Path, pattern: &Path) -> PathBuf {
    if pattern.is_absolute()
        && let Ok(stripped) = pattern.strip_prefix(Path::new("/"))
    {
        return base.join(stripped);
    }

    base.join(pattern)
}

/// Reports whether `error` says the *name* was too long, rather than something
/// about the file it names.
///
/// upstream decides this before the syscall, against its own fixed buffer:
/// `parse_merge_name` refuses when `d_len + fn_len >= MAXPATHLEN` after
/// prepending the scanned directory (exclude.c:739-744). oc composes a
/// `PathBuf` with no ceiling of its own, so the authority on "too long" is the
/// platform - and `MAXPATHLEN` resolves to the same `PATH_MAX` the kernel
/// enforces (rsync.h:761-763 only supplies 1024 when `<sys/param.h>` did not),
/// so the two rules coincide on both supported platforms.
///
/// This is not the errno-as-policy shape that keying a confinement fallback on
/// a runtime errno would be: `ENAMETOOLONG` *is* the condition being reported,
/// not a proxy for a decision made elsewhere.
#[cfg(unix)]
fn name_too_long(error: &io::Error) -> bool {
    error.raw_os_error() == Some(fast_io::errno::ENAMETOOLONG)
}

/// Windows reports the same condition as `ERROR_FILENAME_EXCED_RANGE`.
#[cfg(not(unix))]
fn name_too_long(error: &io::Error) -> bool {
    const ERROR_FILENAME_EXCED_RANGE: i32 = 206;
    error.raw_os_error() == Some(ERROR_FILENAME_EXCED_RANGE)
}

/// Probes `candidate` for a per-directory merge file, reporting whether there
/// is one to load.
///
/// Returns `false` for every reason upstream has to skip a per-dir merge
/// without failing the transfer: the file is absent, it is not a regular file,
/// or the composed `<scanned directory>/<pattern>` name overflows the
/// platform's path limit. The last case is announced first, at `FERROR`, with
/// `pattern` routed through the provenance funnel; the other two are silent.
///
/// upstream: exclude.c:739-744 `parse_merge_name` prints
/// `merge-file name overflows: %s` and returns NULL, and the caller drops the
/// rule (exclude.c:1577-1580) rather than aborting - the per-dir merge is
/// parsed without `XFLG_FATAL_ERRORS` (exclude.c:912), the same reason a
/// missing merge file is not an error either.
///
/// `source` is the rule's provenance. The pattern is passed, never the resolved
/// path: the resolved path is what overflowed, but it embeds the pattern
/// verbatim and printing it would defeat the redaction the funnel exists for.
pub(crate) fn dir_merge_file_present(
    candidate: &Path,
    pattern: &Path,
    source: filters::RuleSource<'_>,
) -> Result<bool, LocalCopyError> {
    let metadata = match fs::metadata(candidate) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) if name_too_long(&error) => {
            let spelled = pattern.to_string_lossy();
            logging::emit_info_coded(
                logging::InfoFlag::Misc,
                0,
                logging::LogCode::Error,
                filters::merge_name_overflows(&source.rule_text(&spelled)),
            );
            return Ok(false);
        }
        Err(error) => {
            return Err(LocalCopyError::io(
                "inspect filter file",
                candidate.to_path_buf(),
                error,
            ));
        }
    };

    Ok(metadata.is_file())
}

/// Applies the per-directory merge `options` to `rule` as defaults.
///
/// Anchors the rule to the source root when configured, marks it perishable,
/// and overrides the sender/receiver flags when the merge directive specified
/// either side modifier. Returns the rule unchanged when no defaults apply.
///
/// When `delete_excluded` is set and neither side modifier was specified on
/// the merge directive, mirrors upstream's per-token implicit SENDER_SIDE
/// flag for rules expanded out of merge/dir-merge files.
///
/// # Upstream Reference
///
/// `exclude.c:1478-1481 parse_rule_tok`:
///
/// ```c
/// if (delete_excluded
///  && !(rule->rflags & (FILTRULES_SIDES|FILTRULE_MERGE_FILE|FILTRULE_PERDIR_MERGE)))
///     rule->rflags |= FILTRULE_SENDER_SIDE;
/// ```
///
/// The OR'ing fires for every rule produced by `parse_rule_tok`, including
/// tokens expanded from a `:C .cvsignore` per-directory merge or the
/// built-in `get_cvs_excludes()` patterns. Only the wrapper merge/dir-merge
/// directives themselves are skipped (FILTRULE_MERGE_FILE /
/// FILTRULE_PERDIR_MERGE bits), not the per-token rules they expand into.
/// Reports upstream's "dodgy" side conflict between a merge template and a
/// rule read out of the merge file.
///
/// upstream: exclude.c:1447-1456
///
/// ```c
/// if (template->rflags & FILTRULES_SIDES) {
///     if (rule->rflags & FILTRULES_SIDES)
///         filter_rule_err("specified-side merge file contains specified-side filter", ...);
///     rule->rflags |= template->rflags & FILTRULES_SIDES;
/// }
/// ```
///
/// The refusal sits ABOVE the inherit, so the conflicting side is never
/// applied, and it covers every rule the file holds, merge rules included -
/// `P`/`R` too, matching measured rsync 3.5.0 behaviour. A `C` rule's side
/// lives on its template.
fn directive_side_conflict(directive: &ParsedFilterDirective, options: &DirMergeOptions) -> bool {
    options.specifies_side()
        && match directive {
            ParsedFilterDirective::Rule(rule) => rule.specifies_side(),
            ParsedFilterDirective::CvsIgnore(template) => template.sides().is_some(),
            ParsedFilterDirective::Merge {
                options: Some(merge),
                ..
            }
            | ParsedFilterDirective::DirMerge { options: merge, .. } => merge.specifies_side(),
            ParsedFilterDirective::Merge { options: None, .. } | ParsedFilterDirective::Clear => {
                false
            }
        }
}

/// The side conflict as upstream reports it: a `filter_rule_err`, whose text
/// goes through `rule_text` (exclude.c:133-137), so a file's line is never
/// echoed.
fn side_conflict_error(text: &str, source: RuleSource<'_>) -> FilterParseError {
    FilterParseError::new(format!(
        "specified-side merge file contains specified-side filter: {}",
        source.rule_text(text)
    ))
}

pub(crate) fn apply_dir_merge_rule_defaults(
    mut rule: FilterRule,
    options: &DirMergeOptions,
    delete_excluded: bool,
) -> FilterRule {
    // upstream: exclude.c:1229, :1261 - a merge rule's `/` reaches every rule
    // it loads as FILTRULE_ABS_PATH; the pattern is matched, not rewritten.
    if options.anchor_root_enabled() {
        rule = rule.with_abs_path(true);
    }

    if options.perishable() {
        rule = rule.with_perishable(true);
    }

    let sender_override = options.sender_side_override();
    let receiver_override = options.receiver_side_override();

    if let Some(sender) = sender_override {
        rule = rule.with_sender(sender);
    }

    if let Some(receiver) = receiver_override {
        rule = rule.with_receiver(receiver);
    }

    if delete_excluded
        && sender_override.is_none()
        && receiver_override.is_none()
        && !rule.specifies_side()
        && matches!(
            rule.action(),
            filters::FilterAction::Include | filters::FilterAction::Exclude
        )
    {
        rule = rule.with_receiver(false);
    }

    rule
}

/// Propagates a parent dir-merge's SIDE flags onto a nested `dir-merge`
/// directive that specified none of its own.
///
/// upstream: exclude.c:1447-1456 - a nested per-dir merge inherits the
/// enclosing template's FILTRULES_SIDES when it carries no side modifier of its
/// own. Without this, a `:s .filt` whose body declares `dir-merge .filt2` would
/// load `.filt2` as both-sides, wrongly protecting a sender-side-hidden file
/// from `--delete`.
fn inherit_dir_merge_side(nested: DirMergeOptions, parent: &DirMergeOptions) -> DirMergeOptions {
    if nested.sender_side_override().is_some() || nested.receiver_side_override().is_some() {
        return nested;
    }
    let mut nested = nested;
    if parent.sender_side_override() == Some(true) {
        nested = nested.sender_modifier();
    }
    if parent.receiver_side_override() == Some(true) {
        nested = nested.receiver_modifier();
    }
    nested
}

/// Nested per-directory merge declaration encountered while loading another
/// filter file.
///
/// upstream: exclude.c:1332-1339 - a `dir-merge` directive inside a merge file
/// registers a new per-directory merge rule whose filename gets looked up in
/// every subdirectory subsequently entered. The rule is NOT expanded against
/// the enclosing file's directory.
#[derive(Clone, Debug)]
pub(crate) struct NestedDirMerge {
    /// Bare merge-file name to look up in each subdirectory entered beneath
    /// the scope where this directive appeared.
    pub(crate) pattern: PathBuf,
    /// Parser configuration for the registered per-directory merge rule.
    pub(crate) options: DirMergeOptions,
}

/// Accumulated rules loaded from a single
/// per-directory merge file (and any files it transitively merges).
#[derive(Default)]
pub(crate) struct DirMergeEntries {
    /// Filter rules parsed from the merge file, in source order.
    pub(crate) rules: Vec<FilterRule>,
    /// Nested `dir-merge`/`:` declarations to register as per-directory rules
    /// for subsequent subdirectory traversal.
    pub(crate) nested_dir_merges: Vec<NestedDirMerge>,
    /// Indicates a clear directive was encountered, meaning inherited rules
    /// from parent directories should also be cleared.
    pub(crate) clear_inherited: bool,
}

impl DirMergeEntries {
    fn push_rule(&mut self, rule: FilterRule) {
        // upstream: exclude.c:259-275 add_rule() logs every parsed rule at
        // `DEBUG_GTE(FILTER, 2)`, routing the text through `rule_text_len` and
        // the action prefix through `rule_detail`. Every rule reaching this
        // funnel came out of a merge file's *contents*, which upstream
        // describes as `a file read earlier` (exclude.c:78) - the naming rule
        // was read and closed long ago and its origin is not retained.
        //
        // Emitting here rather than at rule compilation is upstream's
        // placement: `add_rule` runs with the provenance in hand, which is what
        // decides whether the text may be shown. Compiling is downstream of the
        // parse, where provenance has been dropped - so a trace emitted there
        // echoed merged-file contents verbatim.
        filters::trace_add_rule(
            rule.action(),
            &String::from_utf8_lossy(rule.pattern()),
            &filters::RuleSource::FileReadEarlier,
        );
        // The same provenance is RETAINED ON THE RULE, not just consumed here:
        // the match trace (`report_filter_result`, exclude.c:1099) fires when
        // this rule matches a path, long after this parse returns, and it needs
        // the identical redaction. upstream keeps it as the rule's
        // `FILTRULE_FROM_FILE` bit for exactly that reason.
        self.rules
            .push(rule.with_source(filters::OwnedRuleSource::FileReadEarlier));
    }

    fn push_nested_dir_merge(&mut self, nested: NestedDirMerge) {
        // upstream: exclude.c:1558-1571 - a `:e` directive synthesises an
        // exclude for the merge file's own BASENAME at REGISTRATION, into the
        // ENCLOSING list, then clears FILTRULE_EXCLUDE_SELF so it is added
        // exactly once. `self.rules` is that enclosing list: it holds the rules
        // of the merge file this directive was read out of. Pushing it here,
        // ahead of the nested registration, keeps upstream's order (the exclude
        // precedes the merge rule's own add_rule at :1593) and - crucially -
        // makes the exclude exist whether or not a file by that name is ever
        // found in any directory. Deferring it to the load of that file, as oc
        // did, meant a `:e` naming an absent file excluded nothing.
        //
        // push_rule stamps `FileReadEarlier`, which is the provenance upstream
        // gives it: `excl_self->rflags = rule->rflags & FILTRULE_FROM_FILE`.
        // The bracketed literal of a `:e excl-self-[x]9` therefore stays
        // withheld from the match trace, as it must - it came out of a file.
        if nested.options.excludes_self() {
            let name = nested.pattern.to_string_lossy();
            let excluded = filters::merge_file_basename(&name).to_owned();
            self.push_rule(FilterRule::exclude(excluded));
        }
        self.nested_dir_merges.push(nested);
    }

    /// Merges another set of entries into this one.
    ///
    /// A `clear_inherited` flag in the nested entries propagates to this set,
    /// matching upstream's behaviour when a merged filter file contains `!`
    /// or `clear`: the directive wipes accumulated rules from this scope as
    /// well as parent scopes.
    fn extend(&mut self, mut other: DirMergeEntries) {
        if other.clear_inherited {
            self.rules.clear();
            self.nested_dir_merges.clear();
            self.clear_inherited = true;
        }
        self.rules.append(&mut other.rules);
        self.nested_dir_merges.append(&mut other.nested_dir_merges);
    }
}

/// Loads filter rules from `path`, recursing into nested `merge` directives.
///
/// `options` controls the parser (whitespace-vs-line, comment handling,
/// enforced include/exclude kind) used for this file. `visited` is a
/// canonical-path stack used to detect cycles: if `path` would re-enter a file
/// already on the stack the function returns an error rather than recursing
/// infinitely. On success the visited entry is popped before returning.
///
/// A `C` rule in the file stands for `cvs`, the session's CVS ignore list.
///
/// `delete_excluded` propagates upstream's per-token implicit SENDER_SIDE
/// flag (`exclude.c:1478-1481 parse_rule_tok`) onto every rule produced from
/// this merge file when neither side modifier was specified on the dir-merge
/// directive itself. This ensures the receiver's delete-pass treats expanded
/// per-token rules the same way `add_rule()` flags them when the user passed
/// `--delete-excluded`.
pub(crate) fn load_dir_merge_rules_recursive(
    path: &Path,
    options: &DirMergeOptions,
    delete_excluded: bool,
    visited: &mut Vec<PathBuf>,
    origin: MergeFileOrigin,
    cvs: &filters::CvsSession,
) -> Result<DirMergeEntries, LocalCopyError> {
    // upstream: exclude.c:1619-1627 parse_filter_file() bounds the nesting
    // DEPTH at MAX_MERGE_DEPTH (exclude.c:168) rather than detecting a cycle.
    // `visited` is the enclosing merge chain, so its length is that depth.
    //
    // The depth bound strictly subsumes a cycle test: a self-including file
    // reaches the cap after 32 cheap re-reads, and a long non-cyclic chain -
    // which no "have I seen this file?" test refuses - is bounded too.
    //
    // Upstream drops the rule rather than aborting here, because the per-dir
    // merge is parsed without XFLG_FATAL_ERRORS (exclude.c:1623-1626 gates
    // exit_cleanup on that flag). That is the same choice the failed-open arm
    // below already makes, so both refusals leave the transfer running.
    if visited.len() >= filters::MAX_MERGE_DEPTH {
        // upstream renders the offending directive with rule_text(), i.e. the
        // rule as written; oc reaches this site with the resolved merge target
        // only, so it reports that. `sender` is upstream's who_am_i() here:
        // the merge chain is walked by the file-list scan, which is the
        // sender's phase (exclude.c is reached from flist.c:send_directory).
        logging::emit_info_coded(
            logging::InfoFlag::Misc,
            0,
            logging::LogCode::Error,
            filters::depth_limit_exceeded("sender", &path.display().to_string()),
        );
        return Ok(DirMergeEntries::default());
    }

    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    visited.push(canonical);

    // The merge file is opened from a scanned source directory, so every
    // component may be attacker-controlled. Refuse a symlink owned by neither
    // uid 0 nor our euid, exactly as upstream does for the same open.
    //
    // upstream: exclude.c:1683 parse_filter_file() -> syscall.c:744
    // open_no_attacker_symlinks(); trust rule at syscall.c:499.
    let file = match open_merge_file(path) {
        Ok(file) => file,
        // The refusal is NOT fatal. Upstream calls parse_filter_file() with
        // XFLG_ANCHORED2ABS and *not* XFLG_FATAL_ERRORS, so a merge file it
        // cannot open is silently skipped: no rule is added and the transfer
        // proceeds. Aborting here would fail a transfer upstream completes.
        Err(error) if fast_io::is_symlink_refusal(&error) => {
            return Ok(DirMergeEntries::default());
        }
        Err(error) => return Err(LocalCopyError::io("read filter file", path, error)),
    };
    let mut entries = DirMergeEntries::default();

    // upstream: exclude.c:133-137 filter_rule_err() - unrecognised filter rules exit with
    // RERR_SYNTAX (1), not RERR_PARTIAL (23).
    let map_error = |error: FilterParseError| LocalCopyError::filter_syntax(error.to_string());

    // upstream: exclude.c:1723-1727 - `strlcpy(src_name, fname, ...)` captures
    // the name BEFORE dirbuf is cut back, so the reported location is the merge
    // file as given, not the directory it was found in; a per-directory file is
    // given by its absolute dirbuf path.
    let src_name = filters::per_dir_merge_report_name(path)
        .display()
        .to_string();

    let mut contents = String::new();
    io::BufReader::new(file)
        .read_to_string(&mut contents)
        .map_err(|error| LocalCopyError::io("read filter file", path, error))?;

    match options.parser() {
        DirMergeParser::Whitespace { enforce_kind } => {
            let enforce_kind = *enforce_kind;
            for token in contents.split_whitespace() {
                if token.is_empty() {
                    continue;
                }

                if token == "!" || token == "clear" {
                    if options.list_clear_allowed() {
                        entries.rules.clear();
                        entries.clear_inherited = true;
                        continue;
                    }
                    return Err(map_error(FilterParseError::new(format!(
                        "list-clearing '{token}' is not permitted in this filter file"
                    ))));
                }

                if let Some(kind) = enforce_kind {
                    let rule = match kind {
                        DirMergeEnforcedKind::Include => FilterRule::include(token.to_owned()),
                        DirMergeEnforcedKind::Exclude => FilterRule::exclude(token.to_owned()),
                    };
                    entries.push_rule(apply_dir_merge_rule_defaults(
                        rule,
                        options,
                        delete_excluded,
                    ));
                    continue;
                }

                // upstream: exclude.c:1772 - a word-split file ends every rule
                // at whitespace, so `exclude foo` is a bare `exclude` (an
                // unexpected end of filter rule) followed by `foo`.
                let directive = token;
                let source = origin.rule_source(&src_name, None);
                match parse_filter_directive_line(directive, source) {
                    Ok(Some(parsed)) if directive_side_conflict(&parsed, options) => {
                        return Err(map_error(side_conflict_error(directive, source)));
                    }
                    Ok(Some(ParsedFilterDirective::Rule(rule))) => {
                        entries.push_rule(apply_dir_merge_rule_defaults(
                            rule,
                            options,
                            delete_excluded,
                        ));
                    }
                    Ok(Some(ParsedFilterDirective::CvsIgnore(template))) => {
                        for rule in cvs.rules(template, true) {
                            entries.push_rule(apply_dir_merge_rule_defaults(
                                rule,
                                options,
                                delete_excluded,
                            ));
                        }
                    }
                    Ok(Some(ParsedFilterDirective::Clear)) => {
                        entries.rules.clear();
                        entries.nested_dir_merges.clear();
                        entries.clear_inherited = true;
                    }
                    Ok(Some(ParsedFilterDirective::Merge {
                        path: merge_path,
                        options: merge_options,
                    })) => {
                        // upstream: exclude.c:1558-1572 - `e` excludes the merge
                        // file's basename ahead of the rules it merges.
                        if merge_options
                            .as_ref()
                            .is_some_and(DirMergeOptions::excludes_self)
                        {
                            entries.push_rule(FilterRule::exclude(filters::merge_file_basename(
                                &merge_path.to_string_lossy(),
                            )));
                        }
                        let nested = if merge_path.is_absolute() {
                            merge_path
                        } else {
                            let parent = path.parent().unwrap_or_else(|| Path::new("."));
                            parent.join(merge_path)
                        };
                        if let Some(options_override) = merge_options {
                            let nested_entries = load_dir_merge_rules_recursive(
                                &nested,
                                &options_override,
                                delete_excluded,
                                visited,
                                MergeFileOrigin::NamedByFile,
                                cvs,
                            )?;
                            entries.extend(nested_entries);
                        } else {
                            let nested_entries = load_dir_merge_rules_recursive(
                                &nested,
                                options,
                                delete_excluded,
                                visited,
                                MergeFileOrigin::NamedByFile,
                                cvs,
                            )?;
                            entries.extend(nested_entries);
                        }
                    }
                    Ok(Some(ParsedFilterDirective::DirMerge {
                        pattern,
                        options: merge_options,
                    })) => {
                        // upstream: exclude.c:1332-1339 - register the merge
                        // filename for lookup in each subdirectory; do NOT
                        // load anything from the enclosing file's directory.
                        // upstream: exclude.c:1447-1456 - a nested dir-merge
                        // inherits the enclosing per-dir merge's SIDE flags
                        // (FILTRULES_SIDES) when it specifies none of its own,
                        // so `:s`/`.s` per-dir merges keep sender-side semantics
                        // through nesting (the delete pass must not protect a
                        // sender-side-hidden file).
                        let merge_options = inherit_dir_merge_side(merge_options, options);
                        entries.push_nested_dir_merge(NestedDirMerge {
                            pattern,
                            options: merge_options,
                        });
                    }
                    Ok(None) => {}
                    Err(error) => return Err(map_error(error)),
                }
            }
        }
        DirMergeParser::Lines {
            enforce_kind,
            allow_comments,
        } => {
            let enforce_kind = *enforce_kind;
            let allow_comments = *allow_comments;
            // upstream: exclude.c:1759-1760 - rule_src_line counts EVERY
            // physical line, so blanks and comments still advance it.
            // Records split via the single owner `filters::filter_file_records`
            // (exclude.c:1774-1793): a lone `\r` ends a record, CRLF ends
            // exactly one.
            for (index, line) in filters::filter_file_records(&contents).enumerate() {
                let line_number = index + 1;
                // upstream: exclude.c:1806. `filters::filter_file_line_is_rule`
                // is the single owner of that test - it does NOT trim, so
                // trailing whitespace stays part of the pattern
                // (exclude.c:1465, `len = strlen(s)`) and a leading-whitespace
                // or whitespace-only line is a fatal `Unknown filter rule`
                // (exclude.c:1363). This reader used to trim both ends, which
                // changed which files transferred at exit 0.
                if !filters::filter_file_line_is_rule(line, allow_comments) {
                    continue;
                }

                if line == "!" || line == "clear" {
                    if options.list_clear_allowed() {
                        entries.rules.clear();
                        entries.clear_inherited = true;
                        continue;
                    }
                    return Err(map_error(FilterParseError::new(format!(
                        "list-clearing '{line}' is not permitted in this filter file"
                    ))));
                }

                if let Some(kind) = enforce_kind {
                    let rule = match kind {
                        DirMergeEnforcedKind::Include => FilterRule::include(line.to_owned()),
                        DirMergeEnforcedKind::Exclude => FilterRule::exclude(line.to_owned()),
                    };
                    entries.push_rule(apply_dir_merge_rule_defaults(
                        rule,
                        options,
                        delete_excluded,
                    ));
                    continue;
                }

                let source = origin.rule_source(&src_name, Some(line_number));
                match parse_filter_directive_line(line, source) {
                    Ok(Some(parsed)) if directive_side_conflict(&parsed, options) => {
                        return Err(map_error(side_conflict_error(line, source)));
                    }
                    Ok(Some(ParsedFilterDirective::Rule(rule))) => {
                        entries.push_rule(apply_dir_merge_rule_defaults(
                            rule,
                            options,
                            delete_excluded,
                        ));
                    }
                    Ok(Some(ParsedFilterDirective::Merge {
                        path: merge_path,
                        options: merge_options,
                    })) => {
                        // upstream: exclude.c:1558-1572 - `e` excludes the merge
                        // file's basename ahead of the rules it merges.
                        if merge_options
                            .as_ref()
                            .is_some_and(DirMergeOptions::excludes_self)
                        {
                            entries.push_rule(FilterRule::exclude(filters::merge_file_basename(
                                &merge_path.to_string_lossy(),
                            )));
                        }
                        let nested = if merge_path.is_absolute() {
                            merge_path
                        } else {
                            let parent = path.parent().unwrap_or_else(|| Path::new("."));
                            parent.join(merge_path)
                        };
                        if let Some(options_override) = merge_options {
                            let nested_entries = load_dir_merge_rules_recursive(
                                &nested,
                                &options_override,
                                delete_excluded,
                                visited,
                                MergeFileOrigin::NamedByFile,
                                cvs,
                            )?;
                            entries.extend(nested_entries);
                        } else {
                            let nested_entries = load_dir_merge_rules_recursive(
                                &nested,
                                options,
                                delete_excluded,
                                visited,
                                MergeFileOrigin::NamedByFile,
                                cvs,
                            )?;
                            entries.extend(nested_entries);
                        }
                    }
                    Ok(Some(ParsedFilterDirective::DirMerge {
                        pattern,
                        options: merge_options,
                    })) => {
                        // upstream: exclude.c:1332-1339 - register the merge
                        // filename for lookup in each subdirectory; do NOT
                        // load anything from the enclosing file's directory.
                        // upstream: exclude.c:1447-1456 - a nested dir-merge
                        // inherits the enclosing per-dir merge's SIDE flags
                        // (FILTRULES_SIDES) when it specifies none of its own,
                        // so `:s`/`.s` per-dir merges keep sender-side semantics
                        // through nesting (the delete pass must not protect a
                        // sender-side-hidden file).
                        let merge_options = inherit_dir_merge_side(merge_options, options);
                        entries.push_nested_dir_merge(NestedDirMerge {
                            pattern,
                            options: merge_options,
                        });
                    }
                    Ok(Some(ParsedFilterDirective::CvsIgnore(template))) => {
                        for rule in cvs.rules(template, true) {
                            entries.push_rule(apply_dir_merge_rule_defaults(
                                rule,
                                options,
                                delete_excluded,
                            ));
                        }
                    }
                    Ok(Some(ParsedFilterDirective::Clear)) => {
                        entries.rules.clear();
                        entries.nested_dir_merges.clear();
                        entries.clear_inherited = true;
                    }
                    Ok(None) => {}
                    Err(error) => return Err(map_error(error)),
                }
            }
        }
    }

    visited.pop();
    Ok(entries)
}

/// Open a per-directory merge file, refusing an attacker-owned symlink.
///
/// The platform seam lives here rather than at the call site. On non-Unix
/// targets the ownership walk has no `st_uid` to trust and this degrades to a
/// plain open.
fn open_merge_file(path: &std::path::Path) -> io::Result<fs::File> {
    #[cfg(unix)]
    {
        // Confined as well as ownership-walked: a per-directory merge file is
        // named by the PEER, and its contents come back to that peer in
        // "Unknown filter rule" errors, so a trusted-owned symlink redirecting
        // the read out of the module is a disclosure. Ownership cannot catch
        // it - a non-chrooted daemon writes as root, so a planted backup
        // symlink is root-owned, which the walk trusts by design.
        //
        // upstream: `rsync-3.5.2/exclude.c:1668-1684` `parse_filter_file()`.
        fast_io::operator_open_read_confined(path)
    }
    #[cfg(not(unix))]
    {
        fs::File::open(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a merge-file pattern long enough that the composed
    /// `<scanned dir>/<pattern>` overflows the platform's path limit, while
    /// every single component stays well inside `NAME_MAX` - so what the
    /// platform refuses is the whole-path rule upstream applies, not a
    /// per-component one.
    #[cfg(unix)]
    fn over_long_pattern() -> PathBuf {
        let mut pattern = PathBuf::new();
        for _ in 0..24 {
            pattern.push("Q".repeat(200));
        }
        pattern
    }

    /// Drains the thread-local diagnostic buffer down to message strings.
    #[cfg(unix)]
    fn drained_messages() -> Vec<String> {
        logging::drain_events()
            .into_iter()
            .map(|event| match event {
                logging::DiagnosticEvent::Info { message, .. }
                | logging::DiagnosticEvent::Debug { message, .. } => message,
                logging::DiagnosticEvent::Bytes { message, .. } => {
                    String::from_utf8_lossy(&message).into_owned()
                }
            })
            .collect()
    }

    /// WHY: this is the leak upstream's `merge-file name overflows` exists to
    /// avoid. A deferred `: sub/NAME` rule is read out of a `.rsync-filter`,
    /// so echoing the name hands the peer that file's contents from a plain
    /// `-r -F` with no verbosity asked for at all.
    ///
    /// upstream: exclude.c:739-744 refuses before any open and returns NULL,
    /// which drops the rule without failing the transfer.
    #[cfg(unix)]
    #[test]
    fn an_over_long_file_sourced_merge_name_is_refused_without_echoing_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pattern = over_long_pattern();
        let candidate = resolve_dir_merge_path(dir.path(), &pattern);
        let _ = logging::drain_events();

        let present =
            dir_merge_file_present(&candidate, &pattern, filters::RuleSource::FileReadEarlier)
                .expect("an over-long name is skipped, not a transfer failure");

        assert!(!present, "there is nothing to load");
        assert_eq!(
            drained_messages(),
            vec!["merge-file name overflows: <rule from a file read earlier>".to_owned()],
        );
    }

    /// WHY: the non-vacuity companion. A blanket-silencing bug - or one that
    /// stopped emitting the diagnostic at all - would satisfy the test above.
    /// Upstream keeps an argument rule's own text because it is the operator's
    /// and hiding it only makes typos harder to fix (exclude.c:90-95).
    #[cfg(unix)]
    #[test]
    fn an_over_long_argument_merge_name_is_reported_verbatim() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pattern = over_long_pattern();
        let candidate = resolve_dir_merge_path(dir.path(), &pattern);
        let _ = logging::drain_events();

        let present = dir_merge_file_present(&candidate, &pattern, filters::RuleSource::Argument)
            .expect("an over-long name is skipped, not a transfer failure");

        assert!(!present, "there is nothing to load");
        assert_eq!(
            drained_messages(),
            vec![format!("merge-file name overflows: {}", pattern.display())],
        );
    }

    /// WHY: bounds the arm above. An absent merge file is upstream's ordinary
    /// case - every directory the scan enters is probed - so it must stay
    /// silent, or the diagnostic fires on every transfer.
    #[cfg(unix)]
    #[test]
    fn an_absent_merge_file_is_skipped_silently() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pattern = Path::new(".rsync-filter");
        let candidate = resolve_dir_merge_path(dir.path(), pattern);
        let _ = logging::drain_events();

        let present = dir_merge_file_present(&candidate, pattern, filters::RuleSource::Argument)
            .expect("an absent merge file is not an error");

        assert!(!present);
        assert!(drained_messages().is_empty(), "nothing to report");
    }

    /// WHY: the positive control. Without it every assertion above would also
    /// hold for a helper that reported `false` unconditionally.
    #[cfg(unix)]
    #[test]
    fn a_present_merge_file_is_reported_as_loadable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pattern = Path::new(".rsync-filter");
        let candidate = resolve_dir_merge_path(dir.path(), pattern);
        fs::write(&candidate, b"- secret\n").expect("write the merge file");
        let _ = logging::drain_events();

        let present = dir_merge_file_present(&candidate, pattern, filters::RuleSource::Argument)
            .expect("a readable merge file is not an error");

        assert!(present);
        assert!(drained_messages().is_empty(), "nothing to report");
    }

    #[cfg(unix)]
    #[test]
    fn resolve_dir_merge_path_relative_pattern() {
        let base = Path::new("/home/user/project");
        let pattern = Path::new(".rsync-filter");
        let result = resolve_dir_merge_path(base, pattern);
        assert_eq!(result, PathBuf::from("/home/user/project/.rsync-filter"));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_dir_merge_path_absolute_pattern_strips_root() {
        let base = Path::new("/base");
        let pattern = Path::new("/subdir/filter");
        let result = resolve_dir_merge_path(base, pattern);
        assert_eq!(result, PathBuf::from("/base/subdir/filter"));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_dir_merge_path_pattern_with_subdirectory() {
        let base = Path::new("/project");
        let pattern = Path::new("config/.filter");
        let result = resolve_dir_merge_path(base, pattern);
        assert_eq!(result, PathBuf::from("/project/config/.filter"));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_dir_merge_path_empty_pattern() {
        let base = Path::new("/home");
        let pattern = Path::new("");
        let result = resolve_dir_merge_path(base, pattern);
        assert_eq!(result, PathBuf::from("/home"));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_dir_merge_path_dot_pattern() {
        let base = Path::new("/base");
        let pattern = Path::new(".");
        let result = resolve_dir_merge_path(base, pattern);
        assert_eq!(result, PathBuf::from("/base/."));
    }

    #[test]
    fn dir_merge_entries_default_is_empty() {
        let entries = DirMergeEntries::default();
        assert!(entries.rules.is_empty());
    }

    #[test]
    fn dir_merge_entries_push_rule() {
        let mut entries = DirMergeEntries::default();
        let rule = FilterRule::exclude("*.tmp".to_owned());
        entries.push_rule(rule);
        assert_eq!(entries.rules.len(), 1);
    }

    #[test]
    fn dir_merge_entries_push_multiple_rules() {
        let mut entries = DirMergeEntries::default();
        entries.push_rule(FilterRule::exclude("*.tmp".to_owned()));
        entries.push_rule(FilterRule::include("*.rs".to_owned()));
        entries.push_rule(FilterRule::exclude("target/".to_owned()));
        assert_eq!(entries.rules.len(), 3);
    }

    #[test]
    fn dir_merge_entries_extend_appends_rules() {
        let mut entries1 = DirMergeEntries::default();
        entries1.push_rule(FilterRule::exclude("*.tmp".to_owned()));

        let mut entries2 = DirMergeEntries::default();
        entries2.push_rule(FilterRule::include("*.rs".to_owned()));

        entries1.extend(entries2);

        assert_eq!(entries1.rules.len(), 2);
    }

    #[test]
    fn dir_merge_entries_extend_empty_into_populated() {
        let mut entries = DirMergeEntries::default();
        entries.push_rule(FilterRule::exclude("*.log".to_owned()));

        let empty = DirMergeEntries::default();
        entries.extend(empty);

        assert_eq!(entries.rules.len(), 1);
    }

    #[test]
    fn dir_merge_entries_extend_populated_into_empty() {
        let mut entries = DirMergeEntries::default();

        let mut populated = DirMergeEntries::default();
        populated.push_rule(FilterRule::include("*.md".to_owned()));

        entries.extend(populated);

        assert_eq!(entries.rules.len(), 1);
    }

    #[test]
    fn dir_merge_entries_default_clear_inherited_is_false() {
        let entries = DirMergeEntries::default();
        assert!(!entries.clear_inherited);
    }

    #[test]
    fn dir_merge_entries_extend_with_clear_inherited_clears_parent() {
        let mut parent_entries = DirMergeEntries::default();
        parent_entries.push_rule(FilterRule::exclude("*.tmp".to_owned()));
        parent_entries.push_rule(FilterRule::exclude("*.bak".to_owned()));

        let mut child_entries = DirMergeEntries {
            clear_inherited: true,
            ..Default::default()
        };
        child_entries.push_rule(FilterRule::include("important.tmp".to_owned()));

        parent_entries.extend(child_entries);

        assert_eq!(parent_entries.rules.len(), 1);
        assert!(parent_entries.clear_inherited);
    }

    #[test]
    fn dir_merge_entries_extend_without_clear_preserves_parent() {
        let mut parent_entries = DirMergeEntries::default();
        parent_entries.push_rule(FilterRule::exclude("*.tmp".to_owned()));

        let mut child_entries = DirMergeEntries::default();
        child_entries.push_rule(FilterRule::include("*.rs".to_owned()));

        parent_entries.extend(child_entries);

        assert_eq!(parent_entries.rules.len(), 2);
        assert!(!parent_entries.clear_inherited);
    }

    #[test]
    fn inherit_dir_merge_side_propagates_parent_sender_flag() {
        // upstream: exclude.c:1447-1456 - a `:s` per-dir merge whose body declares
        // a bare `dir-merge .filt2` must load `.filt2` with the parent's
        // sender-side semantics, otherwise the delete pass would treat a
        // sender-hidden file as both-sides-protected and refuse to delete it.
        let parent = DirMergeOptions::default().sender_modifier();
        let nested = DirMergeOptions::default();

        let inherited = inherit_dir_merge_side(nested, &parent);

        assert_eq!(inherited.sender_side_override(), Some(true));
        assert_eq!(inherited.receiver_side_override(), Some(false));
    }

    #[test]
    fn inherit_dir_merge_side_preserves_explicit_nested_side() {
        // A nested merge that names its own side modifier keeps it; the parent's
        // flags must not override an explicit choice.
        let parent = DirMergeOptions::default().sender_modifier();
        let nested = DirMergeOptions::default().receiver_modifier();

        let inherited = inherit_dir_merge_side(nested, &parent);

        assert_eq!(inherited.sender_side_override(), Some(false));
        assert_eq!(inherited.receiver_side_override(), Some(true));
    }

    #[test]
    fn inherit_dir_merge_side_is_noop_for_unspecified_parent() {
        // A parent with no side modifier leaves a bare nested merge unspecified.
        let parent = DirMergeOptions::default();
        let nested = DirMergeOptions::default();

        let inherited = inherit_dir_merge_side(nested, &parent);

        assert_eq!(inherited.sender_side_override(), None);
        assert_eq!(inherited.receiver_side_override(), None);
    }

    /// The full truth table of upstream's `rule_src_where` split
    /// (exclude.c:1738-1754), which is the decision this type owns.
    ///
    /// It is a table rather than one case because each arm is separately
    /// load-bearing: the `Argument` rows are what tell the operator which file
    /// to fix, and the `NamedByFile` row is what keeps a peer-controlled
    /// merge-file NAME out of the diagnostic. A test covering only one arm is
    /// satisfied by collapsing both, in either direction.
    #[test]
    fn the_reported_provenance_follows_upstreams_named_by_file_split() {
        // named_by_file == 0: rule_src_file = src_name, rule_src_line = N.
        assert_eq!(
            MergeFileOrigin::Argument.rule_source("d/.rsync-filter", Some(7)),
            RuleSource::File {
                name: "d/.rsync-filter",
                line: 7,
            }
        );

        // Same arm, whitespace-split file: upstream sets rule_src_line = -1,
        // which renders the name with no line (exclude.c:1754).
        assert_eq!(
            MergeFileOrigin::Argument.rule_source("d/.rsync-filter", None),
            RuleSource::FileWordSplit {
                name: "d/.rsync-filter"
            }
        );

        // named_by_file != 0: rule_src_file = NULL, so the path is withheld
        // however the file was read.
        for line in [Some(7), None] {
            assert_eq!(
                MergeFileOrigin::NamedByFile.rule_source("d/.rsync-filter", line),
                RuleSource::FileReadEarlier
            );
        }
    }
}
