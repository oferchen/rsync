//! Comprehensive tests for --exclude-from file parsing.
//!
//! These tests verify the behavior of reading exclude patterns from files as specified
//! via rsync's `--exclude-from=FILE` flag. The tests cover:
//!
//! 1. Reading rules from a single file
//! 2. Comment handling (# and ; prefixes)
//! 3. Blank line handling (empty lines, whitespace-only lines)
//! 4. Multiple --exclude-from files
//! 5. Error handling for missing files
//! 6. Line ending handling (LF, CRLF)
//! 7. Pattern preservation (leading whitespace, special characters)
//! 8. Reading from standard input (dash path)
//! 9. Large file handling
//!
//! Reference: rsync 3.5.1 exclude.c and rsync(1) man page FILTER RULES section

use filters::{FilterAction, FilterSet, read_rules, read_rules_recursive};
use std::fs;
use std::path::Path;
use test_support::create_tempdir;

mod reading_from_file {
    use super::*;

    /// Test: Basic file reading with simple patterns.
    /// Note: Filter files use rsync filter rule syntax (- for exclude, + for include).
    #[test]
    fn reads_simple_patterns_from_file() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- *.tmp\n- *.bak\n- *.log\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].pattern(), b"*.tmp");
        assert_eq!(rules[1].pattern(), b"*.bak");
        assert_eq!(rules[2].pattern(), b"*.log");
    }

    /// Test: File with mixed rule types (short form).
    #[test]
    fn reads_mixed_rule_types() {
        let dir = create_tempdir();
        let path = dir.path().join("filters.txt");
        fs::write(&path, "+ *.rs\n- *.tmp\nP /important\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].action(), FilterAction::Include);
        assert_eq!(rules[1].action(), FilterAction::Exclude);
        assert_eq!(rules[2].action(), FilterAction::Protect);
    }

    /// Test: File with long form rule syntax.
    #[test]
    fn reads_long_form_rules() {
        let dir = create_tempdir();
        let path = dir.path().join("filters.txt");
        fs::write(&path, "include *.txt\nexclude *.bak\nprotect /data\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].action(), FilterAction::Include);
        assert_eq!(rules[0].pattern(), b"*.txt");
        assert_eq!(rules[1].action(), FilterAction::Exclude);
        assert_eq!(rules[2].action(), FilterAction::Protect);
    }

    /// Test: File with directory patterns.
    #[test]
    fn reads_directory_patterns() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- build/\n- node_modules/\n- .git/\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        let set = FilterSet::from_rules(rules).expect("compile");

        assert!(!set.allows(Path::new("build"), true));
        assert!(!set.allows(Path::new("node_modules"), true));
        assert!(!set.allows(Path::new(".git"), true));
    }

    /// Test: File with anchored patterns.
    #[test]
    fn reads_anchored_patterns() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- /root.txt\n- /config/\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        let set = FilterSet::from_rules(rules).expect("compile");

        // Anchored patterns only match at root
        assert!(!set.allows(Path::new("root.txt"), false));
        assert!(set.allows(Path::new("dir/root.txt"), false));
    }

    /// Test: File with double-star patterns.
    #[test]
    fn reads_double_star_patterns() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- **/cache/**\n- **/*.log\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        let set = FilterSet::from_rules(rules).expect("compile");

        assert!(!set.allows(Path::new("app/cache/data"), false));
        assert!(!set.allows(Path::new("logs/debug.log"), false));
    }

    /// Test: File with character class patterns.
    #[test]
    fn reads_character_class_patterns() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- file[0-9].txt\n- *.[ch]\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        let set = FilterSet::from_rules(rules).expect("compile");

        assert!(!set.allows(Path::new("file1.txt"), false));
        assert!(!set.allows(Path::new("main.c"), false));
        assert!(!set.allows(Path::new("header.h"), false));
    }

    /// Test: Single pattern file.
    #[test]
    fn reads_single_pattern_file() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- *.tmp").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern(), b"*.tmp");
    }

    /// Test: Empty file returns no rules.
    #[test]
    fn empty_file_returns_empty_rules() {
        let dir = create_tempdir();
        let path = dir.path().join("empty.txt");
        fs::write(&path, "").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert!(rules.is_empty());
    }
}

