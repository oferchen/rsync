use crate::client::{DirMergeEnforcedKind, DirMergeOptions, FilterRuleSpec};
use crate::message::Message;
use filters::{CvsIgnorePattern, CvsSession, CvsTemplate, RuleSource};
use protocol::SUPPORTED_PROTOCOL_BOUNDS;

use super::sources::filter_file_read_error;

/// Appends the full `-C`/`--cvs-exclude` rule set to `destination`: the
/// per-directory `.cvsignore` dir-merge, then the global CVS ignore list. Each
/// rule is tagged with a CVS origin so the wire projection can honor upstream's
/// local-only / protocol-gated forwarding.
///
/// upstream: exclude.c:1971-1974 send_filter_list() parses `:C` before `-C`
/// after every other rule, and `-C` goes through rule_template(0), so it is a
/// plain `C` rule like any other (exclude.c:1595-1597).
///
/// # Errors
///
/// As for [`cvs_default_exclude_rules`].
pub(crate) fn append_cvs_exclude_rules(
    destination: &mut Vec<FilterRuleSpec>,
    cvs: &CvsSession,
) -> Result<(), Message> {
    let options = DirMergeOptions::default()
        .with_enforced_kind(Some(DirMergeEnforcedKind::Exclude))
        .use_whitespace()
        .allow_comments(false)
        .inherit(false)
        .cvs_mode(true);
    let mut cvs_rules = vec![FilterRuleSpec::dir_merge(".cvsignore".to_owned(), options)];
    let template = CvsTemplate::default();
    let ignore_rules = cvs_default_exclude_rules(template, cvs, RuleSource::Argument)?;
    cvs_rules.extend(ignore_rules);

    // upstream: exclude.c:1964-1989 send_filter_list() - the `-C` built-in
    // excludes and the `:C` per-directory merge stay local on a receiving client
    // and (for `:C`) only cross the wire on protocol >= 29. Tag every rule this
    // path produces so the wire projection can honor that gating; the `-C` flag
    // is independently forwarded to the peer in argv (remote::flags), which runs
    // its own get_cvs_excludes(), so transmitting these rules on a pull would be
    // both redundant and non-upstream.
    destination.extend(cvs_rules.into_iter().map(|rule| rule.with_cvs_origin(true)));
    Ok(())
}

/// Builds the CVS ignore list a `C` rule with `template` stands for, under
/// the template `cvs` was established with (see `CvsSession::established`): the built-in
/// patterns, `$HOME/.cvsignore`, and `$CVSIGNORE`, in that order. Unlike
/// [`append_cvs_exclude_rules`], this does NOT add the per-directory
/// `.cvsignore` dir-merge - that layer is contributed separately by a `:C` rule.
///
/// upstream: exclude.c:1489-1507 get_cvs_excludes(), whose list
/// `filters::cvs_ignore_list` owns. The built-in patterns are perishable at
/// protocol >= 30 (exclude.c:1498-1500); the rules are assembled at
/// argument-parse time, before negotiation, so the gate is keyed on the newest
/// protocol oc supports (SUPPORTED_PROTOCOL_BOUNDS.1, currently 33).
///
/// `source` is where the `C` rule stands.
///
/// # Errors
///
/// `$HOME/.cvsignore` opened and could not be read.
pub(crate) fn cvs_default_exclude_rules(
    template: CvsTemplate,
    cvs: &CvsSession,
    source: RuleSource<'_>,
) -> Result<Vec<FilterRuleSpec>, Message> {
    let template = cvs.established(template);
    let builtin_perishable = SUPPORTED_PROTOCOL_BOUNDS.1 >= 30;
    let list = cvs
        .ignore_list(source)
        .map_err(|stop| filter_file_read_error(&stop))?;
    Ok(list
        .iter()
        .map(|entry| cvs_rule(template, entry, builtin_perishable))
        .collect())
}

