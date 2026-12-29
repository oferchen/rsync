//! Comprehensive unit tests for CLI argument parsing.
//!
//! These tests verify that the argument parser correctly handles:
//! - Short options (-a, -v, -r, -z, etc.)
//! - Combined short options (-avz)
//! - Long options (--archive, --verbose)
//! - Option values (--bwlimit=100K, --port=873)
//! - Invalid arguments and error handling
//! - Path operand parsing (source, destination)

use std::ffi::{OsStr, OsString};

use super::*;
use crate::frontend::arguments::bandwidth::BandwidthArgument;
use crate::frontend::arguments::program_name::ProgramName;
use core::client::{AddressMode, DeleteMode, HumanReadableMode};

/// Helper to parse arguments with "rsync" as the program name.
fn parse_test_args<I, S>(args: I) -> Result<ParsedArgs, clap::Error>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let iter = std::iter::once("rsync".to_string())
        .chain(args.into_iter().map(|s| s.as_ref().to_string()));
    parse_args(iter)
}

mod short_options {
    use super::*;

    #[test]
    fn archive_short_flag() {
        let parsed = parse_test_args(["-a", "src/", "dst/"]).expect("parse");
        assert!(parsed.archive);
        assert!(parsed.recursive); // -a implies recursion
    }

    #[test]
    fn verbose_short_flag() {
        let parsed = parse_test_args(["-v", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.verbosity, 1);
    }

    #[test]
    fn recursive_short_flag() {
        let parsed = parse_test_args(["-r", "src/", "dst/"]).expect("parse");
        assert!(parsed.recursive);
    }

    #[test]
    fn compress_short_flag() {
        let parsed = parse_test_args(["-z", "src/", "dst/"]).expect("parse");
        assert!(parsed.compress);
    }

    #[test]
    fn dry_run_short_flag() {
        let parsed = parse_test_args(["-n", "src/", "dst/"]).expect("parse");
        assert!(parsed.dry_run);
    }

    #[test]
    fn links_short_flag() {
        let parsed = parse_test_args(["-l", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.links, Some(true));
    }

    #[test]
    fn perms_short_flag() {
        let parsed = parse_test_args(["-p", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.perms, Some(true));
    }

    #[test]
    fn times_short_flag() {
        let parsed = parse_test_args(["-t", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.times, Some(true));
    }

    #[test]
    fn owner_short_flag() {
        let parsed = parse_test_args(["-o", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.owner, Some(true));
    }

    #[test]
    fn group_short_flag() {
        let parsed = parse_test_args(["-g", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.group, Some(true));
    }

    #[test]
    fn devices_short_flag() {
        let parsed = parse_test_args(["-D", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.devices, Some(true));
        assert_eq!(parsed.specials, Some(true));
    }

    #[test]
    fn hard_links_short_flag() {
        let parsed = parse_test_args(["-H", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.hard_links, Some(1));
    }

    #[test]
    fn sparse_short_flag() {
        let parsed = parse_test_args(["-S", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.sparse, Some(true));
    }

    #[test]
    fn checksum_short_flag() {
        let parsed = parse_test_args(["-c", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.checksum, Some(true));
    }

    #[test]
    fn update_short_flag() {
        let parsed = parse_test_args(["-u", "src/", "dst/"]).expect("parse");
        assert!(parsed.update);
    }

    #[test]
    fn dirs_short_flag() {
        let parsed = parse_test_args(["-d", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.dirs, Some(true));
    }

    #[test]
    fn copy_links_short_flag() {
        let parsed = parse_test_args(["-L", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.copy_links, Some(true));
    }

    #[test]
    fn copy_dirlinks_short_flag() {
        let parsed = parse_test_args(["-k", "src/", "dst/"]).expect("parse");
        assert!(parsed.copy_dirlinks);
    }

    #[test]
    fn keep_dirlinks_short_flag() {
        let parsed = parse_test_args(["-K", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.keep_dirlinks, Some(true));
    }

    #[test]
    fn whole_file_short_flag() {
        let parsed = parse_test_args(["-W", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.whole_file, Some(true));
    }

    #[test]
    fn one_file_system_short_flag() {
        let parsed = parse_test_args(["-x", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.one_file_system, Some(1));
    }

    #[test]
    fn backup_short_flag() {
        let parsed = parse_test_args(["-b", "src/", "dst/"]).expect("parse");
        assert!(parsed.backup);
    }

    #[test]
    fn relative_short_flag() {
        let parsed = parse_test_args(["-R", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.relative, Some(true));
    }

    #[test]
    fn itemize_changes_short_flag() {
        let parsed = parse_test_args(["-i", "src/", "dst/"]).expect("parse");
        assert!(parsed.itemize_changes);
    }

    #[test]
    fn ipv4_short_flag() {
        let parsed = parse_test_args(["-4", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.address_mode, AddressMode::Ipv4);
    }

    #[test]
    fn ipv6_short_flag() {
        let parsed = parse_test_args(["-6", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.address_mode, AddressMode::Ipv6);
    }

    #[test]
    fn eight_bit_output_short_flag() {
        let parsed = parse_test_args(["-8", "src/", "dst/"]).expect("parse");
        assert!(parsed.eight_bit_output);
    }

    #[test]
    fn from0_short_flag() {
        let parsed = parse_test_args(["-0", "src/", "dst/"]).expect("parse");
        assert!(parsed.from0);
    }

    #[test]
    fn ignore_times_short_flag() {
        let parsed = parse_test_args(["-I", "src/", "dst/"]).expect("parse");
        assert!(parsed.ignore_times);
    }

    #[test]
    fn cvs_exclude_short_flag() {
        let parsed = parse_test_args(["-C", "src/", "dst/"]).expect("parse");
        assert!(parsed.cvs_exclude);
    }

    #[test]
    fn fuzzy_short_flag() {
        let parsed = parse_test_args(["-y", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.fuzzy, Some(1));
    }

    #[test]
    fn fuzzy_double_short_flag() {
        let parsed = parse_test_args(["-yy", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.fuzzy, Some(2));
    }

    #[test]
    fn prune_empty_dirs_short_flag() {
        let parsed = parse_test_args(["-m", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.prune_empty_dirs, Some(true));
    }

    #[test]
    fn omit_dir_times_short_flag() {
        let parsed = parse_test_args(["-O", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.omit_dir_times, Some(true));
    }

    #[test]
    fn omit_link_times_short_flag() {
        let parsed = parse_test_args(["-J", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.omit_link_times, Some(true));
    }

    #[test]
    fn atimes_short_flag() {
        let parsed = parse_test_args(["-U", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.atimes, Some(1));
    }

    // upstream: options.c:1957 `if (++preserve_atimes > 1)` - a doubled `-UU`
    // raises the level to 2, which server_options() forwards as `-UU`. Modelled
    // as a count so the emitted server args match a real `rsync -UU`.
    #[test]
    fn atimes_double_short_flag_is_level_two() {
        let parsed = parse_test_args(["-UU", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.atimes, Some(2));
    }

    // upstream: options.c:2311 `preserve_xattrs++` - a doubled `-XX` raises the
    // level to 2, forwarded as `-XX`.
    #[test]
    fn xattrs_double_short_flag_is_level_two() {
        let parsed = parse_test_args(["-XX", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.xattrs, Some(2));
    }

    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn crtimes_short_flag() {
        let parsed = parse_test_args(["-N", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.crtimes, Some(true));
    }

    #[test]
    fn acls_short_flag() {
        let parsed = parse_test_args(["-A", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.acls, Some(true));
    }

    #[test]
    fn xattrs_short_flag() {
        let parsed = parse_test_args(["-X", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.xattrs, Some(1));
    }

    #[test]
    fn executability_short_flag() {
        let parsed = parse_test_args(["-E", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.executability, Some(true));
    }
}

mod combined_short_options {
    use super::*;

    #[test]
    fn avz_combined() {
        let parsed = parse_test_args(["-avz", "src/", "dst/"]).expect("parse");
        assert!(parsed.archive);
        assert_eq!(parsed.verbosity, 1);
        assert!(parsed.compress);
    }

    #[test]
    fn rvz_combined() {
        let parsed = parse_test_args(["-rvz", "src/", "dst/"]).expect("parse");
        assert!(parsed.recursive);
        assert_eq!(parsed.verbosity, 1);
        assert!(parsed.compress);
    }

    #[test]
    fn vvv_triple_verbose() {
        let parsed = parse_test_args(["-vvv", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.verbosity, 3);
    }

    #[test]
    fn vvvv_quadruple_verbose() {
        let parsed = parse_test_args(["-vvvv", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.verbosity, 4);
    }

    #[test]
    fn avrz_combined() {
        let parsed = parse_test_args(["-avrz", "src/", "dst/"]).expect("parse");
        assert!(parsed.archive);
        assert_eq!(parsed.verbosity, 1);
        assert!(parsed.recursive);
        assert!(parsed.compress);
    }

    #[test]
    fn rlptgo_d_combined() {
        let parsed = parse_test_args(["-rlptgoD", "src/", "dst/"]).expect("parse");
        assert!(parsed.recursive);
        assert_eq!(parsed.links, Some(true));
        assert_eq!(parsed.perms, Some(true));
        assert_eq!(parsed.times, Some(true));
        assert_eq!(parsed.group, Some(true));
        assert_eq!(parsed.owner, Some(true));
        assert_eq!(parsed.devices, Some(true));
        assert_eq!(parsed.specials, Some(true));
    }

    #[test]
    fn avz_h_combined() {
        let parsed = parse_test_args(["-avzH", "src/", "dst/"]).expect("parse");
        assert!(parsed.archive);
        assert_eq!(parsed.verbosity, 1);
        assert!(parsed.compress);
        assert_eq!(parsed.hard_links, Some(1));
    }

    #[test]
    fn av_ps_combined() {
        let parsed = parse_test_args(["-avPS", "src/", "dst/"]).expect("parse");
        assert!(parsed.archive);
        assert_eq!(parsed.verbosity, 1);
        assert!(parsed.partial); // -P implies --partial
        assert_eq!(parsed.sparse, Some(true));
    }

    #[test]
    fn auv_combined() {
        let parsed = parse_test_args(["-auv", "src/", "dst/"]).expect("parse");
        assert!(parsed.archive);
        assert!(parsed.update);
        assert_eq!(parsed.verbosity, 1);
    }

    #[test]
    fn anv_combined_dry_run() {
        let parsed = parse_test_args(["-anv", "src/", "dst/"]).expect("parse");
        assert!(parsed.archive);
        assert!(parsed.dry_run);
        assert_eq!(parsed.verbosity, 1);
    }

    #[test]
    fn cvs_exclude_combined() {
        let parsed = parse_test_args(["-avC", "src/", "dst/"]).expect("parse");
        assert!(parsed.archive);
        assert_eq!(parsed.verbosity, 1);
        assert!(parsed.cvs_exclude);
    }

    #[test]
    fn relative_combined() {
        let parsed = parse_test_args(["-avR", "src/", "dst/"]).expect("parse");
        assert!(parsed.archive);
        assert_eq!(parsed.verbosity, 1);
        assert_eq!(parsed.relative, Some(true));
    }

    #[test]
    fn checksum_combined() {
        let parsed = parse_test_args(["-avc", "src/", "dst/"]).expect("parse");
        assert!(parsed.archive);
        assert_eq!(parsed.verbosity, 1);
        assert_eq!(parsed.checksum, Some(true));
    }

    #[test]
    fn whole_file_combined() {
        let parsed = parse_test_args(["-avW", "src/", "dst/"]).expect("parse");
        assert!(parsed.archive);
        assert_eq!(parsed.verbosity, 1);
        assert_eq!(parsed.whole_file, Some(true));
    }
}

mod long_options {
    use super::*;

    #[test]
    fn archive_long_flag() {
        let parsed = parse_test_args(["--archive", "src/", "dst/"]).expect("parse");
        assert!(parsed.archive);
    }

    #[test]
    fn verbose_long_flag() {
        let parsed = parse_test_args(["--verbose", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.verbosity, 1);
    }

    #[test]
    fn recursive_long_flag() {
        let parsed = parse_test_args(["--recursive", "src/", "dst/"]).expect("parse");
        assert!(parsed.recursive);
    }

    #[test]
    fn compress_long_flag() {
        let parsed = parse_test_args(["--compress", "src/", "dst/"]).expect("parse");
        assert!(parsed.compress);
    }

    #[test]
    fn dry_run_long_flag() {
        let parsed = parse_test_args(["--dry-run", "src/", "dst/"]).expect("parse");
        assert!(parsed.dry_run);
    }

    #[test]
    fn links_long_flag() {
        let parsed = parse_test_args(["--links", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.links, Some(true));
    }

    #[test]
    fn perms_long_flag() {
        let parsed = parse_test_args(["--perms", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.perms, Some(true));
    }

    #[test]
    fn times_long_flag() {
        let parsed = parse_test_args(["--times", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.times, Some(true));
    }

    #[test]
    fn owner_long_flag() {
        let parsed = parse_test_args(["--owner", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.owner, Some(true));
    }

    #[test]
    fn group_long_flag() {
        let parsed = parse_test_args(["--group", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.group, Some(true));
    }

    #[test]
    fn devices_long_flag() {
        let parsed = parse_test_args(["--devices", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.devices, Some(true));
    }

    #[test]
    fn specials_long_flag() {
        let parsed = parse_test_args(["--specials", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.specials, Some(true));
    }

    #[test]
    fn specials_sets_independently_from_devices() {
        let parsed = parse_test_args(["--specials", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.specials, Some(true));
        assert_eq!(parsed.devices, None);
    }

    #[test]
    fn no_specials_only_unsets_specials() {
        let parsed = parse_test_args(["-D", "--no-specials", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.specials, Some(false));
        assert_eq!(parsed.devices, Some(true));
    }

    #[test]
    fn hard_links_long_flag() {
        let parsed = parse_test_args(["--hard-links", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.hard_links, Some(1));
    }

    #[test]
    fn sparse_long_flag() {
        let parsed = parse_test_args(["--sparse", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.sparse, Some(true));
    }

    #[test]
    fn sparse_detect_default_is_unset() {
        let parsed = parse_test_args(["--sparse", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.sparse_detect, None);
    }

    #[test]
    fn sparse_detect_auto_variant() {
        let parsed = parse_test_args(["--sparse-detect=auto", "src/", "dst/"]).expect("parse");
        assert_eq!(
            parsed.sparse_detect,
            Some(engine::SparseDetectStrategy::Auto)
        );
    }

    #[test]
    fn sparse_detect_seek_variant() {
        let parsed = parse_test_args(["--sparse-detect=seek", "src/", "dst/"]).expect("parse");
        assert_eq!(
            parsed.sparse_detect,
            Some(engine::SparseDetectStrategy::Seek)
        );
    }

    #[test]
    fn sparse_detect_map_variant() {
        let parsed = parse_test_args(["--sparse-detect=map", "src/", "dst/"]).expect("parse");
        assert_eq!(
            parsed.sparse_detect,
            Some(engine::SparseDetectStrategy::Map)
        );
    }

    #[test]
    fn sparse_detect_none_variant() {
        let parsed = parse_test_args(["--sparse-detect=none", "src/", "dst/"]).expect("parse");
        assert_eq!(
            parsed.sparse_detect,
            Some(engine::SparseDetectStrategy::None)
        );
    }

    #[test]
    fn sparse_detect_is_case_insensitive() {
        let parsed = parse_test_args(["--sparse-detect=SEEK", "src/", "dst/"]).expect("parse");
        assert_eq!(
            parsed.sparse_detect,
            Some(engine::SparseDetectStrategy::Seek)
        );
    }

    #[test]
    fn checksum_long_flag() {
        let parsed = parse_test_args(["--checksum", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.checksum, Some(true));
    }

    #[test]
    fn update_long_flag() {
        let parsed = parse_test_args(["--update", "src/", "dst/"]).expect("parse");
        assert!(parsed.update);
    }

    #[test]
    fn inplace_long_flag() {
        let parsed = parse_test_args(["--inplace", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.inplace, Some(true));
    }

    #[test]
    fn append_long_flag() {
        let parsed = parse_test_args(["--append", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.append, Some(true));
    }

    #[test]
    fn append_verify_long_flag() {
        let parsed = parse_test_args(["--append-verify", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.append, Some(true));
        assert!(parsed.append_verify);
    }

    #[test]
    fn doubled_append_in_server_mode_is_append_verify() {
        // upstream: options.c:2126-2131 - OPT_APPEND increments append_mode on
        // am_server, so two --append flags select append-verify (append_mode == 2).
        // The client encodes --append-verify this way; the server must recover it.
        let parsed = parse_test_args(["--server", "--sender", "--append", "--append", ".", "src"])
            .expect("parse");
        assert_eq!(parsed.append, Some(true));
        assert!(
            parsed.append_verify,
            "doubled --append on the server must set append_verify"
        );
    }

    #[test]
    fn doubled_append_client_mode_is_not_verify() {
        // upstream: options.c:2130 - a non-server invocation caps append_mode at 1,
        // so repeated --append on the client stays plain append (trust prefix).
        let parsed = parse_test_args(["--append", "--append", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.append, Some(true));
        assert!(
            !parsed.append_verify,
            "doubled --append off-server must not imply verify"
        );
    }

    #[test]
    fn dirs_long_flag() {
        let parsed = parse_test_args(["--dirs", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.dirs, Some(true));
    }

    #[test]
    fn copy_links_long_flag() {
        let parsed = parse_test_args(["--copy-links", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.copy_links, Some(true));
    }

    #[test]
    fn copy_dirlinks_long_flag() {
        let parsed = parse_test_args(["--copy-dirlinks", "src/", "dst/"]).expect("parse");
        assert!(parsed.copy_dirlinks);
    }

    #[test]
    fn keep_dirlinks_long_flag() {
        let parsed = parse_test_args(["--keep-dirlinks", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.keep_dirlinks, Some(true));
    }

    #[test]
    fn safe_links_long_flag() {
        let parsed = parse_test_args(["--safe-links", "src/", "dst/"]).expect("parse");
        assert!(parsed.safe_links);
    }

    #[test]
    fn munge_links_long_flag() {
        let parsed = parse_test_args(["--munge-links", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.munge_links, Some(true));
    }

    /// `--insecure-links` / `--no-insecure-links` are a POPT_ARG_VAL pair
    /// (upstream options.c:730-731) defaulting to 0 (`options.c:144`), so the
    /// last occurrence wins and the default is off.
    #[test]
    fn insecure_links_is_a_last_wins_pair_defaulting_off() {
        assert!(
            !parse_test_args(["src/", "dst/"])
                .expect("parse")
                .insecure_links
        );
        assert!(
            parse_test_args(["--insecure-links", "src/", "dst/"])
                .expect("parse")
                .insecure_links
        );
        assert!(
            !parse_test_args(["--insecure-links", "--no-insecure-links", "src/", "dst/"])
                .expect("parse")
                .insecure_links
        );
        assert!(
            parse_test_args(["--no-insecure-links", "--insecure-links", "src/", "dst/"])
                .expect("parse")
                .insecure_links
        );
    }

    /// An absolute confinement root spelled for the host platform.
    ///
    /// `--confine-root` is accepted only when `Path::is_absolute()` holds - the
    /// platform-aware reading of upstream's `*confine_root != '/'` test
    /// (options.c:2867). A leading-slash path is drive-RELATIVE on Windows, not
    /// absolute, so a Unix-shaped literal makes every case below fail there for a
    /// reason that has nothing to do with what it asserts. Keeping the spelling
    /// in one place means the platform split cannot drift between cases.
    #[cfg(windows)]
    const ABSOLUTE_CONFINE_ROOT: &str = r"C:\srv\restricted";
    #[cfg(not(windows))]
    const ABSOLUTE_CONFINE_ROOT: &str = "/srv/restricted";

    /// `--confine-root=<absolute>` as a single argv token.
    fn confine_root_arg() -> String {
        format!("--confine-root={ABSOLUTE_CONFINE_ROOT}")
    }

    /// The fixture must actually satisfy the rule the cases below rely on.
    ///
    /// Every `--confine-root` case that expects ACCEPTANCE is silently
    /// meaningless if the constant is not absolute on the host: the parser would
    /// reject it for the wrong reason and the case would report a confusing
    /// absolute-path error instead of what it set out to test. That is exactly
    /// how the Unix-shaped literal failed on Windows. Asserting the property
    /// here fails one obvious test with a clear message instead of several
    /// obscure ones, on whatever platform the constant is wrong for.
    #[test]
    fn the_confine_root_fixture_is_absolute_on_this_platform() {
        assert!(
            std::path::Path::new(ABSOLUTE_CONFINE_ROOT).is_absolute(),
            "{ABSOLUTE_CONFINE_ROOT} is not absolute here, so the acceptance \
             cases below would fail for the wrong reason"
        );
    }

    /// `--confine-root=DIR` must be CONSUMED as an option rather than left as a
    /// positional operand, and its value must survive parsing verbatim.
    /// upstream: options.c:723 - POPT_ARG_STRING.
    #[test]
    fn confine_root_is_parsed_as_an_option_not_an_operand() {
        let parsed = parse_test_args([confine_root_arg().as_str(), "src/", "dst/"]).expect("parse");
        assert_eq!(
            parsed.confine_root.as_deref(),
            Some(std::path::Path::new(ABSOLUTE_CONFINE_ROOT))
        );
        assert_eq!(
            parsed.remainder.len(),
            2,
            "the root must not leak into the operands"
        );
        assert!(
            parse_test_args(["src/", "dst/"])
                .expect("parse")
                .confine_root
                .is_none()
        );
    }

    /// A relative `--confine-root` is rejected with upstream's exact wording.
    /// upstream: options.c:2867-2869.
    #[test]
    fn confine_root_must_be_absolute() {
        let err = parse_test_args(["--confine-root=restricted", "src/", "dst/"])
            .expect_err("a relative confinement root must be rejected");
        assert!(
            err.to_string()
                .contains("--confine-root must be an absolute path"),
            "unexpected message: {err}"
        );
    }

    /// The opt-out short-circuits the very walk that enforces the root, so the
    /// pair would silently mean no confinement at all. Upstream reports it
    /// instead. upstream: options.c:2871-2876.
    #[test]
    fn insecure_links_conflicts_with_confine_root() {
        let err = parse_test_args([
            "--insecure-links",
            confine_root_arg().as_str(),
            "src/",
            "dst/",
        ])
        .expect_err("the pair must be rejected");
        assert!(
            err.to_string()
                .contains("--insecure-links cannot be combined with --confine-root"),
            "unexpected message: {err}"
        );
    }

    /// Order matters: upstream checks absoluteness FIRST (options.c:2867), so a
    /// relative root plus the opt-out reports the absolute-path error, not the
    /// conflict. Without this the two rules could be applied in either order and
    /// still look correct on the single-fault cases above.
    #[test]
    fn relative_confine_root_reports_the_absolute_error_before_the_conflict() {
        let err = parse_test_args([
            "--insecure-links",
            "--confine-root=restricted",
            "src/",
            "dst/",
        ])
        .expect_err("a relative root must still be rejected");
        let text = err.to_string();
        assert!(
            text.contains("--confine-root must be an absolute path"),
            "unexpected message: {text}"
        );
        assert!(
            !text.contains("cannot be combined"),
            "the absolute-path rule must win: {text}"
        );
    }

    /// `--no-insecure-links` is the explicit restore, so it must NOT trip the
    /// conflict - only an active opt-out does. Non-vacuity companion for
    /// `insecure_links_conflicts_with_confine_root`.
    #[test]
    fn no_insecure_links_does_not_conflict_with_confine_root() {
        let parsed = parse_test_args([
            "--no-insecure-links",
            confine_root_arg().as_str(),
            "src/",
            "dst/",
        ])
        .expect("the restore form must be accepted alongside a confinement root");
        assert!(!parsed.insecure_links);
        assert_eq!(
            parsed.confine_root.as_deref(),
            Some(std::path::Path::new(ABSOLUTE_CONFINE_ROOT))
        );
    }

    #[test]
    fn whole_file_long_flag() {
        let parsed = parse_test_args(["--whole-file", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.whole_file, Some(true));
    }

    #[test]
    fn one_file_system_long_flag() {
        let parsed = parse_test_args(["--one-file-system", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.one_file_system, Some(1));
    }

    #[test]
    fn backup_long_flag() {
        let parsed = parse_test_args(["--backup", "src/", "dst/"]).expect("parse");
        assert!(parsed.backup);
    }

    #[test]
    fn relative_long_flag() {
        let parsed = parse_test_args(["--relative", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.relative, Some(true));
    }

    #[test]
    fn itemize_changes_long_flag() {
        let parsed = parse_test_args(["--itemize-changes", "src/", "dst/"]).expect("parse");
        assert!(parsed.itemize_changes);
    }

    #[test]
    fn partial_long_flag() {
        let parsed = parse_test_args(["--partial", "src/", "dst/"]).expect("parse");
        assert!(parsed.partial);
    }

    #[test]
    fn preallocate_long_flag() {
        let parsed = parse_test_args(["--preallocate", "src/", "dst/"]).expect("parse");
        assert!(parsed.preallocate);
    }

    #[test]
    fn delay_updates_long_flag() {
        let parsed = parse_test_args(["--delay-updates", "src/", "dst/"]).expect("parse");
        assert!(parsed.delay_updates);
    }

    #[test]
    fn progress_long_flag() {
        let parsed = parse_test_args(["--progress", "src/", "dst/"]).expect("parse");
        assert!(matches!(
            parsed.progress,
            crate::frontend::progress::ProgressSetting::PerFile
        ));
    }

    #[test]
    fn stats_long_flag() {
        let parsed = parse_test_args(["--stats", "src/", "dst/"]).expect("parse");
        assert!(parsed.stats);
    }

    #[test]
    fn numeric_ids_long_flag() {
        let parsed = parse_test_args(["--numeric-ids", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.numeric_ids, Some(true));
    }

    #[test]
    fn ignore_existing_long_flag() {
        let parsed = parse_test_args(["--ignore-existing", "src/", "dst/"]).expect("parse");
        assert!(parsed.ignore_existing);
    }

    #[test]
    fn existing_long_flag() {
        let parsed = parse_test_args(["--existing", "src/", "dst/"]).expect("parse");
        assert!(parsed.existing);
    }

    #[test]
    fn ignore_times_long_flag() {
        let parsed = parse_test_args(["--ignore-times", "src/", "dst/"]).expect("parse");
        assert!(parsed.ignore_times);
    }

    #[test]
    fn ignore_times_short_flag() {
        let parsed = parse_test_args(["-I", "src/", "dst/"]).expect("parse");
        assert!(parsed.ignore_times);
    }

    #[test]
    fn ignore_times_in_combined_short_flags() {
        let parsed = parse_test_args(["-avI", "src/", "dst/"]).expect("parse");
        assert!(parsed.ignore_times);
        assert!(parsed.archive);
        assert!(parsed.verbosity > 0);
    }

    #[test]
    fn size_only_long_flag() {
        let parsed = parse_test_args(["--size-only", "src/", "dst/"]).expect("parse");
        assert!(parsed.size_only);
    }

    #[test]
    fn trust_sender_long_flag() {
        let parsed = parse_test_args(["--trust-sender", "src/", "dst/"]).expect("parse");
        assert!(parsed.trust_sender);
    }

    #[test]
    fn list_only_long_flag() {
        let parsed = parse_test_args(["--list-only", "src/", "dst/"]).expect("parse");
        assert!(parsed.list_only);
        // upstream: options.c:2988-2989 - list_only does NOT set dry_run.
        assert!(!parsed.dry_run);
    }

    #[test]
    fn remove_source_files_long_flag() {
        let parsed = parse_test_args(["--remove-source-files", "src/", "dst/"]).expect("parse");
        assert!(parsed.remove_source_files);
        // The canonical spelling must not set the deprecated-alias signal.
        assert!(!parsed.remove_sent_files);
    }

    #[test]
    fn remove_sent_files_alias() {
        let parsed = parse_test_args(["--remove-sent-files", "src/", "dst/"]).expect("parse");
        assert!(parsed.remove_source_files);
        // upstream: options.c:785,3731-3734 - the deprecated spelling is tracked
        // so it can be forwarded verbatim on the wire.
        assert!(parsed.remove_sent_files);
    }

    #[test]
    fn remove_source_files_overrides_deprecated_alias() {
        // clap `overrides_with` mirrors upstream popt last-wins: the canonical
        // spelling given last clears the deprecated-alias signal.
        let parsed = parse_test_args([
            "--remove-sent-files",
            "--remove-source-files",
            "src/",
            "dst/",
        ])
        .expect("parse");
        assert!(parsed.remove_source_files);
        assert!(!parsed.remove_sent_files);
    }

    #[test]
    fn force_long_flag() {
        let parsed = parse_test_args(["--force", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.force, Some(true));
    }

    #[test]
    fn implied_dirs_long_flag() {
        let parsed = parse_test_args(["--implied-dirs", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.implied_dirs, Some(true));
    }

    #[test]
    fn mkpath_long_flag() {
        let parsed = parse_test_args(["--mkpath", "src/", "dst/"]).expect("parse");
        assert!(parsed.mkpath);
    }

    #[test]
    fn prune_empty_dirs_long_flag() {
        let parsed = parse_test_args(["--prune-empty-dirs", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.prune_empty_dirs, Some(true));
    }

    #[test]
    fn cvs_exclude_long_flag() {
        let parsed = parse_test_args(["--cvs-exclude", "src/", "dst/"]).expect("parse");
        assert!(parsed.cvs_exclude);
    }

    #[test]
    fn protect_args_long_flag() {
        let parsed = parse_test_args(["--protect-args", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.protect_args, Some(true));
    }

    #[test]
    fn no_motd_long_flag() {
        let parsed = parse_test_args(["--no-motd", "src/", "dst/"]).expect("parse");
        assert!(parsed.no_motd);
    }

    #[test]
    fn ipv4_long_flag() {
        let parsed = parse_test_args(["--ipv4", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.address_mode, AddressMode::Ipv4);
    }

    #[test]
    fn ipv6_long_flag() {
        let parsed = parse_test_args(["--ipv6", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.address_mode, AddressMode::Ipv6);
    }

    #[test]
    fn fsync_long_flag() {
        let parsed = parse_test_args(["--fsync", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.fsync, Some(true));
    }

    #[test]
    fn qsort_long_flag() {
        let parsed = parse_test_args(["--qsort", "src/", "dst/"]).expect("parse");
        assert!(parsed.qsort);
    }

    #[test]
    fn omit_link_times_long_flag() {
        let parsed = parse_test_args(["--omit-link-times", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.omit_link_times, Some(true));
    }

    #[test]
    fn from0_long_flag() {
        let parsed = parse_test_args(["--from0", "src/", "dst/"]).expect("parse");
        assert!(parsed.from0);
    }
}

mod negation_flags {
    use super::*;

    #[test]
    fn no_recursive_flag() {
        let parsed = parse_test_args(["--no-recursive", "src/", "dst/"]).expect("parse");
        assert!(!parsed.recursive);
        assert_eq!(parsed.recursive_override, Some(false));
    }

    #[test]
    fn no_perms_flag() {
        let parsed = parse_test_args(["--no-perms", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.perms, Some(false));
    }

    #[test]
    fn no_times_flag() {
        let parsed = parse_test_args(["--no-times", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.times, Some(false));
    }

    #[test]
    fn no_owner_flag() {
        let parsed = parse_test_args(["--no-owner", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.owner, Some(false));
    }

    #[test]
    fn no_group_flag() {
        let parsed = parse_test_args(["--no-group", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.group, Some(false));
    }

    #[test]
    fn no_links_flag() {
        let parsed = parse_test_args(["--no-links", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.links, Some(false));
    }
    /// upstream: options.c:724-727 - `-L` is independent of the
    /// `--links`/`--no-links` pair, so rsync accepts either order of `-lL`.
    #[test]
    fn links_with_copy_links_keeps_both() {
        for args in [["-lL"].as_slice(), &["-Ll"], &["-l", "-L"], &["-L", "-l"]] {
            let parsed = parse_test_args(args.iter().chain(&["src/", "dst/"]))
                .unwrap_or_else(|e| panic!("{args:?}: {e}"));
            assert_eq!(parsed.links, Some(true), "{args:?}");
            assert_eq!(parsed.copy_links, Some(true), "{args:?}");
        }
    }
    #[test]
    fn no_links_with_copy_links_keeps_both() {
        for args in [["-L", "--no-links"], ["--no-links", "-L"]] {
            let parsed = parse_test_args(args.iter().chain(&["src/", "dst/"]))
                .unwrap_or_else(|e| panic!("{args:?}: {e}"));
            assert_eq!(parsed.links, Some(false), "{args:?}");
            assert_eq!(parsed.copy_links, Some(true), "{args:?}");
        }
    }

    /// upstream: options.c:736-738, :1948-1949 - `-H` counts and
    /// `--no-hard-links`/`--no-H` reset it, so the last one wins.
    #[test]
    fn hard_links_pairing_is_last_wins_and_counts() {
        for (args, expected) in [
            (["-H", "--no-hard-links"].as_slice(), Some(0)),
            (&["--no-hard-links", "-H"], Some(1)),
            (&["-H", "--no-H"], Some(0)),
            (&["--no-H", "-H"], Some(1)),
            (&["-HH"], Some(2)),
            (&["-H", "-H"], Some(2)),
            (&["-HHH"], Some(2)),
            (&["-HH", "--no-H"], Some(0)),
            (&["--no-H", "-HH"], Some(2)),
        ] {
            let parsed = parse_test_args(args.iter().chain(&["src/", "dst/"]))
                .unwrap_or_else(|e| panic!("{args:?}: {e}"));
            assert_eq!(parsed.hard_links, expected, "{args:?}");
        }
    }

    /// upstream: options.c:714-720 - each POPT_ARG_VAL pair is last-wins.
    #[test]
    fn device_pairs_are_last_wins() {
        for (args, devices, specials, write_devices) in [
            (
                ["--devices", "--no-devices"].as_slice(),
                Some(false),
                None,
                None,
            ),
            (&["--no-devices", "--devices"], Some(true), None, None),
            (&["--specials", "--no-specials"], None, Some(false), None),
            (&["--no-specials", "--specials"], None, Some(true), None),
            (
                &["--write-devices", "--no-write-devices"],
                None,
                None,
                Some(false),
            ),
            (
                &["--no-write-devices", "--write-devices"],
                None,
                None,
                Some(true),
            ),
        ] {
            let parsed = parse_test_args(args.iter().chain(&["src/", "dst/"]))
                .unwrap_or_else(|e| panic!("{args:?}: {e}"));
            assert_eq!(parsed.devices, devices, "{args:?} devices");
            assert_eq!(parsed.specials, specials, "{args:?} specials");
            assert_eq!(
                parsed.write_devices, write_devices,
                "{args:?} write_devices"
            );
        }
    }

    /// upstream: options.c:767-769 (sparse_files), :894-895 (default_af_hint)
    /// and :892-893 with :2070-2073 (iconv_opt) - each pair is last-wins, and a
    /// later `--iconv` sets the charset again after `--no-iconv`.
    #[test]
    fn sparse_address_family_and_iconv_pairs_are_last_wins() {
        let parse = |args: &[&str]| {
            parse_test_args(args.iter().chain(&["src/", "dst/"]))
                .unwrap_or_else(|e| panic!("{args:?}: {e}"))
        };
        for (args, sparse) in [
            (["-S", "--no-S"].as_slice(), Some(false)),
            (&["--no-S", "-S"], Some(true)),
            (&["--sparse", "--no-sparse"], Some(false)),
            (&["--no-sparse", "--sparse"], Some(true)),
        ] {
            assert_eq!(parse(args).sparse, sparse, "{args:?}");
        }
        for (args, mode) in [
            (["-4", "-6"].as_slice(), AddressMode::Ipv6),
            (&["-6", "-4"], AddressMode::Ipv4),
            (&["--ipv4", "--ipv6"], AddressMode::Ipv6),
            (&["--ipv6", "--ipv4"], AddressMode::Ipv4),
        ] {
            assert_eq!(parse(args).address_mode, mode, "{args:?}");
        }
        for (args, iconv, no_iconv) in [
            (["--iconv=a,b", "--no-iconv"].as_slice(), None, true),
            (&["--no-iconv", "--iconv=a,b"], Some("a,b"), false),
            (&["--iconv=x,y", "--iconv=a,b"], Some("a,b"), false),
        ] {
            let parsed = parse(args);
            assert_eq!(parsed.iconv.as_deref(), iconv.map(OsStr::new), "{args:?}");
            assert_eq!(parsed.no_iconv, no_iconv, "{args:?}");
        }
    }

    /// upstream: options.c:1932-1941 - `-a` and `-D` set devices and specials
    /// together and `--no-D` clears both, each at its own position, so they
    /// combine with `--devices`/`--specials` in command-line order.
    #[test]
    fn grouped_device_flags_apply_in_order() {
        for (args, devices, specials) in [
            (["-D", "--no-devices"].as_slice(), Some(false), Some(true)),
            (&["--no-devices", "-D"], Some(true), Some(true)),
            (&["--no-D", "--specials"], Some(false), Some(true)),
            (&["--specials", "--no-D"], Some(false), Some(false)),
            (&["-a", "--no-D"], Some(false), Some(false)),
            (&["--no-D", "-a"], None, None),
            (&["-a", "--no-specials"], None, Some(false)),
            (&["--no-specials", "-a"], None, None),
        ] {
            let parsed = parse_test_args(args.iter().chain(&["src/", "dst/"]))
                .unwrap_or_else(|e| panic!("{args:?}: {e}"));
            assert_eq!(parsed.devices, devices, "{args:?} devices");
            assert_eq!(parsed.specials, specials, "{args:?} specials");
        }
    }

    #[test]
    fn no_devices_flag() {
        let parsed = parse_test_args(["--no-devices", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.devices, Some(false));
    }

    #[test]
    fn no_specials_flag() {
        let parsed = parse_test_args(["--no-specials", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.specials, Some(false));
    }

    #[test]
    fn no_hard_links_flag() {
        let parsed = parse_test_args(["--no-hard-links", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.hard_links, Some(0));
    }

    #[test]
    fn no_sparse_flag() {
        let parsed = parse_test_args(["--no-sparse", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.sparse, Some(false));
    }

    #[test]
    fn no_checksum_flag() {
        let parsed = parse_test_args(["--no-checksum", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.checksum, Some(false));
    }

    #[test]
    fn no_compress_flag() {
        let parsed = parse_test_args(["--no-compress", "src/", "dst/"]).expect("parse");
        assert!(!parsed.compress);
        assert!(parsed.no_compress);
    }

    #[test]
    fn no_verbose_flag() {
        let parsed = parse_test_args(["-v", "--no-verbose", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.verbosity, 0);
    }

    #[test]
    fn no_progress_flag() {
        let parsed = parse_test_args(["--no-progress", "src/", "dst/"]).expect("parse");
        assert!(matches!(
            parsed.progress,
            crate::frontend::progress::ProgressSetting::Disabled
        ));
    }

    #[test]
    fn no_partial_flag() {
        let parsed = parse_test_args(["--partial", "--no-partial", "src/", "dst/"]).expect("parse");
        assert!(!parsed.partial);
    }

    #[test]
    fn no_inplace_flag() {
        let parsed = parse_test_args(["--no-inplace", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.inplace, Some(false));
    }

    #[test]
    fn no_whole_file_flag() {
        let parsed = parse_test_args(["--no-whole-file", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.whole_file, Some(false));
    }

    #[test]
    fn no_one_file_system_flag() {
        let parsed = parse_test_args(["--no-one-file-system", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.one_file_system, Some(0));
    }

    #[test]
    fn no_relative_flag() {
        let parsed = parse_test_args(["--no-relative", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.relative, Some(false));
    }

    #[test]
    fn no_implied_dirs_flag() {
        let parsed = parse_test_args(["--no-implied-dirs", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.implied_dirs, Some(false));
    }

    #[test]
    fn no_mkpath_flag() {
        let parsed = parse_test_args(["--no-mkpath", "src/", "dst/"]).expect("parse");
        assert!(!parsed.mkpath);
    }

    #[test]
    fn no_protect_args_flag() {
        let parsed = parse_test_args(["--no-protect-args", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.protect_args, Some(false));
    }

    #[test]
    fn no_force_flag() {
        let parsed = parse_test_args(["--no-force", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.force, Some(false));
    }

    #[test]
    fn no_fuzzy_flag() {
        let parsed = parse_test_args(["--no-fuzzy", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.fuzzy, Some(0));
    }

    #[test]
    fn no_itemize_changes_flag() {
        let parsed = parse_test_args(["--no-itemize-changes", "src/", "dst/"]).expect("parse");
        assert!(!parsed.itemize_changes);
    }

    #[test]
    fn lsm_status_flag_parses_and_dispatches() {
        // --lsm-status is a top-level diagnostic flag with no value;
        // the parser surfaces it as a bool the preflight dispatcher
        // reads to decide whether to print the diagnostic and exit.
        let parsed = parse_test_args(["--lsm-status"]).expect("parse");
        assert!(
            parsed.show_lsm_status,
            "--lsm-status must set ParsedArgs::show_lsm_status"
        );
        assert!(
            !parsed.show_io_uring_status,
            "unrelated --io-uring-status flag must stay false"
        );
    }

    #[test]
    fn lsm_status_default_false_without_flag() {
        let parsed = parse_test_args(["src/", "dst/"]).expect("parse");
        assert!(
            !parsed.show_lsm_status,
            "show_lsm_status must default to false when --lsm-status is absent"
        );
    }
}

mod option_values {
    use super::*;

    #[test]
    fn bwlimit_with_equals() {
        let parsed = parse_test_args(["--bwlimit=100K", "src/", "dst/"]).expect("parse");
        assert!(matches!(parsed.bwlimit, Some(BandwidthArgument::Limit(_))));
    }

    #[test]
    fn bwlimit_with_space() {
        let parsed = parse_test_args(["--bwlimit", "100K", "src/", "dst/"]).expect("parse");
        assert!(matches!(parsed.bwlimit, Some(BandwidthArgument::Limit(_))));
    }

    #[test]
    fn no_bwlimit_flag() {
        let parsed = parse_test_args(["--no-bwlimit", "src/", "dst/"]).expect("parse");
        assert!(matches!(parsed.bwlimit, Some(BandwidthArgument::Disabled)));
    }

    #[test]
    fn port_with_equals() {
        let parsed = parse_test_args(["--port=873", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.daemon_port, Some(873));
    }

    #[test]
    fn port_with_space() {
        let parsed = parse_test_args(["--port", "8873", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.daemon_port, Some(8873));
    }

    #[test]
    fn port_max_value() {
        let parsed = parse_test_args(["--port=65535", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.daemon_port, Some(65535));
    }

    #[test]
    fn port_min_value() {
        let parsed = parse_test_args(["--port=1", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.daemon_port, Some(1));
    }

    #[test]
    fn rsh_with_equals() {
        let parsed = parse_test_args(["--rsh=ssh -p 22", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.remote_shell, Some(OsString::from("ssh -p 22")));
    }

    #[test]
    fn rsh_short_with_space() {
        let parsed = parse_test_args(["-e", "ssh -p 22", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.remote_shell, Some(OsString::from("ssh -p 22")));
    }

    #[test]
    fn rsync_path_with_equals() {
        let parsed =
            parse_test_args(["--rsync-path=/usr/local/bin/rsync", "src/", "dst/"]).expect("parse");
        assert_eq!(
            parsed.rsync_path,
            Some(OsString::from("/usr/local/bin/rsync"))
        );
    }

    #[test]
    fn rsync_path_equals_after_operands() {
        // Upstream popt accepts options in any position; a value option written
        // after the source and destination paths must parse identically.
        let parsed =
            parse_test_args(["src/", "dst/", "--rsync-path=/usr/local/bin/rsync"]).expect("parse");
        assert_eq!(
            parsed.rsync_path,
            Some(OsString::from("/usr/local/bin/rsync"))
        );
    }

    #[test]
    fn rsync_path_space_after_operands() {
        let parsed = parse_test_args(["src/", "dst/", "--rsync-path", "/usr/local/bin/rsync"])
            .expect("parse");
        assert_eq!(
            parsed.rsync_path,
            Some(OsString::from("/usr/local/bin/rsync"))
        );
    }

    #[test]
    fn out_format_equals_after_operands() {
        // Audit a second value-taking long option to confirm the fix is central,
        // not specific to `--rsync-path`.
        let parsed = parse_test_args(["src/", "dst/", "--out-format=%n"]).expect("parse");
        assert_eq!(parsed.out_format, Some(OsString::from("%n")));
    }

    #[test]
    fn backup_dir_with_equals() {
        let parsed = parse_test_args(["--backup-dir=/tmp/backup", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.backup_dir, Some(OsString::from("/tmp/backup")));
        assert!(parsed.backup); // backup_dir implies backup
    }

    #[test]
    fn suffix_with_equals() {
        let parsed = parse_test_args(["--suffix=.bak", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.backup_suffix, Some(OsString::from(".bak")));
        // upstream: options.c:2927-2929 - a bare --suffix does not enable backups.
        assert!(!parsed.backup);
    }

    #[test]
    fn exclude_with_equals() {
        let parsed = parse_test_args(["--exclude=*.tmp", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.excludes, vec![OsString::from("*.tmp")]);
    }

    #[test]
    fn multiple_excludes() {
        let parsed = parse_test_args([
            "--exclude=*.tmp",
            "--exclude=*.log",
            "--exclude=.git",
            "src/",
            "dst/",
        ])
        .expect("parse");
        assert_eq!(
            parsed.excludes,
            vec![
                OsString::from("*.tmp"),
                OsString::from("*.log"),
                OsString::from(".git")
            ]
        );
    }

    #[test]
    fn include_with_equals() {
        let parsed = parse_test_args(["--include=*.rs", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.includes, vec![OsString::from("*.rs")]);
    }

    #[test]
    fn multiple_includes() {
        let parsed =
            parse_test_args(["--include=*.rs", "--include=*.toml", "src/", "dst/"]).expect("parse");
        assert_eq!(
            parsed.includes,
            vec![OsString::from("*.rs"), OsString::from("*.toml")]
        );
    }

    #[test]
    fn filter_with_equals() {
        let parsed = parse_test_args(["--filter=- *.tmp", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.filters, vec![OsString::from("- *.tmp")]);
    }

    #[test]
    fn exclude_from_with_equals() {
        let parsed = parse_test_args(["--exclude-from=/path/to/exclude.txt", "src/", "dst/"])
            .expect("parse");
        assert_eq!(
            parsed.exclude_from,
            vec![OsString::from("/path/to/exclude.txt")]
        );
    }

    #[test]
    fn include_from_with_equals() {
        let parsed = parse_test_args(["--include-from=/path/to/include.txt", "src/", "dst/"])
            .expect("parse");
        assert_eq!(
            parsed.include_from,
            vec![OsString::from("/path/to/include.txt")]
        );
    }

    #[test]
    fn files_from_with_equals() {
        let parsed =
            parse_test_args(["--files-from=/path/to/files.txt", "src/", "dst/"]).expect("parse");
        assert_eq!(
            parsed.files_from,
            vec![OsString::from("/path/to/files.txt")]
        );
    }

    #[test]
    fn temp_dir_with_equals() {
        let parsed =
            parse_test_args(["--temp-dir=/tmp/rsync-temp", "src/", "dst/"]).expect("parse");
        assert_eq!(
            parsed.temp_dir,
            Some(std::path::PathBuf::from("/tmp/rsync-temp"))
        );
    }

    #[test]
    fn partial_dir_with_equals() {
        let parsed =
            parse_test_args(["--partial-dir=/tmp/partial", "src/", "dst/"]).expect("parse");
        assert_eq!(
            parsed.partial_dir,
            Some(std::path::PathBuf::from("/tmp/partial"))
        );
        assert!(parsed.partial); // partial_dir implies partial
    }

    #[test]
    fn compress_level_with_equals() {
        let parsed = parse_test_args(["--compress-level=9", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.compress_level, Some(OsString::from("9")));
    }

    #[test]
    fn max_size_with_equals() {
        let parsed = parse_test_args(["--max-size=100M", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.max_size, Some(OsString::from("100M")));
    }

    #[test]
    fn min_size_with_equals() {
        let parsed = parse_test_args(["--min-size=1K", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.min_size, Some(OsString::from("1K")));
    }

    #[test]
    fn max_delete_with_equals() {
        let parsed = parse_test_args(["-r", "--max-delete=100", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.max_delete, Some(OsString::from("100")));
        // upstream: options.c:2759-2762 - --max-delete never enables deletion.
        assert!(!parsed.delete_mode.is_enabled());
    }

    #[test]
    fn block_size_with_equals() {
        let parsed = parse_test_args(["--block-size=8192", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.block_size, Some(OsString::from("8192")));
    }

    #[test]
    fn block_size_short_b_forms_match_long() {
        // upstream: options.c:807 {"block-size", 'B', ...}. -B/-B<v>/-B=<v> and
        // --block-size all yield the same value (popt/clap strip the '=').
        let expected = Some(OsString::from("4096"));
        for args in [
            vec!["-B", "4096", "src/", "dst/"],
            vec!["-B4096", "src/", "dst/"],
            vec!["-B=4096", "src/", "dst/"],
            vec!["--block-size", "4096", "src/", "dst/"],
        ] {
            let parsed =
                parse_test_args(args.clone()).unwrap_or_else(|_| panic!("{args:?} should parse"));
            assert_eq!(parsed.block_size, expected, "{args:?}");
        }
    }

    #[test]
    fn temp_dir_short_t_forms_match_long() {
        // upstream: options.c:891 {"temp-dir", 'T', ...}. -T/-T<v>/-T=<v> and
        // --temp-dir all yield the same DIR (the leading '=' is stripped).
        let expected = Some(std::path::PathBuf::from("/tmp/rsync-temp"));
        for args in [
            vec!["-T", "/tmp/rsync-temp", "src/", "dst/"],
            vec!["-T/tmp/rsync-temp", "src/", "dst/"],
            vec!["-T=/tmp/rsync-temp", "src/", "dst/"],
            vec!["--temp-dir=/tmp/rsync-temp", "src/", "dst/"],
        ] {
            let parsed =
                parse_test_args(args.clone()).unwrap_or_else(|_| panic!("{args:?} should parse"));
            assert_eq!(parsed.temp_dir, expected, "{args:?}");
        }
    }

    #[test]
    fn io_uring_depth_accepts_power_of_two() {
        let parsed = parse_test_args(["--io-uring-depth=256", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.io_uring_depth, Some(256));
    }

    #[test]
    fn io_uring_depth_default_is_none() {
        let parsed = parse_test_args(["src/", "dst/"]).expect("parse");
        assert_eq!(parsed.io_uring_depth, None);
    }

    #[test]
    fn io_uring_depth_rejects_zero() {
        let err = parse_test_args(["--io-uring-depth=0", "src/", "dst/"])
            .expect_err("zero depth must be rejected");
        assert!(err.to_string().contains("--io-uring-depth"));
    }

    #[test]
    fn io_uring_depth_rejects_non_power_of_two() {
        let err = parse_test_args(["--io-uring-depth=100", "src/", "dst/"])
            .expect_err("non-power-of-two depth must be rejected");
        assert!(err.to_string().contains("--io-uring-depth"));
    }

    #[test]
    fn io_uring_depth_rejects_too_large() {
        let err = parse_test_args(["--io-uring-depth=65536", "src/", "dst/"])
            .expect_err("depth > 32768 must be rejected");
        assert!(err.to_string().contains("--io-uring-depth"));
    }

    /// The `--no-io-uring-sqpoll` flag must parse to the dedicated
    /// `IoUringPolicy::SqpollOff` variant and leave io_uring active. This
    /// is the explicit opt-out for rootless containers and Kubernetes pods
    /// that cannot grant `CAP_SYS_NICE`; the test pins the parse mapping
    /// so future refactors cannot silently fold it into `Auto` or
    /// `Disabled`.
    #[test]
    fn no_io_uring_sqpoll_parses_to_sqpoll_off_variant() {
        let parsed = parse_test_args(["--no-io-uring-sqpoll", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.io_uring_policy, fast_io::IoUringPolicy::SqpollOff);
        assert!(
            parsed.io_uring_policy.is_io_uring_active(),
            "SqpollOff must keep io_uring active for file and socket I/O"
        );
        assert!(
            parsed.io_uring_policy.forbids_sqpoll(),
            "SqpollOff must mark SQPOLL as forbidden so ring builders honour the gate"
        );
    }

    /// `--no-io-uring-sqpoll` must take precedence over a preceding
    /// `--no-io-uring` (the last io_uring policy flag wins, mirroring how
    /// `--io-uring`/`--no-io-uring` already override each other). This
    /// matters for operators who set `--no-io-uring` in shared wrapper
    /// scripts and want to selectively re-enable io_uring (minus SQPOLL)
    /// on a single invocation without rewriting the wrapper.
    #[test]
    fn no_io_uring_sqpoll_overrides_no_io_uring() {
        let parsed = parse_test_args(["--no-io-uring", "--no-io-uring-sqpoll", "src/", "dst/"])
            .expect("parse");
        assert_eq!(parsed.io_uring_policy, fast_io::IoUringPolicy::SqpollOff);
    }

    /// The default policy is `Auto`. Pin it so removing the new variant or
    /// reordering the parser branches cannot accidentally make `SqpollOff`
    /// the default.
    #[test]
    fn io_uring_policy_defaults_to_auto() {
        let parsed = parse_test_args(["src/", "dst/"]).expect("parse");
        assert_eq!(parsed.io_uring_policy, fast_io::IoUringPolicy::Auto);
    }

    #[test]
    fn modify_window_with_equals() {
        let parsed = parse_test_args(["--modify-window=2", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.modify_window, Some(OsString::from("2")));
    }

    #[test]
    fn timeout_with_equals() {
        let parsed = parse_test_args(["--timeout=30", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.timeout, Some(OsString::from("30")));
    }

    #[test]
    fn contimeout_with_equals() {
        let parsed = parse_test_args(["--contimeout=10", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.contimeout, Some(OsString::from("10")));
    }

    #[test]
    fn chown_with_equals() {
        let parsed = parse_test_args(["--chown=user:group", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.chown, Some(OsString::from("user:group")));
    }

    #[test]
    fn chmod_with_equals() {
        let parsed = parse_test_args(["--chmod=u+w,go-rwx", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.chmod, vec![OsString::from("u+w,go-rwx")]);
    }

    #[test]
    fn multiple_chmod() {
        let parsed =
            parse_test_args(["--chmod=u+w", "--chmod=go-rwx", "src/", "dst/"]).expect("parse");
        assert_eq!(
            parsed.chmod,
            vec![OsString::from("u+w"), OsString::from("go-rwx")]
        );
    }

    #[test]
    fn link_dest_with_equals() {
        let parsed = parse_test_args(["--link-dest=/backup/prev", "src/", "dst/"]).expect("parse");
        assert_eq!(
            parsed.link_destinations,
            vec![OsString::from("/backup/prev")]
        );
    }

    #[test]
    fn multiple_link_dest() {
        let parsed = parse_test_args([
            "--link-dest=/backup/prev1",
            "--link-dest=/backup/prev2",
            "src/",
            "dst/",
        ])
        .expect("parse");
        assert_eq!(
            parsed.link_destinations,
            vec![
                OsString::from("/backup/prev1"),
                OsString::from("/backup/prev2")
            ]
        );
    }

    #[test]
    fn compare_dest_with_equals() {
        let parsed =
            parse_test_args(["--compare-dest=/backup/prev", "src/", "dst/"]).expect("parse");
        assert_eq!(
            parsed.compare_destinations,
            vec![OsString::from("/backup/prev")]
        );
    }

    #[test]
    fn copy_dest_with_equals() {
        let parsed = parse_test_args(["--copy-dest=/backup/prev", "src/", "dst/"]).expect("parse");
        assert_eq!(
            parsed.copy_destinations,
            vec![OsString::from("/backup/prev")]
        );
    }

    #[test]
    fn human_readable_double_short_is_combined() {
        // -hh increments to level 3 (base-1024 units). upstream: options.c:1945.
        let parsed = parse_test_args(["-hh", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.human_readable, Some(HumanReadableMode::BinaryUnits));
    }

    #[test]
    fn log_file_with_equals() {
        let parsed =
            parse_test_args(["--log-file=/var/log/rsync.log", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.log_file, Some(OsString::from("/var/log/rsync.log")));
    }

    #[test]
    fn log_file_format_with_equals() {
        let parsed = parse_test_args(["--log-file-format=%t %n", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.log_file_format, Some(OsString::from("%t %n")));
    }

    #[test]
    fn out_format_with_equals() {
        let parsed = parse_test_args(["--out-format=%n%L", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.out_format, Some(OsString::from("%n%L")));
    }

    #[test]
    fn iconv_with_equals() {
        let parsed = parse_test_args(["--iconv=utf-8,latin1", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.iconv, Some(OsString::from("utf-8,latin1")));
    }

    #[test]
    fn address_with_equals() {
        let parsed = parse_test_args(["--address=192.168.1.1", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.bind_address, Some(OsString::from("192.168.1.1")));
    }

    #[test]
    fn sockopts_with_equals() {
        let parsed =
            parse_test_args(["--sockopts=SO_SNDBUF=65536", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.sockopts, Some(OsString::from("SO_SNDBUF=65536")));
    }

    #[test]
    fn tcp_fastopen_defaults_to_auto() {
        let parsed = parse_test_args(["src/", "dst/"]).expect("parse");
        assert_eq!(parsed.tcp_fastopen, core::client::TcpFastOpenMode::Auto);
    }

    #[test]
    fn tcp_fastopen_accepts_on_off_auto() {
        for (value, expected) in [
            ("auto", core::client::TcpFastOpenMode::Auto),
            ("on", core::client::TcpFastOpenMode::On),
            ("off", core::client::TcpFastOpenMode::Off),
        ] {
            let parsed = parse_test_args(["--tcp-fastopen", value, "src/", "dst/"]).expect("parse");
            assert_eq!(parsed.tcp_fastopen, expected, "value={value}");
        }
    }

    #[test]
    fn tcp_fastopen_with_equals_syntax() {
        let parsed = parse_test_args(["--tcp-fastopen=on", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.tcp_fastopen, core::client::TcpFastOpenMode::On);
    }

    #[test]
    fn tcp_fastopen_rejects_unknown_value() {
        let error = parse_test_args(["--tcp-fastopen=maybe", "src/", "dst/"])
            .expect_err("parse should fail");
        let rendered = error.to_string();
        assert!(
            rendered.contains("--tcp-fastopen"),
            "error should mention flag, got: {rendered}"
        );
    }

    #[test]
    fn remote_option_with_equals() {
        let parsed =
            parse_test_args(["--remote-option=--bwlimit=100", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.remote_options, vec![OsString::from("--bwlimit=100")]);
    }

    // upstream: options.c `case 'M'` rejects a value that does not start with a
    // dash, with this exact wording, during argument parsing. The tests below
    // pin both halves of "during parsing": that the value is refused at all,
    // and that it is refused for a remote target too - where the refusal has to
    // beat the transport, or the user sees a connection error instead of the
    // real cause.
    #[test]
    fn remote_option_without_leading_dash_is_rejected() {
        let error =
            parse_test_args(["-M", "nodash", "src/", "dst/"]).expect_err("parse should fail");
        let rendered = error.to_string();
        assert!(
            rendered.contains("Remote option must start with a dash: nodash"),
            "error should carry upstream's wording, got: {rendered}"
        );
    }

    #[test]
    fn remote_option_without_leading_dash_is_rejected_for_a_remote_target() {
        let error = parse_test_args(["-M", "nodash", "src/", "host::module/"])
            .expect_err("parse should fail before any transport is chosen");
        let rendered = error.to_string();
        assert!(
            rendered.contains("Remote option must start with a dash: nodash"),
            "error should carry upstream's wording, got: {rendered}"
        );
    }

    #[test]
    fn empty_remote_option_is_rejected() {
        let error = parse_test_args(["-M", "", "src/", "dst/"]).expect_err("parse should fail");
        let rendered = error.to_string();
        assert!(
            rendered.contains("Remote option must start with a dash:"),
            "an empty value has no leading dash either, got: {rendered}"
        );
    }

    // Non-vacuity companion: without this, the two tests above would still pass
    // if the dash check rejected every `-M` value.
    #[test]
    fn remote_option_with_a_leading_dash_is_accepted_for_a_remote_target() {
        let parsed = parse_test_args(["-M", "--fake-super", "src/", "host::module/"])
            .expect("a dashed remote option must parse");
        assert_eq!(parsed.remote_options, vec![OsString::from("--fake-super")]);
    }

    #[test]
    fn multiple_remote_options() {
        let parsed = parse_test_args(["-M", "--bwlimit=100", "-M", "--compress", "src/", "dst/"])
            .expect("parse");
        assert_eq!(
            parsed.remote_options,
            vec![
                OsString::from("--bwlimit=100"),
                OsString::from("--compress")
            ]
        );
    }

    #[test]
    fn info_option() {
        let parsed = parse_test_args(["--info=progress2", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.info, vec![OsString::from("progress2")]);
    }

    #[test]
    fn debug_option() {
        let parsed = parse_test_args(["--debug=all", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.debug, vec![OsString::from("all")]);
    }

    #[test]
    fn protocol_with_equals() {
        let parsed = parse_test_args(["--protocol=31", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.protocol, Some(OsString::from("31")));
    }

    #[test]
    fn password_file_with_equals() {
        let parsed =
            parse_test_args(["--password-file=/path/to/pass.txt", "src/", "dst/"]).expect("parse");
        assert_eq!(
            parsed.password_file,
            Some(OsString::from("/path/to/pass.txt"))
        );
    }

    #[test]
    fn outbuf_with_equals() {
        let parsed = parse_test_args(["--outbuf=line", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.outbuf, Some(OsString::from("line")));
    }

    #[test]
    fn max_alloc_with_equals() {
        let parsed = parse_test_args(["--max-alloc=1G", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.max_alloc, Some(OsString::from("1G")));
    }

    #[test]
    fn max_alloc_with_space_separator() {
        let parsed = parse_test_args(["--max-alloc", "256M", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.max_alloc, Some(OsString::from("256M")));
    }

    #[test]
    fn max_alloc_with_bytes_value() {
        let parsed = parse_test_args(["--max-alloc=1048576", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.max_alloc, Some(OsString::from("1048576")));
    }

    #[test]
    fn max_alloc_with_kilobytes() {
        let parsed = parse_test_args(["--max-alloc=512K", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.max_alloc, Some(OsString::from("512K")));
    }

    #[test]
    fn max_alloc_with_megabytes() {
        let parsed = parse_test_args(["--max-alloc=128M", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.max_alloc, Some(OsString::from("128M")));
    }

    #[test]
    fn max_alloc_with_terabytes() {
        let parsed = parse_test_args(["--max-alloc=1T", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.max_alloc, Some(OsString::from("1T")));
    }

    #[test]
    fn max_alloc_default_is_none() {
        let parsed = parse_test_args(["src/", "dst/"]).expect("parse");
        assert!(parsed.max_alloc.is_none());
    }

    #[test]
    fn write_batch_with_equals() {
        let parsed = parse_test_args(["--write-batch=/tmp/batch", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.write_batch, Some(OsString::from("/tmp/batch")));
    }

    #[test]
    fn read_batch_with_equals() {
        let parsed = parse_test_args(["--read-batch=/tmp/batch", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.read_batch, Some(OsString::from("/tmp/batch")));
    }

    #[test]
    fn only_write_batch_with_equals() {
        let parsed =
            parse_test_args(["--only-write-batch=/tmp/batch", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.only_write_batch, Some(OsString::from("/tmp/batch")));
    }
}

mod delete_modes {
    use super::*;

    #[test]
    fn delete_with_recursive() {
        let parsed = parse_test_args(["-r", "--delete", "src/", "dst/"]).expect("parse");
        assert!(parsed.delete_mode.is_enabled());
        assert_eq!(parsed.delete_mode, DeleteMode::DuringDefault);
    }

    #[test]
    fn delete_with_dirs() {
        let parsed = parse_test_args(["-d", "--delete", "src/", "dst/"]).expect("parse");
        assert!(parsed.delete_mode.is_enabled());
    }

    #[test]
    fn delete_before_with_recursive() {
        let parsed = parse_test_args(["-r", "--delete-before", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.delete_mode, DeleteMode::Before);
    }

    #[test]
    fn delete_during_with_recursive() {
        let parsed = parse_test_args(["-r", "--delete-during", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.delete_mode, DeleteMode::During);
    }

    #[test]
    fn delete_delay_with_recursive() {
        let parsed = parse_test_args(["-r", "--delete-delay", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.delete_mode, DeleteMode::Delay);
    }

    #[test]
    fn delete_after_with_recursive() {
        let parsed = parse_test_args(["-r", "--delete-after", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.delete_mode, DeleteMode::After);
    }

    #[test]
    fn delete_excluded_activates_delete() {
        let parsed = parse_test_args(["-r", "--delete-excluded", "src/", "dst/"]).expect("parse");
        assert!(parsed.delete_mode.is_enabled());
        assert!(parsed.delete_excluded);
    }

    #[test]
    fn delete_without_recursive_fails() {
        let result = parse_test_args(["--delete", "src/", "dst/"]);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("--recursive"));
    }

    #[test]
    fn delete_modes_mutually_exclusive() {
        let result = parse_test_args(["-r", "--delete-before", "--delete-after", "src/", "dst/"]);
        assert!(result.is_err());
        let err = result.unwrap_err();
        // upstream: options.c:2787-2789 exact wording.
        assert!(
            err.to_string()
                .contains("You may not combine multiple --delete-WHEN options.")
        );
    }

    #[test]
    fn three_delete_modes_mutually_exclusive() {
        let result = parse_test_args([
            "-r",
            "--delete-before",
            "--delete-during",
            "--delete-after",
            "src/",
            "dst/",
        ]);
        assert!(result.is_err());
    }

    #[test]
    fn ignore_errors_flag() {
        let parsed = parse_test_args(["--ignore-errors", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.ignore_errors, Some(true));
    }

    #[test]
    fn no_ignore_errors_flag() {
        let parsed = parse_test_args(["--no-ignore-errors", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.ignore_errors, Some(false));
    }

    #[test]
    fn ignore_missing_args_flag() {
        let parsed = parse_test_args(["--ignore-missing-args", "src/", "dst/"]).expect("parse");
        assert!(parsed.ignore_missing_args);
    }

    #[test]
    fn delete_missing_args_implies_ignore_missing_args() {
        let parsed = parse_test_args(["--delete-missing-args", "src/", "dst/"]).expect("parse");
        assert!(parsed.ignore_missing_args);
        assert!(parsed.delete_missing_args);
    }
}

mod error_handling {
    use super::*;

    #[test]
    fn invalid_checksum_choice_fails() {
        let result = parse_test_args(["--checksum-choice=invalid", "src/", "dst/"]);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
    }

    #[test]
    fn invalid_sparse_detect_fails() {
        let result = parse_test_args(["--sparse-detect=bogus", "src/", "dst/"]);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
    }

    #[test]
    fn usermap_twice_concatenates() {
        let result = parse_test_args(["--usermap=0:1000", "--usermap=100:2000", "src/", "dst/"]);
        let parsed = result.expect("multiple --usermap should succeed");
        assert_eq!(parsed.usermap, Some(OsString::from("0:1000,100:2000")));
    }

    #[test]
    fn groupmap_twice_concatenates() {
        let result = parse_test_args(["--groupmap=0:1000", "--groupmap=100:2000", "src/", "dst/"]);
        let parsed = result.expect("multiple --groupmap should succeed");
        assert_eq!(parsed.groupmap, Some(OsString::from("0:1000,100:2000")));
    }

    #[test]
    fn invalid_checksum_seed_fails() {
        let result = parse_test_args(["--checksum-seed=notanumber", "src/", "dst/"]);
        assert!(result.is_err());
    }
}

mod path_operands {
    use super::*;

    #[test]
    fn single_source_single_dest() {
        let parsed = parse_test_args(["src/", "dst/"]).expect("parse");
        assert_eq!(
            parsed.remainder,
            vec![OsString::from("src/"), OsString::from("dst/")]
        );
    }

    #[test]
    fn multiple_sources_single_dest() {
        let parsed = parse_test_args(["src1/", "src2/", "dst/"]).expect("parse");
        assert_eq!(
            parsed.remainder,
            vec![
                OsString::from("src1/"),
                OsString::from("src2/"),
                OsString::from("dst/")
            ]
        );
    }

    #[test]
    fn paths_with_spaces() {
        let parsed = parse_test_args(["path with spaces/", "dest with spaces/"]).expect("parse");
        assert_eq!(
            parsed.remainder,
            vec![
                OsString::from("path with spaces/"),
                OsString::from("dest with spaces/")
            ]
        );
    }

    #[test]
    fn absolute_paths() {
        let parsed = parse_test_args(["/absolute/source", "/absolute/dest"]).expect("parse");
        assert_eq!(
            parsed.remainder,
            vec![
                OsString::from("/absolute/source"),
                OsString::from("/absolute/dest")
            ]
        );
    }

    /// popt stops option processing at `--` wherever it sits, so the dash-led
    /// tokens after it are operands. The remainder must keep the terminator
    /// for `extract_operands`, which otherwise refuses `-source` as an unknown
    /// option.
    #[test]
    fn paths_starting_with_dash_after_double_dash() {
        let cases: [(&[&str], &[&str]); 3] = [
            (&["--", "-source", "-dest"], &["-source", "-dest"]),
            (&["-a", "--", "-source", "-dest"], &["-source", "-dest"]),
            (&["src", "--", "-dest"], &["src", "-dest"]),
        ];
        for (argv, expected) in cases {
            let parsed = parse_test_args(argv.iter().copied()).expect("parse");
            let operands = crate::frontend::execution::extract_operands(parsed.remainder)
                .unwrap_or_else(|unknown| panic!("{argv:?}: refused {:?}", unknown.into_option()));
            let expected: Vec<OsString> = expected.iter().map(OsString::from).collect();
            assert_eq!(operands, expected, "{argv:?}");
        }
    }

    /// A second `--` after the terminator is an operand, as in popt.
    #[test]
    fn double_dash_after_terminator_is_an_operand() {
        let parsed = parse_test_args(["--", "--"]).expect("parse");
        let operands = crate::frontend::execution::extract_operands(parsed.remainder)
            .expect("no option after the terminator");
        assert_eq!(operands, vec![OsString::from("--")]);
    }

    #[test]
    fn remote_style_paths() {
        let parsed = parse_test_args(["user@host:/remote/path", "local/"]).expect("parse");
        assert_eq!(
            parsed.remainder,
            vec![
                OsString::from("user@host:/remote/path"),
                OsString::from("local/")
            ]
        );
    }

    #[test]
    fn rsync_protocol_style_paths() {
        let parsed = parse_test_args(["rsync://host/module/path", "local/"]).expect("parse");
        assert_eq!(
            parsed.remainder,
            vec![
                OsString::from("rsync://host/module/path"),
                OsString::from("local/")
            ]
        );
    }

    #[test]
    fn paths_with_options_before_operands() {
        let parsed = parse_test_args(["-a", "-v", "src/", "dst/"]).expect("parse");
        assert!(parsed.archive);
        assert_eq!(parsed.verbosity, 1);
        assert_eq!(
            parsed.remainder,
            vec![OsString::from("src/"), OsString::from("dst/")]
        );
    }

    #[test]
    fn no_operands_with_help() {
        let parsed = parse_test_args(["--help"]).expect("parse");
        assert!(parsed.show_help);
        assert!(parsed.remainder.is_empty());
    }

    #[test]
    fn no_operands_with_version() {
        let parsed = parse_test_args(["--version"]).expect("parse");
        assert_eq!(parsed.show_version, 1);
        assert!(parsed.remainder.is_empty());
    }
}

mod tri_state_flags {
    use super::*;

    #[test]
    fn positive_then_negative_uses_last() {
        let parsed = parse_test_args(["--perms", "--no-perms", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.perms, Some(false));
    }

    #[test]
    fn negative_then_positive_uses_last() {
        let parsed = parse_test_args(["--no-perms", "--perms", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.perms, Some(true));
    }

    #[test]
    fn multiple_alternations_uses_last() {
        let parsed = parse_test_args([
            "--perms",
            "--no-perms",
            "--perms",
            "--no-perms",
            "--perms",
            "src/",
            "dst/",
        ])
        .expect("parse");
        assert_eq!(parsed.perms, Some(true));
    }

    #[test]
    fn neither_flag_is_none() {
        let parsed = parse_test_args(["src/", "dst/"]).expect("parse");
        assert_eq!(parsed.perms, None);
    }

    #[test]
    fn archive_no_recursive_override() {
        let parsed = parse_test_args(["-a", "--no-recursive", "src/", "dst/"]).expect("parse");
        assert!(parsed.archive);
        assert!(!parsed.recursive); // --no-recursive overrides -a's implicit recursive
        assert_eq!(parsed.recursive_override, Some(false));
    }

    #[test]
    fn recursive_negative_first_behavior() {
        let parsed =
            parse_test_args(["--recursive", "--no-recursive", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.recursive_override, Some(false));
    }

    #[test]
    fn dirs_negative_first_behavior() {
        let parsed = parse_test_args(["--dirs", "--no-dirs", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.dirs, Some(false));
    }

    #[test]
    fn inc_recursive_positive_first_behavior() {
        let parsed = parse_test_args(["--no-inc-recursive", "--inc-recursive", "src/", "dst/"])
            .expect("parse");
        assert_eq!(parsed.inc_recursive, Some(true));
    }
}

mod special_modes {
    use super::*;

    #[test]
    fn server_mode_flag() {
        let parsed = parse_test_args(["--server", "."]).expect("parse");
        assert!(parsed.server_mode);
    }

    #[test]
    fn sender_mode_flag() {
        let parsed = parse_test_args(["--sender", "src/", "dst/"]).expect("parse");
        assert!(parsed.sender_mode);
    }

    #[test]
    fn daemon_mode_flag() {
        let parsed = parse_test_args(["--daemon"]).expect("parse");
        assert!(parsed.daemon_mode);
    }

    #[test]
    fn config_with_daemon() {
        let parsed = parse_test_args(["--daemon", "--config=/etc/rsyncd.conf"]).expect("parse");
        assert!(parsed.daemon_mode);
        assert_eq!(parsed.config, Some(OsString::from("/etc/rsyncd.conf")));
    }

    #[test]
    fn detach_flag() {
        let parsed = parse_test_args(["--detach", "--daemon"]).expect("parse");
        assert_eq!(parsed.detach, Some(true));
    }

    #[test]
    fn no_detach_flag() {
        let parsed = parse_test_args(["--no-detach", "--daemon"]).expect("parse");
        assert_eq!(parsed.detach, Some(false));
    }
}

mod help_and_version {
    use super::*;

    #[test]
    fn help_flag() {
        let parsed = parse_test_args(["--help"]).expect("parse");
        assert!(parsed.show_help);
    }

    #[test]
    fn version_flag() {
        let parsed = parse_test_args(["--version"]).expect("parse");
        assert_eq!(parsed.show_version, 1);
    }

    #[test]
    fn short_version_flag() {
        let parsed = parse_test_args(["-V"]).expect("parse");
        assert_eq!(parsed.show_version, 1);
    }

    #[test]
    fn double_version_flag() {
        let parsed = parse_test_args(["-VV"]).expect("parse");
        assert_eq!(parsed.show_version, 2);
    }
}

mod program_name_tests {
    use super::*;

    #[test]
    fn rsync_program_name() {
        let parsed = parse_args(["rsync", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.program_name, ProgramName::Rsync);
    }

    #[test]
    fn oc_rsync_program_name() {
        let parsed = parse_args(["oc-rsync", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.program_name, ProgramName::OcRsync);
    }

    #[test]
    fn path_based_program_name_rsync() {
        let parsed = parse_args(["/usr/bin/rsync", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.program_name, ProgramName::Rsync);
    }

    #[test]
    fn path_based_program_name_oc_rsync() {
        let parsed = parse_args(["/usr/local/bin/oc-rsync", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.program_name, ProgramName::OcRsync);
    }
}

mod compression_options {
    use super::*;

    #[test]
    fn compress_flag_enables_compression() {
        let parsed = parse_test_args(["-z", "src/", "dst/"]).expect("parse");
        assert!(parsed.compress);
    }

    #[test]
    fn no_compress_flag_disables_compression() {
        let parsed = parse_test_args(["--no-compress", "src/", "dst/"]).expect("parse");
        assert!(!parsed.compress);
        assert!(parsed.no_compress);
    }

    #[test]
    fn compress_then_no_compress() {
        let parsed = parse_test_args(["-z", "--no-compress", "src/", "dst/"]).expect("parse");
        assert!(!parsed.compress);
    }

    /// upstream: options.c:2010-2021,2453-2454 - `--old-compress`, `--new-compress`
    /// and `--compress-choice` overwrite one `compress_choice` in command-line
    /// order, `--no-compress` clears it, and a repeated `-z` alone means zlibx.
    /// The peer runs whichever codec this resolves to, so the order matters.
    #[test]
    fn compress_choice_follows_command_line_order() {
        let cases: &[(&[&str], Option<&str>)] = &[
            (&["--old-compress"], Some("zlib")),
            (&["--new-compress"], Some("zlibx")),
            (&["-zz"], Some("zlibx")),
            (&["-zz", "--old-compress"], Some("zlib")),
            (&["--old-compress", "--new-compress"], Some("zlibx")),
            (&["--new-compress", "--compress-choice=zstd"], Some("zstd")),
            (&["--compress-choice=zstd", "--old-compress"], Some("zlib")),
            (&["--compress-choice=zstd", "--no-compress"], None),
            (&["--no-compress", "--compress-choice=zstd"], Some("zstd")),
            (&["-z"], None),
        ];
        for (options, expected) in cases {
            let args = options.iter().copied().chain(["src/", "dst/"]);
            let parsed = parse_test_args(args).expect("parse");
            assert_eq!(
                parsed.compress_choice,
                expected.map(OsString::from),
                "{options:?}"
            );
        }
    }

    #[test]
    fn compress_choice_option() {
        let parsed = parse_test_args(["--compress-choice=zstd", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.compress_choice, Some(OsString::from("zstd")));
    }

    #[test]
    fn skip_compress_option() {
        let parsed =
            parse_test_args(["--skip-compress=gz/jpg/mp3", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.skip_compress, Some(OsString::from("gz/jpg/mp3")));
    }

    #[test]
    fn compress_level_zero_disables() {
        let parsed = parse_test_args(["--compress-level=0", "src/", "dst/"]).expect("parse");
        assert!(!parsed.compress); // Level 0 should disable compression
    }
}

mod verbosity_tests {
    use super::*;

    #[test]
    fn single_v_sets_verbosity_1() {
        let parsed = parse_test_args(["-v", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.verbosity, 1);
    }

    #[test]
    fn double_v_sets_verbosity_2() {
        let parsed = parse_test_args(["-vv", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.verbosity, 2);
    }

    #[test]
    fn separate_v_flags_accumulate() {
        let parsed = parse_test_args(["-v", "-v", "-v", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.verbosity, 3);
    }

    #[test]
    fn long_verbose_accumulates() {
        let parsed = parse_test_args(["--verbose", "--verbose", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.verbosity, 2);
    }

    #[test]
    fn quiet_resets_verbosity() {
        let parsed = parse_test_args(["-vvv", "-q", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.verbosity, 0);
    }

    #[test]
    fn no_verbose_resets_verbosity() {
        let parsed = parse_test_args(["-vvv", "--no-verbose", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.verbosity, 0);
    }
}

mod blocking_io_tests {
    use super::*;

    #[test]
    fn blocking_io_flag() {
        let parsed = parse_test_args(["--blocking-io", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.blocking_io, Some(true));
    }

    #[test]
    fn no_blocking_io_flag() {
        let parsed = parse_test_args(["--no-blocking-io", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.blocking_io, Some(false));
    }
}

mod old_args_tests {
    use super::*;

    #[test]
    fn old_args_flag() {
        // upstream: options.c:2023-2028 OPT_OLD_ARGS - a single `--old-args` sets
        // `old_style_args` to level 1 (skip filename escaping).
        let parsed = parse_test_args(["--old-args", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.old_args, Some(1));
    }

    #[test]
    fn old_args_doubled_reaches_level_two() {
        // upstream: options.c:2027 - a second `--old-args` does `old_style_args++`
        // to level 2, the state where safe_arg (options.c:3258, `old_style_args
        // < 2`) drops all remaining escaping. A boolean flag could never reach it.
        let parsed = parse_test_args(["--old-args", "--old-args", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.old_args, Some(2));
    }

    #[test]
    fn old_args_triple_caps_at_level_two() {
        // Level 2 is the highest state safe_arg distinguishes, so further
        // repeats saturate rather than overshoot.
        let parsed = parse_test_args(["--old-args", "--old-args", "--old-args", "src/", "dst/"])
            .expect("parse");
        assert_eq!(parsed.old_args, Some(2));
    }

    #[test]
    fn no_old_args_flag() {
        let parsed = parse_test_args(["--no-old-args", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.old_args, Some(0));
    }
}

mod default_values {
    use super::*;

    #[test]
    fn minimal_args_have_sensible_defaults() {
        let parsed = parse_test_args(["src/", "dst/"]).expect("parse");

        assert!(!parsed.archive);
        assert!(!parsed.recursive);
        assert!(!parsed.dry_run);
        assert!(!parsed.list_only);
        assert!(!parsed.compress);
        assert!(!parsed.backup);
        assert!(!parsed.stats);
        assert!(!parsed.partial);
        assert!(!parsed.preallocate);
        assert!(!parsed.delay_updates);
        assert!(!parsed.itemize_changes);
        assert!(!parsed.trust_sender);
        assert!(!parsed.server_mode);
        assert!(!parsed.sender_mode);
        assert!(!parsed.daemon_mode);
        assert!(!parsed.cvs_exclude);
        assert!(!parsed.from0);
        assert!(!parsed.no_motd);
        assert!(!parsed.qsort);
        assert!(!parsed.mkpath);
        assert!(!parsed.size_only);
        assert!(!parsed.ignore_times);
        assert!(!parsed.ignore_existing);
        assert!(!parsed.existing);
        assert!(!parsed.ignore_missing_args);
        assert!(!parsed.update);
        assert!(!parsed.copy_dirlinks);
        assert!(!parsed.safe_links);
        assert!(!parsed.copy_devices);
        assert!(!parsed.remove_source_files);
        assert!(!parsed.eight_bit_output);

        assert_eq!(parsed.perms, None);
        assert_eq!(parsed.times, None);
        assert_eq!(parsed.owner, None);
        assert_eq!(parsed.group, None);
        assert_eq!(parsed.links, None);
        assert_eq!(parsed.hard_links, None);
        assert_eq!(parsed.sparse, None);
        assert_eq!(parsed.checksum, None);
        assert_eq!(parsed.whole_file, None);
        assert_eq!(parsed.inplace, None);
        assert_eq!(parsed.append, None);
        assert_eq!(parsed.relative, None);
        assert_eq!(parsed.one_file_system, None);
        assert_eq!(parsed.implied_dirs, None);
        assert_eq!(parsed.force, None);
        assert_eq!(parsed.fuzzy, None);
        assert_eq!(parsed.devices, None);
        assert_eq!(parsed.specials, None);
        assert_eq!(parsed.acls, None);
        assert_eq!(parsed.xattrs, None);
        assert_eq!(parsed.numeric_ids, None);
        assert_eq!(parsed.copy_links, None);
        assert_eq!(parsed.keep_dirlinks, None);
        assert_eq!(parsed.munge_links, None);
        assert_eq!(parsed.fsync, None);
        assert_eq!(parsed.prune_empty_dirs, None);
        assert_eq!(parsed.omit_dir_times, None);
        assert_eq!(parsed.omit_link_times, None);
        assert_eq!(parsed.atimes, None);
        assert_eq!(parsed.crtimes, None);
        assert_eq!(parsed.executability, None);

        assert_eq!(parsed.bwlimit, None);
        assert_eq!(parsed.daemon_port, None);
        assert_eq!(parsed.remote_shell, None);
        assert_eq!(parsed.rsync_path, None);
        assert_eq!(parsed.backup_dir, None);
        assert_eq!(parsed.backup_suffix, None);
        assert_eq!(parsed.compress_level, None);
        assert_eq!(parsed.compress_choice, None);
        assert_eq!(parsed.max_size, None);
        assert_eq!(parsed.min_size, None);
        assert_eq!(parsed.max_delete, None);
        assert_eq!(parsed.block_size, None);
        assert_eq!(parsed.modify_window, None);
        assert_eq!(parsed.timeout, None);
        assert_eq!(parsed.contimeout, None);
        assert_eq!(parsed.partial_dir, None);
        assert_eq!(parsed.temp_dir, None);
        assert_eq!(parsed.log_file, None);
        assert_eq!(parsed.chown, None);
        assert_eq!(parsed.iconv, None);

        assert!(parsed.excludes.is_empty());
        assert!(parsed.includes.is_empty());
        assert!(parsed.filters.is_empty());
        assert!(parsed.exclude_from.is_empty());
        assert!(parsed.include_from.is_empty());
        assert!(parsed.files_from.is_empty());
        assert!(parsed.chmod.is_empty());
        assert!(parsed.link_destinations.is_empty());
        assert!(parsed.compare_destinations.is_empty());
        assert!(parsed.copy_destinations.is_empty());
        assert!(parsed.remote_options.is_empty());
        assert!(parsed.info.is_empty());
        assert!(parsed.debug.is_empty());

        assert_eq!(parsed.verbosity, 0);
        assert_eq!(parsed.delete_mode, DeleteMode::Disabled);
        assert_eq!(parsed.address_mode, AddressMode::Default);
    }

    #[test]
    fn no_operands_is_valid() {
        let parsed = parse_test_args(["--help"]).expect("parse");
        assert!(parsed.show_help);
        assert!(parsed.remainder.is_empty());
    }
}

mod checksum_choice_tests {
    use super::*;
    use core::client::StrongChecksumAlgorithm;

    #[test]
    fn checksum_choice_md4() {
        let parsed = parse_test_args(["--checksum-choice=md4", "src/", "dst/"]).expect("parse");
        assert!(parsed.checksum_choice.is_some());
        let choice = parsed.checksum_choice.unwrap();
        assert_eq!(choice.transfer(), StrongChecksumAlgorithm::Md4);
        assert_eq!(choice.file(), StrongChecksumAlgorithm::Md4);
    }

    #[test]
    fn checksum_choice_md5() {
        let parsed = parse_test_args(["--checksum-choice=md5", "src/", "dst/"]).expect("parse");
        assert!(parsed.checksum_choice.is_some());
        let choice = parsed.checksum_choice.unwrap();
        assert_eq!(choice.transfer(), StrongChecksumAlgorithm::Md5);
        assert_eq!(choice.file(), StrongChecksumAlgorithm::Md5);
    }

    #[test]
    fn checksum_choice_xxh64() {
        let parsed = parse_test_args(["--checksum-choice=xxh64", "src/", "dst/"]).expect("parse");
        assert!(parsed.checksum_choice.is_some());
        let choice = parsed.checksum_choice.unwrap();
        assert_eq!(choice.transfer(), StrongChecksumAlgorithm::Xxh64);
    }

    #[test]
    fn checksum_choice_xxh3() {
        let parsed = parse_test_args(["--checksum-choice=xxh3", "src/", "dst/"]).expect("parse");
        assert!(parsed.checksum_choice.is_some());
        let choice = parsed.checksum_choice.unwrap();
        assert_eq!(choice.transfer(), StrongChecksumAlgorithm::Xxh3);
    }

    #[test]
    fn checksum_choice_xxh128() {
        let parsed = parse_test_args(["--checksum-choice=xxh128", "src/", "dst/"]).expect("parse");
        assert!(parsed.checksum_choice.is_some());
        let choice = parsed.checksum_choice.unwrap();
        assert_eq!(choice.transfer(), StrongChecksumAlgorithm::Xxh128);
    }

    #[test]
    fn checksum_choice_auto() {
        let parsed = parse_test_args(["--checksum-choice=auto", "src/", "dst/"]).expect("parse");
        assert!(parsed.checksum_choice.is_some());
        let choice = parsed.checksum_choice.unwrap();
        assert_eq!(choice.transfer(), StrongChecksumAlgorithm::Auto);
    }

    #[test]
    fn checksum_choice_alias_cc() {
        let parsed = parse_test_args(["--cc=md5", "src/", "dst/"]).expect("parse");
        assert!(parsed.checksum_choice.is_some());
        let choice = parsed.checksum_choice.unwrap();
        assert_eq!(choice.transfer(), StrongChecksumAlgorithm::Md5);
    }

    #[test]
    fn checksum_choice_two_algorithms() {
        let parsed =
            parse_test_args(["--checksum-choice=xxh3,md5", "src/", "dst/"]).expect("parse");
        assert!(parsed.checksum_choice.is_some());
        let choice = parsed.checksum_choice.unwrap();
        assert_eq!(choice.transfer(), StrongChecksumAlgorithm::Xxh3);
        assert_eq!(choice.file(), StrongChecksumAlgorithm::Md5);
    }

    #[test]
    fn checksum_choice_sha1() {
        let parsed = parse_test_args(["--checksum-choice=sha1", "src/", "dst/"]).expect("parse");
        assert!(parsed.checksum_choice.is_some());
        let choice = parsed.checksum_choice.unwrap();
        assert_eq!(choice.transfer(), StrongChecksumAlgorithm::Sha1);
    }

    #[test]
    fn checksum_seed_valid() {
        let parsed = parse_test_args(["--checksum-seed=12345", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.checksum_seed, Some(12345));
    }

    #[test]
    fn checksum_seed_zero() {
        let parsed = parse_test_args(["--checksum-seed=0", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.checksum_seed, Some(0));
    }

    /// upstream: options.c:913 parses the seed with `POPT_ARG_INT`, which popt
    /// bounds to `INT_MIN..=INT_MAX` and otherwise fails with
    /// `POPT_ERROR_OVERFLOW`. Accepting `4294967295` here would let us forward
    /// `--checksum-seed=4294967295` (options.c:3617) to a peer that cannot
    /// parse it, aborting the transfer with a usage error.
    #[test]
    fn checksum_seed_above_i32_max_is_rejected() {
        assert!(parse_test_args(["--checksum-seed=4294967295", "src/", "dst/"]).is_err());
    }

    /// upstream: options.c:170 declares `int checksum_seed`, so a negative seed
    /// is legal and reaches the remote verbatim as `--checksum-seed=-1`.
    #[test]
    fn checksum_seed_negative() {
        let parsed = parse_test_args(["--checksum-seed=-1", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.checksum_seed, Some(-1));
    }

    #[test]
    fn checksum_seed_min_i32() {
        let parsed =
            parse_test_args(["--checksum-seed=-2147483648", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.checksum_seed, Some(i32::MIN));
    }

    #[test]
    fn checksum_seed_one() {
        let parsed = parse_test_args(["--checksum-seed=1", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.checksum_seed, Some(1));
    }

    #[test]
    fn checksum_seed_with_checksum_flag() {
        let parsed = parse_test_args(["-c", "--checksum-seed=42", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.checksum, Some(true));
        assert_eq!(parsed.checksum_seed, Some(42));
    }

    #[test]
    fn checksum_seed_overflow_rejected() {
        let result = parse_test_args(["--checksum-seed=4294967296", "src/", "dst/"]);
        assert!(result.is_err(), "i32::MAX + 1 should be rejected");
    }

    /// upstream: options.c:913 is `POPT_ARG_INT`, so a value below `INT_MIN`
    /// fails with `POPT_ERROR_OVERFLOW` (popt/popt.c poptSaveArg).
    #[test]
    fn checksum_seed_below_i32_min_rejected() {
        let result = parse_test_args(["--checksum-seed=-2147483649", "src/", "dst/"]);
        assert!(result.is_err(), "below i32::MIN should be rejected");
    }

    #[test]
    fn checksum_seed_defaults_to_none() {
        let parsed = parse_test_args(["src/", "dst/"]).expect("parse");
        assert_eq!(parsed.checksum_seed, None, "default should be None");
    }
}

mod stop_time_tests {
    use super::super::stop::StopRequestKind;
    use super::*;
    use crate::frontend::arguments::StopOption;
    use crate::frontend::execution::resolve_stop_options;

    const FUTURE: &str = "2099-12-31T23:59";

    fn stop_options(args: &[&str]) -> Vec<StopOption> {
        parse_test_args(args.iter().chain(&["src/", "dst/"]))
            .unwrap_or_else(|e| panic!("{args:?}: {e}"))
            .stop_options
    }

    #[test]
    fn stop_after_option() {
        assert_eq!(
            stop_options(&["--stop-after=60"]),
            [StopOption::After("60".into())]
        );
    }

    #[test]
    fn stop_at_option() {
        assert_eq!(
            stop_options(&["--stop-at=12:30"]),
            [StopOption::At("12:30".into())]
        );
    }

    #[test]
    fn stop_after_alias_time_limit() {
        assert_eq!(
            stop_options(&["--time-limit=30"]),
            [StopOption::After("30".into())]
        );
    }

    /// upstream: options.c:886-888 - the three spellings feed one setting, so
    /// every occurrence is kept, in argv order, repeats included.
    #[test]
    fn stop_options_keep_argv_order() {
        assert_eq!(
            stop_options(&[
                "--stop-at=12:30",
                "--time-limit=5",
                "--stop-after=7",
                "--stop-at=13:00",
            ]),
            [
                StopOption::At("12:30".into()),
                StopOption::After("5".into()),
                StopOption::After("7".into()),
                StopOption::At("13:00".into()),
            ]
        );
    }

    /// upstream: options.c:2320-2350 - each occurrence assigns
    /// `stop_at_utime`, so the last one sets the deadline.
    #[test]
    fn the_last_stop_option_sets_the_deadline() {
        let after_then_at = format!("--stop-at={FUTURE}");
        for (args, kind, value) in [
            (
                ["--stop-after=5", after_then_at.as_str()],
                StopRequestKind::StopAt,
                FUTURE,
            ),
            (
                [after_then_at.as_str(), "--stop-after=5"],
                StopRequestKind::StopAfter,
                "5",
            ),
            (
                ["--stop-after=5", "--time-limit=7"],
                StopRequestKind::StopAfter,
                "7",
            ),
        ] {
            let request = resolve_stop_options(&stop_options(&args))
                .unwrap_or_else(|e| panic!("{args:?}: {e}"))
                .expect("a stop request");
            assert_eq!(request.kind(), kind, "{args:?}");
            assert_eq!(request.cli_value(), value, "{args:?}");
        }
    }

    /// upstream: options.c:2327-2329, :2342-2348 - a value is validated where
    /// it appears, so an invalid one is refused even when a later one is valid.
    #[test]
    fn an_earlier_invalid_stop_value_is_refused() {
        let future = format!("--stop-at={FUTURE}");
        for (args, text) in [
            (
                ["--stop-after=x", "--stop-after=5"],
                "invalid --stop-after value: x",
            ),
            (
                ["--stop-after=x", future.as_str()],
                "invalid --stop-after value: x",
            ),
            (
                ["--stop-at=bogus", "--stop-after=5"],
                "invalid --stop-at format: bogus",
            ),
            (
                ["--stop-at=2000-01-01T00:00", "--stop-after=5"],
                "--stop-at time is not in the future: 2000-01-01T00:00",
            ),
        ] {
            let error = resolve_stop_options(&stop_options(&args))
                .expect_err(&format!("{args:?} must be refused"));
            assert!(error.to_string().contains(text), "{args:?}: {error}");
        }
    }

    #[test]
    fn no_stop_option_means_no_deadline() {
        let options = stop_options(&[]);
        assert!(options.is_empty());
        assert_eq!(resolve_stop_options(&options).expect("resolve"), None);
    }
}

mod batch_file_tests {
    use super::*;

    #[test]
    fn write_batch_option() {
        let parsed = parse_test_args(["--write-batch=/tmp/batch", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.write_batch, Some(OsString::from("/tmp/batch")));
    }

    #[test]
    fn read_batch_option() {
        let parsed = parse_test_args(["--read-batch=/tmp/batch", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.read_batch, Some(OsString::from("/tmp/batch")));
    }

    #[test]
    fn only_write_batch_option() {
        let parsed =
            parse_test_args(["--only-write-batch=/tmp/batch", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.only_write_batch, Some(OsString::from("/tmp/batch")));
    }
}

mod open_noatime_tests {
    use super::*;

    #[test]
    fn open_noatime_flag() {
        let parsed = parse_test_args(["--open-noatime", "src/", "dst/"]).expect("parse");
        assert!(parsed.open_noatime);
    }

    #[test]
    fn no_open_noatime_flag() {
        let parsed = parse_test_args(["--no-open-noatime", "src/", "dst/"]).expect("parse");
        assert!(!parsed.open_noatime);
        assert!(parsed.no_open_noatime);
    }

    #[test]
    fn open_noatime_then_no_open_noatime() {
        let parsed = parse_test_args(["--open-noatime", "--no-open-noatime", "src/", "dst/"])
            .expect("parse");
        assert!(!parsed.open_noatime);
    }

    #[test]
    fn double_short_u_enables_open_noatime() {
        // upstream: options.c:1956-1958 `case 'U': if (++preserve_atimes > 1)
        // open_noatime = 1;` - a doubled `-U` (atimes level 2) implies
        // `--open-noatime`, while a single `-U` does not.
        let single = parse_test_args(["-U", "src/", "dst/"]).expect("parse");
        assert!(!single.open_noatime, "single -U must not set open_noatime");

        let doubled = parse_test_args(["-UU", "src/", "dst/"]).expect("parse");
        assert!(doubled.open_noatime, "-UU must set open_noatime");
    }

    #[test]
    fn double_short_u_open_noatime_yields_to_explicit_negation() {
        // `--no-open-noatime` still wins over the implicit `-UU` enable.
        let parsed = parse_test_args(["-UU", "--no-open-noatime", "src/", "dst/"]).expect("parse");
        assert!(!parsed.open_noatime);
    }
}

mod super_mode_tests {
    use super::*;

    #[test]
    fn super_flag() {
        let parsed = parse_test_args(["--super", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.super_mode, Some(true));
    }

    #[test]
    fn no_super_flag() {
        let parsed = parse_test_args(["--no-super", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.super_mode, Some(false));
    }

    #[test]
    fn fake_super_flag() {
        let parsed = parse_test_args(["--fake-super", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.fake_super, Some(true));
    }

    #[test]
    fn super_then_no_super() {
        let parsed = parse_test_args(["--super", "--no-super", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.super_mode, Some(false));
    }

    // upstream: options.c:703-705 - all three options write am_root, so the
    // last one given wins. A run with --fake-super then --no-super is a plain
    // non-root run (3.5.2 grants u+w on --delete and removes the tree).
    #[test]
    fn no_super_after_fake_super_clears_fake_super() {
        let parsed =
            parse_test_args(["--fake-super", "--no-super", "src/", "dst/"]).expect("parse");
        assert_eq!((parsed.super_mode, parsed.fake_super), (Some(false), None));
    }

    #[test]
    fn super_after_fake_super_clears_fake_super() {
        let parsed = parse_test_args(["--fake-super", "--super", "src/", "dst/"]).expect("parse");
        assert_eq!((parsed.super_mode, parsed.fake_super), (Some(true), None));
    }

    #[test]
    fn fake_super_after_super_clears_super() {
        let parsed = parse_test_args(["--super", "--fake-super", "src/", "dst/"]).expect("parse");
        assert_eq!((parsed.super_mode, parsed.fake_super), (None, Some(true)));
    }
}

mod device_tests {
    use super::*;

    #[test]
    fn copy_devices_flag() {
        let parsed = parse_test_args(["--copy-devices", "src/", "dst/"]).expect("parse");
        assert!(parsed.copy_devices);
    }

    #[test]
    fn write_devices_flag() {
        let parsed = parse_test_args(["--write-devices", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.write_devices, Some(true));
    }

    #[test]
    fn no_write_devices_flag() {
        let parsed = parse_test_args(["--no-write-devices", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.write_devices, Some(false));
    }

    #[test]
    fn devices_flag() {
        let parsed = parse_test_args(["--devices", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.devices, Some(true));
    }

    #[test]
    fn no_devices_flag() {
        let parsed = parse_test_args(["--no-devices", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.devices, Some(false));
    }

    #[test]
    fn specials_flag() {
        let parsed = parse_test_args(["--specials", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.specials, Some(true));
    }

    #[test]
    fn no_specials_flag() {
        let parsed = parse_test_args(["--no-specials", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.specials, Some(false));
    }

    #[test]
    fn archive_devices_short_d() {
        let parsed = parse_test_args(["-D", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.devices, Some(true));
        assert_eq!(parsed.specials, Some(true));
    }
}

mod human_readable_tests {
    use super::*;

    #[test]
    fn human_readable_no_value() {
        let parsed = parse_test_args(["-h", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.human_readable, Some(HumanReadableMode::DecimalUnits));
    }

    #[test]
    fn human_readable_rejects_explicit_argument() {
        // upstream: options.c:657 POPT_ARG_NONE - `--human-readable=N` errors.
        assert!(parse_test_args(["--human-readable=0", "src/", "dst/"]).is_err());
        assert!(parse_test_args(["--human-readable=1", "src/", "dst/"]).is_err());
        assert!(parse_test_args(["--human-readable=2", "src/", "dst/"]).is_err());
    }

    #[test]
    fn no_human_readable_flag_is_raw() {
        // upstream: options.c:657 sets human_readable = 0 (raw digits, width 11).
        let parsed = parse_test_args(["--no-human-readable", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.human_readable, Some(HumanReadableMode::Raw));
    }

    #[test]
    fn no_h_alias_is_raw() {
        let parsed = parse_test_args(["--no-h", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.human_readable, Some(HumanReadableMode::Raw));
    }
}

mod iconv_tests {
    use super::*;

    #[test]
    fn iconv_option() {
        let parsed = parse_test_args(["--iconv=utf-8", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.iconv, Some(OsString::from("utf-8")));
        assert!(!parsed.no_iconv);
    }

    #[test]
    fn no_iconv_flag() {
        let parsed = parse_test_args(["--no-iconv", "src/", "dst/"]).expect("parse");
        assert!(parsed.no_iconv);
        assert_eq!(parsed.iconv, None);
    }
}

mod copy_link_tests {
    use super::*;

    #[test]
    fn copy_unsafe_links_flag() {
        let parsed = parse_test_args(["--copy-unsafe-links", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.copy_unsafe_links, Some(true));
    }
}

mod msgs_stderr_tests {
    use super::*;

    #[test]
    fn msgs2stderr_flag() {
        let parsed = parse_test_args(["--msgs2stderr", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.msgs_to_stderr, Some(true));
    }

    #[test]
    fn no_msgs2stderr_flag() {
        let parsed = parse_test_args(["--no-msgs2stderr", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.msgs_to_stderr, Some(false));
    }

    #[test]
    fn stderr_mode_option() {
        let parsed = parse_test_args(["--stderr=errors", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.stderr_mode, Some(OsString::from("errors")));
    }

    #[test]
    fn stderr_mode_accepts_upstream_prefixes() {
        // upstream: options.c:2353-2370 OPT_STDERR accepts any non-empty prefix of
        // errors/all/client (strncmp), so e/err/al/cli all parse.
        for value in [
            "e", "err", "error", "errors", "a", "al", "all", "c", "cli", "client",
        ] {
            let arg = format!("--stderr={value}");
            let parsed = parse_test_args([arg.as_str(), "src/", "dst/"])
                .unwrap_or_else(|_| panic!("--stderr={value} should be accepted"));
            assert_eq!(parsed.stderr_mode, Some(OsString::from(value)));
        }
    }

    #[test]
    fn stderr_mode_rejects_invalid_with_upstream_message() {
        // upstream rejects non-prefixes and (case-sensitively) uppercase forms
        // with: --stderr mode "X" is not one of errors, all, or client
        for value in ["bogus", "errorsX", "ERRORS", "ALL", "ax", ""] {
            let arg = format!("--stderr={value}");
            let err = parse_test_args([arg.as_str(), "src/", "dst/"])
                .expect_err(&format!("--stderr={value} should be rejected"));
            let rendered = err.to_string();
            assert!(
                rendered.contains(&format!(
                    "--stderr mode \"{value}\" is not one of errors, all, or client"
                )),
                "unexpected message for --stderr={value}: {rendered}"
            );
        }
    }
}

mod dparam_tests {
    use super::*;

    // `--dparam` is a daemon option (upstream options.c:921 `OPT_DAEMON`), so
    // it parses only alongside `--daemon`.
    #[test]
    fn dparam_single() {
        let parsed = parse_test_args(["--daemon", "--dparam=foo=bar"]).expect("parse");
        assert_eq!(parsed.dparam, vec![OsString::from("foo=bar")]);
    }

    #[test]
    fn dparam_multiple() {
        let parsed =
            parse_test_args(["--daemon", "--dparam=foo=bar", "--dparam=baz=qux"]).expect("parse");
        assert_eq!(
            parsed.dparam,
            vec![OsString::from("foo=bar"), OsString::from("baz=qux")]
        );
    }
}

mod time_option_tests {
    use super::*;

    #[test]
    fn no_omit_dir_times_flag() {
        let parsed = parse_test_args(["--no-omit-dir-times", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.omit_dir_times, Some(false));
    }

    #[test]
    fn no_omit_link_times_flag() {
        let parsed = parse_test_args(["--no-omit-link-times", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.omit_link_times, Some(false));
    }

    #[test]
    fn no_atimes_flag() {
        let parsed = parse_test_args(["--no-atimes", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.atimes, Some(0));
    }

    #[test]
    fn no_crtimes_flag() {
        let parsed = parse_test_args(["--no-crtimes", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.crtimes, Some(false));
    }
}

mod delay_updates_tests {
    use super::*;

    #[test]
    fn delay_updates_flag() {
        let parsed = parse_test_args(["--delay-updates", "src/", "dst/"]).expect("parse");
        assert!(parsed.delay_updates);
    }

    #[test]
    fn no_delay_updates_flag() {
        let parsed = parse_test_args(["--delay-updates", "--no-delay-updates", "src/", "dst/"])
            .expect("parse");
        assert!(!parsed.delay_updates);
    }
}

mod backup_tests {
    use super::*;

    #[test]
    fn no_backup_flag() {
        let parsed = parse_test_args(["--backup", "--no-backup", "src/", "dst/"]).expect("parse");
        assert!(!parsed.backup);
    }

    /// upstream: options.c has no `no-b` entry, only `no-backup`. The parser
    /// leaves an unknown option among the operands for `extract_operands` to
    /// refuse, so `-b` must survive.
    #[test]
    fn no_b_is_not_an_alias() {
        let parsed = parse_test_args(["-b", "--no-b", "src/", "dst/"]).expect("parse");
        assert!(parsed.backup);
        assert!(parsed.remainder.contains(&OsString::from("--no-b")));
    }
}

mod partial_progress_tests {
    use super::*;

    #[test]
    fn p_short_option() {
        let parsed = parse_test_args(["-P", "src/", "dst/"]).expect("parse");
        assert!(parsed.partial);
    }

    /// upstream: options.c:834-835, :1997-2005 - `-P` sets `do_progress`, and
    /// only `--no-progress` clears it again.
    #[test]
    fn p_short_option_and_progress_order() {
        use crate::frontend::progress::ProgressSetting;
        for (options, on) in [
            (["-P", "--no-progress"], false),
            (["--no-progress", "-P"], true),
            (["-P", "--no-partial"], true),
        ] {
            let parsed =
                parse_test_args(options.into_iter().chain(["src/", "dst/"])).expect("parse");
            assert_eq!(
                matches!(parsed.progress, ProgressSetting::PerFile),
                on,
                "{options:?}"
            );
        }
    }

    #[test]
    fn p_short_option_multiple() {
        let parsed = parse_test_args(["-PP", "src/", "dst/"]).expect("parse");
        assert!(parsed.partial);
    }
}

mod alias_tests {
    use super::*;

    #[test]
    fn existing_alias_ignore_non_existing() {
        let parsed = parse_test_args(["--ignore-non-existing", "src/", "dst/"]).expect("parse");
        assert!(parsed.existing);
    }

    #[test]
    fn del_alias_for_delete_during() {
        let parsed = parse_test_args(["-r", "--del", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.delete_mode, DeleteMode::During);
    }

    /// upstream: options.c spells the option `temp-dir` only. The parser
    /// leaves the unknown spelling among the operands for `extract_operands`
    /// to refuse.
    #[test]
    fn tmp_dir_is_not_an_alias() {
        let parsed = parse_test_args(["--tmp-dir=/tmp/test", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.temp_dir, None);
        assert!(
            parsed
                .remainder
                .contains(&OsString::from("--tmp-dir=/tmp/test"))
        );
    }

    #[test]
    fn log_format_alias() {
        let parsed = parse_test_args(["--log-format=%n", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.out_format, Some(OsString::from("%n")));
    }

    #[test]
    fn compress_level_alias_zl() {
        let parsed = parse_test_args(["--zl=5", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.compress_level, Some(OsString::from("5")));
    }

    #[test]
    fn compress_choice_alias_zc() {
        let parsed = parse_test_args(["--zc=zstd", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.compress_choice, Some(OsString::from("zstd")));
    }

    #[test]
    fn inc_recursive_alias_i_r() {
        let parsed = parse_test_args(["--i-r", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.inc_recursive, Some(true));
    }

    #[test]
    fn no_inc_recursive_alias() {
        let parsed = parse_test_args(["--no-i-r", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.inc_recursive, Some(false));
    }

    #[test]
    fn implied_dirs_alias_i_d() {
        let parsed = parse_test_args(["--i-d", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.implied_dirs, Some(true));
    }

    #[test]
    fn no_implied_dirs_alias() {
        let parsed = parse_test_args(["--no-i-d", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.implied_dirs, Some(false));
    }

    #[test]
    fn old_dirs_is_independent_of_mkpath() {
        // upstream: options.c:2774-2776 - --old-dirs forces recursion and is
        // unrelated to --mkpath, so an explicit --mkpath is preserved.
        let parsed = parse_test_args(["--mkpath", "--old-dirs", "src/", "dst/"]).expect("parse");
        assert!(parsed.mkpath);
        assert!(parsed.recursive);
    }

    #[test]
    fn secluded_args_alias() {
        let parsed = parse_test_args(["--secluded-args", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.protect_args, Some(true));
    }

    #[test]
    fn no_secluded_args_alias() {
        let parsed = parse_test_args(["--no-secluded-args", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.protect_args, Some(false));
    }
}

mod numeric_ids_tests {
    use super::*;

    #[test]
    fn numeric_ids_flag() {
        let parsed = parse_test_args(["--numeric-ids", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.numeric_ids, Some(true));
    }

    #[test]
    fn no_numeric_ids_flag() {
        let parsed = parse_test_args(["--no-numeric-ids", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.numeric_ids, Some(false));
    }
}

mod acls_xattrs_tests {
    use super::*;

    #[test]
    fn no_acls_flag() {
        let parsed = parse_test_args(["--no-acls", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.acls, Some(false));
    }

    #[test]
    fn no_xattrs_flag() {
        let parsed = parse_test_args(["--no-xattrs", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.xattrs, Some(0));
    }
}

mod copy_as_tests {
    use super::*;

    #[test]
    fn copy_as_user() {
        let parsed = parse_test_args(["--copy-as=root", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.copy_as, Some(OsString::from("root")));
    }

    #[test]
    fn copy_as_user_group() {
        let parsed = parse_test_args(["--copy-as=root:wheel", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.copy_as, Some(OsString::from("root:wheel")));
    }
}

mod map_tests {
    use super::*;

    #[test]
    fn usermap_single() {
        let parsed = parse_test_args(["--usermap=0:1000", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.usermap, Some(OsString::from("0:1000")));
    }

    #[test]
    fn groupmap_single() {
        let parsed = parse_test_args(["--groupmap=0:1000", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.groupmap, Some(OsString::from("0:1000")));
    }
}

mod motd_tests {
    use super::*;

    #[test]
    fn motd_flag_overrides_no_motd() {
        let parsed = parse_test_args(["--no-motd", "--motd", "src/", "dst/"]).expect("parse");
        assert!(!parsed.no_motd);
    }

    #[test]
    fn no_motd_then_motd() {
        let parsed = parse_test_args(["--no-motd", "--motd", "src/", "dst/"]).expect("parse");
        assert!(!parsed.no_motd);
    }
}

mod early_input_tests {
    use super::*;

    #[test]
    fn early_input_option() {
        let parsed = parse_test_args(["--early-input=/tmp/early", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.early_input, Some(OsString::from("/tmp/early")));
    }
}

mod from0_tests {
    use super::*;

    #[test]
    fn from0_flag() {
        let parsed = parse_test_args(["--from0", "src/", "dst/"]).expect("parse");
        assert!(parsed.from0);
    }

    #[test]
    fn no_from0_disables() {
        let parsed = parse_test_args(["--from0", "--no-from0", "src/", "dst/"]).expect("parse");
        assert!(!parsed.from0);
    }
}

mod timeout_tests {
    use super::*;

    #[test]
    fn no_timeout_option() {
        let parsed =
            parse_test_args(["--timeout=30", "--no-timeout", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.timeout, None);
    }

    #[test]
    fn no_contimeout_option() {
        let parsed =
            parse_test_args(["--contimeout=10", "--no-contimeout", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.contimeout, None);
    }
}

mod connect_program_tests {
    use super::*;

    #[test]
    fn connect_program_option() {
        let parsed =
            parse_test_args(["--connect-program=nc %H %P", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.connect_program, Some(OsString::from("nc %H %P")));
    }
}

mod rsync_filter_tests {
    use super::*;

    #[test]
    fn rsync_filter_single_f() {
        let parsed = parse_test_args(["-F", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.rsync_filter_shortcuts, 1);
    }

    #[test]
    fn rsync_filter_double_ff() {
        let parsed = parse_test_args(["-FF", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.rsync_filter_shortcuts, 2);
    }
}

mod name_level_tests {
    use super::*;
    use crate::frontend::progress::NameOutputLevel;

    #[test]
    fn itemize_changes_sets_name_level() {
        let parsed = parse_test_args(["-i", "src/", "dst/"]).expect("parse");
        assert!(parsed.itemize_changes);
        assert_eq!(parsed.name_level, NameOutputLevel::UpdatedOnly);
        assert!(parsed.name_overridden);
    }

    #[test]
    fn no_itemize_changes_clears_name_level() {
        let parsed = parse_test_args(["--no-itemize-changes", "src/", "dst/"]).expect("parse");
        assert!(!parsed.itemize_changes);
        assert_eq!(parsed.name_level, NameOutputLevel::Disabled);
        assert!(parsed.name_overridden);
    }

    #[test]
    fn itemize_with_double_verbose_emits_unchanged() {
        // upstream: generator.c:672 - INFO_GTE(NAME, 2) (set by -vv) forces the
        // itemize line for unchanged entries, so `-ivv` must surface unchanged
        // dirs, files, and symlinks rather than capping at the updated-only level.
        let parsed = parse_test_args(["-i", "-vv", "src/", "dst/"]).expect("parse");
        assert!(parsed.itemize_changes);
        assert_eq!(parsed.name_level, NameOutputLevel::UpdatedAndUnchanged);
    }

    #[test]
    fn itemize_with_single_verbose_stays_updated_only() {
        let parsed = parse_test_args(["-i", "-v", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.name_level, NameOutputLevel::UpdatedOnly);
    }

    #[test]
    fn itemize_with_info_name2_emits_unchanged() {
        let parsed = parse_test_args(["-i", "--info=name2", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.name_level, NameOutputLevel::UpdatedAndUnchanged);
    }

    #[test]
    fn itemize_then_no_itemize() {
        let parsed =
            parse_test_args(["-i", "--no-itemize-changes", "src/", "dst/"]).expect("parse");
        assert!(!parsed.itemize_changes);
    }
}

mod progress_setting_tests {
    use super::*;
    use crate::frontend::progress::ProgressSetting;

    #[test]
    fn progress_flag_sets_per_file() {
        let parsed = parse_test_args(["--progress", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.progress, ProgressSetting::PerFile);
    }

    #[test]
    fn no_progress_sets_disabled() {
        let parsed = parse_test_args(["--no-progress", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.progress, ProgressSetting::Disabled);
    }

    #[test]
    fn default_progress_is_unspecified() {
        let parsed = parse_test_args(["src/", "dst/"]).expect("parse");
        assert_eq!(parsed.progress, ProgressSetting::Unspecified);
    }
}

mod eight_bit_output_tests {
    use super::*;

    #[test]
    fn no_8_bit_output_flag() {
        let parsed = parse_test_args(["-8", "--no-8-bit-output", "src/", "dst/"]).expect("parse");
        assert!(!parsed.eight_bit_output);
    }

    #[test]
    fn no_8_alias() {
        let parsed = parse_test_args(["-8", "--no-8", "src/", "dst/"]).expect("parse");
        assert!(!parsed.eight_bit_output);
    }
}

mod empty_value_tests {
    use super::*;

    #[test]
    fn empty_rsync_path_is_filtered() {
        let parsed = parse_test_args(["--rsync-path=", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.rsync_path, None);
    }

    #[test]
    fn empty_connect_program_is_filtered() {
        let parsed = parse_test_args(["--connect-program=", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.connect_program, None);
    }
}

mod parsed_args_traits {
    use super::*;

    #[test]
    fn parsed_args_clone() {
        let parsed = parse_test_args(["-a", "src/", "dst/"]).expect("parse");
        let cloned = parsed.clone();
        assert_eq!(parsed, cloned);
    }

    #[test]
    fn parsed_args_debug() {
        let parsed = parse_test_args(["-a", "src/", "dst/"]).expect("parse");
        let debug = format!("{parsed:?}");
        assert!(debug.contains("archive"));
    }

    #[test]
    fn parsed_args_eq() {
        let parsed1 = parse_test_args(["-a", "src/", "dst/"]).expect("parse");
        let parsed2 = parse_test_args(["-a", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed1, parsed2);
    }

    #[test]
    fn parsed_args_ne() {
        let parsed1 = parse_test_args(["-a", "src/", "dst/"]).expect("parse");
        let parsed2 = parse_test_args(["-v", "src/", "dst/"]).expect("parse");
        assert_ne!(parsed1, parsed2);
    }
}

/// Environment-derived option defaults (`RSYNC_ICONV`, `RSYNC_MAX_ALLOC`).
///
/// These encode WHY the env defaults matter: upstream rsync seeds `--iconv`
/// (options.c:1740-1741) and `--max-alloc` (options.c:2395-2399) from the
/// environment so a caller can configure them without repeating the flag.
#[cfg(test)]
mod env_option_defaults {
    use super::*;
    use std::sync::Mutex;

    static ENV_MUTEX: Mutex<()> = Mutex::new(());

    use platform::env::EnvGuard;

    // upstream: options.c:1740-1741 - RSYNC_ICONV supplies the default --iconv
    // value when the option is absent; the transfer must honour it exactly as
    // if `--iconv=<value>` had been typed.
    #[test]
    fn iconv_defaults_to_rsync_iconv_env() {
        let _lock = ENV_MUTEX.lock().expect("env mutex poisoned");
        let _protect = EnvGuard::remove("RSYNC_PROTECT_ARGS");
        let _iconv = EnvGuard::set("RSYNC_ICONV", "utf-8,latin1");

        let parsed = parse_test_args(["src/", "dst/"]).expect("parse");
        assert_eq!(parsed.iconv, Some(OsString::from("utf-8,latin1")));
    }

    // upstream: options.c:1740-1741 - an explicit --iconv wins over the env.
    #[test]
    fn explicit_iconv_overrides_rsync_iconv_env() {
        let _lock = ENV_MUTEX.lock().expect("env mutex poisoned");
        let _protect = EnvGuard::remove("RSYNC_PROTECT_ARGS");
        let _iconv = EnvGuard::set("RSYNC_ICONV", "utf-8,latin1");

        let parsed = parse_test_args(["--iconv=.", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.iconv, Some(OsString::from(".")));
    }

    // upstream: options.c:1740 reads RSYNC_ICONV before popt parses argv, while
    // `protect_args` is still -1, so neither `-s` nor RSYNC_PROTECT_ARGS can
    // suppress it. Measured: rsync 3.5.2 `-s` with RSYNC_ICONV=BOGUS-CS fails
    // in iconv_open, proving the charset was applied.
    #[test]
    fn protect_args_does_not_suppress_rsync_iconv_env() {
        let _lock = ENV_MUTEX.lock().expect("env mutex poisoned");
        let _iconv = EnvGuard::set("RSYNC_ICONV", "utf-8,latin1");
        {
            let _protect = EnvGuard::remove("RSYNC_PROTECT_ARGS");
            let parsed = parse_test_args(["--protect-args", "src/", "dst/"]).expect("parse");
            assert_eq!(parsed.iconv, Some(OsString::from("utf-8,latin1")));
        }
        let _protect = EnvGuard::set("RSYNC_PROTECT_ARGS", "1");
        let parsed = parse_test_args(["src/", "dst/"]).expect("parse");
        assert_eq!(parsed.iconv, Some(OsString::from("utf-8,latin1")));
    }

    // upstream: options.c:2395-2399 - RSYNC_MAX_ALLOC supplies the default cap
    // when --max-alloc is absent.
    #[test]
    fn max_alloc_defaults_to_rsync_max_alloc_env() {
        let _lock = ENV_MUTEX.lock().expect("env mutex poisoned");
        let _max = EnvGuard::set("RSYNC_MAX_ALLOC", "2G");

        let parsed = parse_test_args(["src/", "dst/"]).expect("parse");
        assert_eq!(parsed.max_alloc, Some(OsString::from("2G")));
    }

    // upstream: options.c:2395 - an explicit --max-alloc wins over the env.
    #[test]
    fn explicit_max_alloc_overrides_rsync_max_alloc_env() {
        let _lock = ENV_MUTEX.lock().expect("env mutex poisoned");
        let _max = EnvGuard::set("RSYNC_MAX_ALLOC", "2G");

        let parsed = parse_test_args(["--max-alloc=512M", "src/", "dst/"]).expect("parse");
        assert_eq!(parsed.max_alloc, Some(OsString::from("512M")));
    }
}