mod comment_handling {
    use super::*;

    /// Test: Lines starting with # are comments (hash comments).
    #[test]
    fn skips_hash_comments() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(
            &path,
            "# This is a comment\n- *.tmp\n# Another comment\n- *.bak\n",
        )
        .expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].pattern(), b"*.tmp");
        assert_eq!(rules[1].pattern(), b"*.bak");
    }

    /// Test: Lines starting with ; are comments (semicolon comments).
    #[test]
    fn skips_semicolon_comments() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(
            &path,
            "; This is a comment\n- *.tmp\n; Another comment\n- *.bak\n",
        )
        .expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].pattern(), b"*.tmp");
        assert_eq!(rules[1].pattern(), b"*.bak");
    }

    /// Test: Mixed hash and semicolon comments.
    #[test]
    fn mixed_comment_styles() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(
            &path,
            "# Hash comment\n- *.tmp\n; Semicolon comment\n- *.bak\n",
        )
        .expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 2);
    }

    /// Test: A `#` comment is only recognised at the very start of the line.
    /// upstream: exclude.c:1805-1806 parse_filter_file - leading whitespace is not
    /// stripped, so `  # ...` is not a comment; it reaches parse_rule_tok and
    /// errors with "Unknown filter rule".
    #[test]
    fn comment_with_leading_whitespace_is_rejected() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "  # Comment with leading spaces\n- *.tmp\n").expect("write");

        let err = read_rules(&path).expect_err("leading whitespace before # errors");
        assert!(err.message.contains("Unknown filter rule"));
    }

    /// Test: File with only comments returns no rules.
    #[test]
    fn only_comments_returns_empty() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(
            &path,
            "# Comment 1\n; Comment 2\n# Comment 3\n; Comment 4\n",
        )
        .expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert!(rules.is_empty());
    }

    /// Test: Inline comments are NOT supported (matches upstream).
    /// Pattern `*.tmp # comment` should include the comment as part of pattern.
    #[test]
    fn inline_comments_not_supported() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- *.tmp # this is part of pattern\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 1);
        // The comment is part of the pattern - rsync doesn't support inline comments
        assert_eq!(rules[0].pattern(), b"*.tmp # this is part of pattern");
    }

    /// Test: Comment at end of file without newline.
    #[test]
    fn comment_at_end_without_newline() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- *.tmp\n# trailing comment").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern(), b"*.tmp");
    }

    /// Test: Comment character inside pattern (not at start).
    #[test]
    fn comment_char_inside_pattern() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- file#1.txt\n- file;2.txt\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].pattern(), b"file#1.txt");
        assert_eq!(rules[1].pattern(), b"file;2.txt");
    }
}

mod blank_line_handling {
    use super::*;