/// The rule for one pattern of the CVS ignore list under `template`.
fn cvs_rule(
    template: CvsTemplate,
    entry: &CvsIgnorePattern,
    builtin_perishable: bool,
) -> FilterRuleSpec {
    let rule = if template.include {
        FilterRuleSpec::include(entry.pattern.clone())
    } else {
        FilterRuleSpec::exclude(entry.pattern.clone())
    };
    let rule = rule
        .with_perishable(template.perishable_for(entry, builtin_perishable))
        .with_negate(template.negate);
    match template.sides() {
        Some((sender, receiver)) => rule.with_sides(sender, receiver),
        None => rule,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::FilterRuleKind;

    #[test]
    fn append_cvs_exclude_rules_marks_every_rule_cvs_origin() {
        // upstream: exclude.c:1964-1989 send_filter_list() - the `-C` built-in
        // excludes and the `:C` per-directory merge follow the CVS send gate
        // (local on a receiving client, `:C` only on protocol >= 29). Every rule
        // this path produces must carry the origin marker so build_wire_format_rules
        // can forward it to the wire projection.
        let mut rules = Vec::new();
        append_cvs_exclude_rules(&mut rules, &CvsSession::default()).expect("rules");
        assert!(!rules.is_empty());
        assert!(
            rules.iter().all(FilterRuleSpec::is_cvs_origin),
            "every -C rule must be tagged cvs_origin"
        );
        // upstream: exclude.c:1971-1974 parses `:C` before `-C`, so the
        // per-directory merge leads the list.
        assert_eq!(rules[0].kind(), FilterRuleKind::DirMerge);
        assert_eq!(rules[0].pattern(), ".cvsignore");
    }

    /// upstream: exclude.c:1971-1972 send_filter_list() parses a real `:C`, so
    /// the per-directory `.cvsignore` carries FILTRULE_CVS_IGNORE: a bare `!`
    /// in it clears the list (exclude.c:1273-1275) and the rule crosses the
    /// wire as `:C` (exclude.c:1867-1868). Without the CVS mode a push sent a
    /// plain no-prefix dir-merge and the receiver excluded a file named `!`.
    #[test]
    fn append_cvs_exclude_rules_dir_merge_is_a_cvs_merge() {
        let mut rules = Vec::new();
        append_cvs_exclude_rules(&mut rules, &CvsSession::default()).expect("rules");
        let options = rules[0]
            .dir_merge_options()
            .expect("the first -C rule is the .cvsignore dir-merge");
        assert!(options.is_cvs_mode());
    }

    /// upstream: exclude.c:1494-1507 get_cvs_excludes() reads `$HOME/.cvsignore`
    /// once per process, splits it at C `isspace` and lets a bare `!` clear the
    /// list. U+00A0 stays inside a pattern, and a later change to the file is
    /// not seen by the same session.
    #[test]
    fn home_cvsignore_is_read_once_per_session_and_split_on_c_isspace() {
        let home = test_support::create_tempdir();
        let file = home.path().join(".cvsignore");
        std::fs::write(&file, "gone ! keep\u{a0}x two").expect("write .cvsignore");
        let _home = platform::env::EnvGuard::set("HOME", home.path());
        let _cvsignore = platform::env::EnvGuard::remove("CVSIGNORE");

        let patterns = |session: &CvsSession| -> Vec<String> {
            cvs_default_exclude_rules(CvsTemplate::default(), session, RuleSource::Argument)
                .expect("rules")
                .iter()
                .map(|rule| rule.pattern().to_owned())
                .collect()
        };
        let session = CvsSession::default();
        assert_eq!(patterns(&session), ["keep\u{a0}x", "two"]);

        std::fs::write(&file, "changed").expect("rewrite .cvsignore");
        assert_eq!(patterns(&session), ["keep\u{a0}x", "two"]);
        assert!(patterns(&CvsSession::default()).contains(&"changed".to_owned()));
    }

    /// Without the patterns of a `$HOME/.cvsignore` that cannot be read, the run
    /// would copy, or delete, what they leave out. Every `C` rule of the session
    /// stands for that list, so each of them is refused, not only the first.
    ///
    /// upstream: exclude.c get_cvs_excludes() reads it with parse_filter_file(),
    /// which exits RERR_FILEIO at a read error; a missing file is passed over.
    #[cfg(unix)]
    #[test]
    fn a_home_cvsignore_that_cannot_be_read_ends_the_run() {
        let home = test_support::create_tempdir();
        let file = home.path().join(".cvsignore");
        std::fs::create_dir(&file).expect("mkdir");
        let _home = platform::env::EnvGuard::set("HOME", home.path());
        let _cvsignore = platform::env::EnvGuard::remove("CVSIGNORE");

        let session = CvsSession::default();
        for _ in 0..2 {
            let error = append_cvs_exclude_rules(&mut Vec::new(), &session).expect_err("refused");
            assert_eq!(error.code(), Some(11));
            let name = format!("failed to read filter file {}: ", file.display());
            assert!(error.text().starts_with(&name), "{}", error.text());
        }

        std::fs::remove_dir(&file).expect("rmdir");
        append_cvs_exclude_rules(&mut Vec::new(), &CvsSession::default()).expect("no file");
    }

    #[test]
    fn cvs_default_exclude_rules_are_not_cvs_origin() {
        // The `--filter` CVS rule path (FilterDirective::CvsDefaults) uses
        // cvs_default_exclude_rules() directly and does NOT forward `-C` in argv,
        // so upstream transmits those rules on the wire; they must not be tagged
        // cvs_origin (which would wrongly keep them local on a pull).
        let (template, session) = (CvsTemplate::default(), CvsSession::default());
        let rules = cvs_default_exclude_rules(template, &session, RuleSource::Argument);
        let rules = rules.expect("rules");
        assert!(!rules.is_empty());
        assert!(rules.iter().all(|r| !r.is_cvs_origin()));
    }

    /// upstream: exclude.c:1263, 1447-1456 - every CVS pattern inherits the `C`
    /// rule's include, negate and perishable flags and its side. MEASURED
    /// against rsync 3.5.1: `--filter=+C --filter='- *.o'` keeps `a.o`.
    #[test]
    fn cvs_template_reaches_every_rule() {
        let template = CvsTemplate {
            include: true,
            negate: true,
            perishable: true,
            sender_side: true,
            receiver_side: false,
        };
        let session = CvsSession::default();
        let rules = cvs_default_exclude_rules(template, &session, RuleSource::Argument);
        let rules = rules.expect("rules");
        assert!(!rules.is_empty());
        for rule in &rules {
            assert_eq!(rule.kind(), FilterRuleKind::Include);
            assert!(rule.is_negated() && rule.is_perishable());
            assert!(rule.applies_to_sender() && !rule.applies_to_receiver());
        }
    }
}