    /// Test: Empty lines are skipped.
    #[test]
    fn skips_empty_lines() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- *.tmp\n\n- *.bak\n\n\n- *.log\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].pattern(), b"*.tmp");
        assert_eq!(rules[1].pattern(), b"*.bak");
        assert_eq!(rules[2].pattern(), b"*.log");
    }

    /// Test: A whitespace-only line is not blank and is not skipped.
    /// upstream: exclude.c:1805-1806 - only truly-empty lines are skipped; a line of
    /// spaces reaches parse_rule_tok and errors ("Unknown filter rule").
    #[test]
    fn whitespace_only_line_is_rejected() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- *.tmp\n   \n- *.bak\n").expect("write");

        let err = read_rules(&path).expect_err("whitespace-only line errors");
        assert!(err.message.contains("Unknown filter rule"));
    }

    /// Test: A tab-only line is likewise not skipped and errors.
    #[test]
    fn tab_only_line_is_rejected() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- *.tmp\n\t\n- *.bak\n").expect("write");

        let err = read_rules(&path).expect_err("tab-only line errors");
        assert!(err.message.contains("Unknown filter rule"));
    }

    /// Test: File with blank lines at start.
    #[test]
    fn blank_lines_at_start() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "\n\n\n- *.tmp\n- *.bak\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 2);
    }

    /// Test: File with blank lines at end.
    #[test]
    fn blank_lines_at_end() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- *.tmp\n- *.bak\n\n\n\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 2);
    }

    /// Test: File with only (truly empty) blank lines produces no rules.
    /// upstream: exclude.c:1805-1806 - empty lines are skipped; whitespace-only lines
    /// would instead error, so this fixture uses only newlines.
    #[test]
    fn only_blank_lines() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "\n\n\n\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert!(rules.is_empty());
    }

    /// Test: Mixed empty lines and comments around a rule.
    #[test]
    fn mixed_blank_lines_and_comments() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "\n# Comment\n\n; Another comment\n- *.tmp\n\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern(), b"*.tmp");
    }
}

mod multiple_exclude_from_files {
    use super::*;

    /// Test: Rules from multiple files are combined.
    #[test]
    fn combines_rules_from_multiple_files() {
        let dir = create_tempdir();

        let path1 = dir.path().join("excludes1.txt");
        let path2 = dir.path().join("excludes2.txt");
        fs::write(&path1, "- *.tmp\n- *.bak\n").expect("write");
        fs::write(&path2, "- *.log\n- *.swp\n").expect("write");

        let rules1 = read_rules(&path1).expect("read rules 1");
        let rules2 = read_rules(&path2).expect("read rules 2");

        let mut all_rules = rules1;
        all_rules.extend(rules2);

        assert_eq!(all_rules.len(), 4);
        assert_eq!(all_rules[0].pattern(), b"*.tmp");
        assert_eq!(all_rules[1].pattern(), b"*.bak");
        assert_eq!(all_rules[2].pattern(), b"*.log");
        assert_eq!(all_rules[3].pattern(), b"*.swp");
    }

    /// Test: Order of files matters (first-match-wins).
    #[test]
    fn file_order_matters() {
        let dir = create_tempdir();

        let path1 = dir.path().join("includes.txt");
        let path2 = dir.path().join("excludes.txt");
        fs::write(&path1, "+ important.txt\n").expect("write");
        fs::write(&path2, "- *.txt\n").expect("write");

        let rules1 = read_rules(&path1).expect("read rules 1");
        let rules2 = read_rules(&path2).expect("read rules 2");

        let mut all_rules = rules1;
        all_rules.extend(rules2);

        let set = FilterSet::from_rules(all_rules).expect("compile");

        // important.txt matched first by include
        assert!(set.allows(Path::new("important.txt"), false));
        // other.txt matched by exclude
        assert!(!set.allows(Path::new("other.txt"), false));
    }

    /// Test: Same pattern in multiple files (duplicates allowed).
    #[test]
    fn duplicate_patterns_allowed() {
        let dir = create_tempdir();

        let path1 = dir.path().join("file1.txt");
        let path2 = dir.path().join("file2.txt");
        fs::write(&path1, "- *.tmp\n").expect("write");
        fs::write(&path2, "- *.tmp\n").expect("write");

        let rules1 = read_rules(&path1).expect("read rules 1");
        let rules2 = read_rules(&path2).expect("read rules 2");

        let mut all_rules = rules1;
        all_rules.extend(rules2);

        // Both rules are kept (duplicates not deduplicated at read time)
        assert_eq!(all_rules.len(), 2);
    }

    /// Test: Clear rule in second file.
    #[test]
    fn clear_in_second_file() {
        let dir = create_tempdir();

        let path1 = dir.path().join("file1.txt");
        let path2 = dir.path().join("file2.txt");
        fs::write(&path1, "- *.tmp\n- *.bak\n").expect("write");
        fs::write(&path2, "!\n- *.log\n").expect("write");

        let rules1 = read_rules(&path1).expect("read rules 1");
        let rules2 = read_rules(&path2).expect("read rules 2");

        let mut all_rules = rules1;
        all_rules.extend(rules2);

        let set = FilterSet::from_rules(all_rules).expect("compile");

        // Rules before clear are cleared
        assert!(set.allows(Path::new("file.tmp"), false));
        assert!(set.allows(Path::new("file.bak"), false));
        // Rule after clear is active
        assert!(!set.allows(Path::new("file.log"), false));
    }

    /// Test: Empty first file, rules in second.
    #[test]
    fn empty_first_file() {
        let dir = create_tempdir();

        let path1 = dir.path().join("empty.txt");
        let path2 = dir.path().join("excludes.txt");
        fs::write(&path1, "").expect("write");
        fs::write(&path2, "- *.tmp\n").expect("write");

        let rules1 = read_rules(&path1).expect("read rules 1");
        let rules2 = read_rules(&path2).expect("read rules 2");

        let mut all_rules = rules1;
        all_rules.extend(rules2);

        assert_eq!(all_rules.len(), 1);
        assert_eq!(all_rules[0].pattern(), b"*.tmp");
    }

    /// Test: Conflicting rules across files (include then exclude).
    #[test]
    fn conflicting_rules_across_files() {
        let dir = create_tempdir();

        // File 1: include all txt
        let path1 = dir.path().join("includes.txt");
        fs::write(&path1, "+ *.txt\n").expect("write");

        // File 2: exclude secret.txt
        let path2 = dir.path().join("excludes.txt");
        fs::write(&path2, "- secret.txt\n").expect("write");

        let rules1 = read_rules(&path1).expect("read rules 1");
        let rules2 = read_rules(&path2).expect("read rules 2");

        let mut all_rules = rules1;
        all_rules.extend(rules2);

        let set = FilterSet::from_rules(all_rules).expect("compile");

        // Include rule comes first, so all txt files are included (first-match-wins)
        assert!(set.allows(Path::new("readme.txt"), false));
        assert!(set.allows(Path::new("secret.txt"), false)); // Include wins
    }
}

mod error_handling_missing_files {
    use super::*;

    /// Test: Reading a non-existent file returns an error.
    #[test]
    fn missing_file_returns_error() {
        let result = read_rules(Path::new("/nonexistent/path/file.txt"));
        assert!(result.is_err());
    }

    /// Test: Error message includes the file path.
    #[test]
    fn error_includes_path() {
        let result = read_rules(Path::new("/nonexistent/excludes.txt"));
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.path.contains("excludes.txt"));
    }

    /// Test: Reading a directory instead of file returns error.
    #[test]
    fn directory_instead_of_file_returns_error() {
        let dir = create_tempdir();
        let result = read_rules(dir.path());
        assert!(result.is_err());
    }

    /// Test: Permission denied error (if possible to create).
    #[test]
    #[cfg(unix)]
    fn unreadable_file_returns_error() {
        use std::os::unix::fs::PermissionsExt;

        let dir = create_tempdir();
        let path = dir.path().join("unreadable.txt");
        fs::write(&path, "- *.tmp\n").expect("write");

        // Remove read permission
        let mut perms = fs::metadata(&path).expect("metadata").permissions();
        perms.set_mode(0o000);
        fs::set_permissions(&path, perms).expect("set permissions");

        let result = read_rules(&path);

        // Restore permissions for cleanup
        let mut perms = fs::metadata(&path).expect("metadata").permissions();
        perms.set_mode(0o644);
        let _ = fs::set_permissions(&path, perms);

        assert!(result.is_err());
    }
}

mod line_ending_handling {
    use super::*;

    /// Test: Unix line endings (LF).
    #[test]
    fn unix_line_endings() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- *.tmp\n- *.bak\n- *.log\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].pattern(), b"*.tmp");
        assert_eq!(rules[1].pattern(), b"*.bak");
        assert_eq!(rules[2].pattern(), b"*.log");
    }

    /// Test: Windows line endings (CRLF).
    #[test]
    fn windows_line_endings() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- *.tmp\r\n- *.bak\r\n- *.log\r\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].pattern(), b"*.tmp");
        assert_eq!(rules[1].pattern(), b"*.bak");
        assert_eq!(rules[2].pattern(), b"*.log");
    }

    /// Test: Mixed line endings (LF and CRLF).
    #[test]
    fn mixed_line_endings() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- *.tmp\n- *.bak\r\n- *.log\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].pattern(), b"*.tmp");
        assert_eq!(rules[1].pattern(), b"*.bak");
        assert_eq!(rules[2].pattern(), b"*.log");
    }

    /// Test: Old Mac line endings (CR only) - three separate rules.
    ///
    /// upstream: exclude.c:1774 - `ch == '\n' || ch == '\r'` ends the record,
    /// so a CR-only file is three rules, not one. This test previously asserted
    /// the opposite ("consistent with most Unix tools"), which is not the rule
    /// rsync implements: the single record it produced carried the `\r` and the
    /// later rules as pattern bytes and matched nothing, so every file those
    /// rules named transferred instead. MEASURED against rsync 3.5.1.
    #[test]
    fn old_mac_line_endings() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- *.tmp\r- *.bak\r- *.log\r").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].pattern(), b"*.tmp");
        assert_eq!(rules[1].pattern(), b"*.bak");
        assert_eq!(rules[2].pattern(), b"*.log");
    }

    /// Test: No trailing newline.
    #[test]
    fn no_trailing_newline() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- *.tmp\n- *.bak").expect("write"); // No newline after *.bak

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].pattern(), b"*.tmp");
        assert_eq!(rules[1].pattern(), b"*.bak");
    }

    /// Test: CRLF with no trailing newline.
    #[test]
    fn crlf_no_trailing_newline() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- *.tmp\r\n- *.bak").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].pattern(), b"*.tmp");
        assert_eq!(rules[1].pattern(), b"*.bak");
    }
}

mod pattern_preservation {
    use super::*;

    /// Test: Only one separator is consumed after the action; further leading
    /// whitespace stays in the pattern. upstream: exclude.c:1365,1444-1445,1465 -
    /// exactly one space/underscore is consumed, then the rest is taken verbatim
    /// via strlen. `-   spaced_file.txt` keeps two leading spaces.
    #[test]
    fn only_one_separator_consumed_leading_whitespace_kept() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "-   spaced_file.txt\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern(), b"  spaced_file.txt");
    }

    /// Test: Trailing whitespace in the pattern is kept verbatim.
    /// upstream: exclude.c:1465 - pattern length is strlen, so trailing spaces
    /// remain part of the pattern.
    #[test]
    fn trailing_whitespace_kept() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- pattern_with_trailing   \n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern(), b"pattern_with_trailing   ");
    }

    /// Test: Pattern case is preserved.
    #[test]
    fn preserves_pattern_case() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- README.TXT\n- Makefile\n- CamelCase\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules[0].pattern(), b"README.TXT");
        assert_eq!(rules[1].pattern(), b"Makefile");
        assert_eq!(rules[2].pattern(), b"CamelCase");
    }

    /// Test: Special glob characters are preserved.
    #[test]
    fn preserves_special_characters() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- *.[ch]\n- file[0-9]?.txt\n- **/*.log\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules[0].pattern(), b"*.[ch]");
        assert_eq!(rules[1].pattern(), b"file[0-9]?.txt");
        assert_eq!(rules[2].pattern(), b"**/*.log");
    }

    /// Test: Escaped characters are preserved.
    #[test]
    fn preserves_escaped_characters() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- file\\*.txt\n- what\\?\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules[0].pattern(), b"file\\*.txt");
        assert_eq!(rules[1].pattern(), b"what\\?");
    }

    /// Test: Unicode patterns are preserved.
    #[test]
    fn preserves_unicode_patterns() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- \u{4e2d}\u{6587}.txt\n- caf\u{e9}.doc\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules[0].pattern(), "\u{4e2d}\u{6587}.txt".as_bytes()); // Chinese characters
        assert_eq!(rules[1].pattern(), "caf\u{e9}.doc".as_bytes()); // cafe with accent
    }
}

mod merge_file_functionality {
    use super::*;

    /// Test: Merge directive includes nested file.
    #[test]
    fn merge_directive_includes_nested_file() {
        let dir = create_tempdir();

        let nested_path = dir.path().join("nested.rules");
        fs::write(&nested_path, "- *.nested\n").expect("write");

        let main_path = dir.path().join("main.rules");
        fs::write(
            &main_path,
            format!("- *.main\n. {}\n- *.after\n", nested_path.display()),
        )
        .expect("write");

        let rules = read_rules_recursive(&main_path, 10).expect("read recursive");
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].pattern(), b"*.main");
        assert_eq!(rules[1].pattern(), b"*.nested");
        assert_eq!(rules[2].pattern(), b"*.after");
    }

    /// Test: Recursive merge depth limit.
    #[test]
    fn merge_depth_limit_enforced() {
        let dir = create_tempdir();

        // Create self-referencing file
        let path = dir.path().join("loop.rules");
        fs::write(&path, format!(". {}\n", path.display())).expect("write");

        let result = read_rules_recursive(&path, 5);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.message.contains("depth"));
    }

    /// Test: Relative path merge.
    #[test]
    fn relative_path_merge() {
        let dir = create_tempdir();

        let nested_path = dir.path().join("subdir/nested.rules");
        fs::create_dir(dir.path().join("subdir")).expect("mkdir");
        fs::write(&nested_path, "- *.nested\n").expect("write");

        let main_path = dir.path().join("main.rules");
        fs::write(&main_path, ". subdir/nested.rules\n").expect("write");

        let rules = read_rules_recursive(&main_path, 10).expect("read recursive");
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern(), b"*.nested");
    }

    /// Test: Dir-merge rules are preserved (not expanded).
    #[test]
    fn dir_merge_preserved_not_expanded() {
        let dir = create_tempdir();

        let path = dir.path().join("rules.txt");
        fs::write(&path, ": .rsync-filter\n- *.tmp\n").expect("write");

        let rules = read_rules_recursive(&path, 10).expect("read recursive");
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].action(), FilterAction::DirMerge);
        assert_eq!(rules[0].pattern(), b".rsync-filter");
        assert_eq!(rules[1].action(), FilterAction::Exclude);
    }
}

mod large_file_handling {
    use super::*;

    /// Test: File with many patterns (stress test).
    #[test]
    fn many_patterns() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");

        use std::fmt::Write as _;

        // Generate 1000 patterns
        let mut content = String::new();
        for i in 0..1000 {
            writeln!(content, "- pattern_{i}.txt").expect("write to String");
        }
        fs::write(&path, &content).expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 1000);
        assert_eq!(rules[0].pattern(), b"pattern_0.txt");
        assert_eq!(rules[999].pattern(), b"pattern_999.txt");
    }

    /// Test: Long pattern (PATH_MAX-ish length).
    #[test]
    fn long_pattern() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");

        let long_name = "x".repeat(1000);
        fs::write(&path, format!("- {long_name}\n")).expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].pattern(), long_name.as_bytes());
    }

    /// Test: Many comments interspersed with patterns.
    #[test]
    fn many_comments_interspersed() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");

        use std::fmt::Write as _;

        let mut content = String::new();
        for i in 0..100 {
            writeln!(content, "# Comment {i}").expect("write to String");
            writeln!(content, "- pattern_{i}.txt").expect("write to String");
            content.push('\n'); // blank line
        }
        fs::write(&path, &content).expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 100);
    }
}

mod rule_modifiers_from_file {
    use super::*;

    /// Test: Negation modifier from file.
    #[test]
    fn negation_modifier() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "-! *.txt\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 1);
        assert!(rules[0].is_negated());
    }

    /// Test: Perishable modifier from file.
    #[test]
    fn perishable_modifier() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "-p *.tmp\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 1);
        assert!(rules[0].is_perishable());
    }

    /// Test: Sender-only modifier from file.
    #[test]
    fn sender_only_modifier() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "-s *.bak\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 1);
        assert!(rules[0].applies_to_sender());
        assert!(!rules[0].applies_to_receiver());
    }

    /// Test: Receiver-only modifier from file.
    #[test]
    fn receiver_only_modifier() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "-r *.bak\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 1);
        assert!(!rules[0].applies_to_sender());
        assert!(rules[0].applies_to_receiver());
    }

    /// Test: Combined modifiers from file.
    #[test]
    fn combined_modifiers() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "-!ps *.tmp\n").expect("write");

        let rules = read_rules(&path).expect("read rules");
        assert_eq!(rules.len(), 1);
        assert!(rules[0].is_negated());
        assert!(rules[0].is_perishable());
        assert!(rules[0].applies_to_sender());
        assert!(!rules[0].applies_to_receiver());
    }

    /// Test: the `w` word-split modifier is valid only on a merge-file rule.
    ///
    /// upstream: exclude.c:1433-1437 - `case 'w': if (!(rule->rflags &
    /// FILTRULE_MERGE_FILE)) goto invalid;`. On an ordinary exclude rule
    /// upstream reports "invalid modifier 'w'"; oc-rsync mirrors the error
    /// rather than expanding the line into per-word excludes.
    #[test]
    fn word_split_modifier_rejected_on_non_merge_rule() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "-w *.tmp *.bak *.log\n").expect("write");

        let err = read_rules(&path).unwrap_err();
        crate::assert_modifier_rejected_without_echo(&err.to_string(), "-w *.tmp *.bak *.log");
    }
}

mod parse_error_handling {
    use super::*;

    /// Test: Invalid rule returns error with line number.
    #[test]
    fn invalid_rule_error_with_line_number() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "- *.tmp\ninvalid rule\n- *.bak\n").expect("write");

        let result = read_rules(&path);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(err.line, Some(2));
    }

    /// Test: Error includes file path.
    #[test]
    fn error_includes_file_path() {
        let dir = create_tempdir();
        let path = dir.path().join("bad_rules.txt");
        fs::write(&path, "garbage").expect("write");

        let result = read_rules(&path);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.path.contains("bad_rules.txt"));
    }

    /// Test: Empty pattern after action.
    #[test]
    fn empty_pattern_error() {
        let dir = create_tempdir();
        let path = dir.path().join("excludes.txt");
        fs::write(&path, "+ \n").expect("write");

        let result = read_rules(&path);
        assert!(result.is_err());
    }
}

mod integration_tests {
    use super::*;

    /// Test: Full workflow - read file, compile set, match paths.
    #[test]
    fn full_workflow() {
        let dir = create_tempdir();
        let path = dir.path().join("filters.txt");
        fs::write(
            &path,
            "# Project filters\n\
             + src/**\n\
             + Cargo.toml\n\
             - target/\n\
             - *.tmp\n\
             - *.log\n",
        )
        .expect("write");

        let rules = read_rules(&path).expect("read rules");
        let set = FilterSet::from_rules(rules).expect("compile");

        // Source files included
        assert!(set.allows(Path::new("src/main.rs"), false));
        assert!(set.allows(Path::new("src/lib/util.rs"), false));
        assert!(set.allows(Path::new("Cargo.toml"), false));

        // Target excluded
        assert!(!set.allows(Path::new("target"), true));
        assert!(!set.allows(Path::new("target/debug/app"), false));

        // Temp files excluded
        assert!(!set.allows(Path::new("scratch.tmp"), false));
        assert!(!set.allows(Path::new("debug.log"), false));
    }

    /// Test: Complex project structure filtering.
    /// Note: rsync uses first-match-wins, so we need to order rules properly.
    #[test]
    fn complex_project_filtering() {
        let dir = create_tempdir();
        let path = dir.path().join("filters.txt");
        fs::write(
            &path,
            "# Include only production code\n\
             # Test code exclusions must come BEFORE general includes (first-match-wins)\n\
             - src/**/test/**\n\
             - lib/**/test/**\n\
             + src/**\n\
             + lib/**\n\
             + Cargo.toml\n\
             + Cargo.lock\n\
             P Cargo.lock\n\
             - *\n",
        )
        .expect("write");

        let rules = read_rules(&path).expect("read rules");
        let set = FilterSet::from_rules(rules).expect("compile");

        // Production code included
        assert!(set.allows(Path::new("src/main.rs"), false));
        assert!(set.allows(Path::new("lib/core/mod.rs"), false));

        // Test code excluded (exclusion comes first in rules)
        assert!(!set.allows(Path::new("src/module/test/unit.rs"), false));

        // Config files included
        assert!(set.allows(Path::new("Cargo.toml"), false));
        assert!(set.allows(Path::new("Cargo.lock"), false));

        // upstream: `+ Cargo.lock` matches first in check_filter()'s single
        // pass and returns include, so Cargo.lock is deletable; the following
        // `P Cargo.lock` is never reached.
        assert!(set.allows_deletion(Path::new("Cargo.lock"), false));

        // Other files excluded
        assert!(!set.allows(Path::new("README.md"), false));
    }

    /// Test: CVS-style exclusion from file.
    #[test]
    fn cvs_style_exclusion() {
        let dir = create_tempdir();
        let path = dir.path().join("cvsignore.txt");
        fs::write(
            &path,
            "# CVS-style ignores\n\
             - RCS\n\
             - SCCS\n\
             - CVS\n\
             - CVS.adm\n\
             - RCSLOG\n\
             - *.o\n\
             - *.a\n\
             - *.so\n\
             - core\n\
             - *.swp\n\
             - *~\n",
        )
        .expect("write");

        let rules = read_rules(&path).expect("read rules");
        let set = FilterSet::from_rules(rules).expect("compile");

        assert!(!set.allows(Path::new("RCS"), false));
        assert!(!set.allows(Path::new("main.o"), false));
        assert!(!set.allows(Path::new("libfoo.a"), false));
        assert!(!set.allows(Path::new("libbar.so"), false));
        assert!(!set.allows(Path::new("core"), false));
        assert!(!set.allows(Path::new("file.swp"), false));
        assert!(!set.allows(Path::new("file~"), false));

        // Normal files allowed
        assert!(set.allows(Path::new("main.c"), false));
        assert!(set.allows(Path::new("header.h"), false));
    }
}

/// Asserts a file-sourced rule was rejected for an invalid modifier without
/// echoing the rule text or naming the offending character.
///
/// upstream: exclude.c:135 renders `filter_rule_err`'s text through `rule_text`,
/// which substitutes `<rule from FILE line N>` when the rule came from a file,
/// and exclude.c:127-131 drops the `'%c' at position %d` detail for the same
/// reason - the peer chooses which file gets merged, so the text and any offset
/// into it are both peer-controlled.
///
/// MEASURED against rsync 3.5.0, the same rule reached two ways:
///   merge file -> `invalid modifier in filter rule: <rule from f.rules line 1>`
///   argument   -> `invalid modifier 'e' at position 1 in filter rule: -e *.log`
///
/// The which-character discrimination is pinned on the argument-sourced parser,
/// where upstream keeps it verbatim: see
/// `crates/cli/src/frontend/filter_rules/parsing/helpers.rs`.
fn assert_modifier_rejected_without_echo(rendered: &str, rule: &str) {
    assert!(
        rendered.contains("invalid modifier in filter rule: <rule from"),
        "expected the redacted upstream wording for `{rule}`, got: {rendered}"
    );
    assert!(
        !rendered.contains(rule),
        "must not echo the peer-chosen rule text `{rule}`, got: {rendered}"
    );
}
