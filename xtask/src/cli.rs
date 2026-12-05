//! CLI argument parsing using clap.

use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

/// Workspace maintenance commands for oc-rsync.
///
/// The `xtask` utility hosts workspace maintenance commands that are not part of
/// the shipping binaries. Run `cargo xtask <command> --help` for command-specific
/// options.
#[derive(Parser, Debug)]
#[command(name = "cargo xtask")]
#[command(about = "Workspace maintenance commands for oc-rsync")]
#[command(version)]
pub struct Cli {
    /// Display task tree without executing.
    #[arg(long, global = true)]
    pub tree: bool,

    #[command(subcommand)]
    pub command: Command,
}

/// Available xtask subcommands.
#[derive(Subcommand, Debug)]
pub enum Command {
    /// Run performance benchmarks comparing oc-rsync versions.
    Benchmark(BenchmarkArgs),

    /// Validate workspace branding metadata.
    Branding(BrandingArgs),

    /// Run the required-CI cross-platform checks locally before pushing.
    ///
    /// Runs, one cargo invocation at a time: host `clippy -D warnings`, then
    /// `cargo check` for `x86_64-pc-windows-gnu` and
    /// `x86_64-unknown-linux-musl`, printing a per-target pass/fail/skip
    /// summary. Targets whose rustup target or cross toolchain is absent are
    /// skipped with an actionable hint (never silently passed).
    ///
    /// windows-MSVC is intentionally excluded: it cannot be cross-compiled
    /// from a non-Windows host (no `cl.exe` / `lib.exe`). The CI msvc runner is
    /// authoritative and windows-gnu covers the same `cfg(windows)` code.
    CrossCheck,

    /// Build API docs and run doctests.
    Docs(DocsArgs),

    /// Generate and package rustdoc for distribution.
    DocPackage(DocPackageArgs),

    /// Report receiver-option propagation coverage vs upstream rsync.
    GapReport(GapReportArgs),

    /// Validate interoperability with upstream rsync.
    Interop(InteropArgs),

    /// Generate man page from markdown source using pandoc.
    ManPage,

    /// Verify upstream citations name a pinned file, at a line it has.
    Citations(CitationsArgs),

    /// Assert the git index contains no binary artifacts.
    NoBinaries,

    /// Ensure Rust sources are free from placeholder code.
    NoPlaceholders,

    /// Build distribution artifacts (deb/rpm/tarball).
    Package(PackageArgs),

    /// Run packaging preflight validation.
    Preflight,

    /// Ensure README versions match workspace metadata.
    ReadmeVersion,

    /// Run aggregated release-readiness checks.
    Release(ReleaseArgs),

    /// Render, validate, or publish release notes.
    ReleaseNotes(ReleaseNotesArgs),

    /// Generate a CycloneDX SBOM for the workspace.
    Sbom(SbomArgs),

    /// Run the workspace test suite (prefers cargo-nextest).
    Test(TestArgs),

    /// Full local pre-push verification: validate drop-in fidelity vs upstream
    /// rsync across all client transports, then run the cross-platform checks
    /// (host `clippy -D warnings`, windows-gnu and linux-musl `cargo check`).
    /// Absent cross toolchains are skipped with a hint, never failed.
    ///
    /// The upstream side of the comparison is the pinned rsync 3.5.2 built by
    /// `bash tools/ci/run_interop.sh` under
    /// `target/interop/upstream-install/`, verified by its
    /// `--version` banner and printed before the results. A missing or
    /// wrong-version oracle aborts the run rather than falling back to
    /// whatever `rsync` is on `PATH`. Set `OC_RSYNC_VALIDATE_UPSTREAM` to a
    /// binary to compare against another release deliberately.
    Validate(ValidateMatrixArgs),
}

/// Arguments for the `gap-report` command.
#[derive(Parser, Debug, Default)]
pub struct GapReportArgs {
    /// Compare the current gap set against the committed baseline and exit
    /// non-zero when a new gap appears, instead of printing the report.
    #[arg(long)]
    pub check: bool,
}

/// Arguments for the `validate` command.
#[derive(Parser, Debug, Default)]
pub struct ValidateMatrixArgs {
    /// Transports to exercise (repeatable). Default: all.
    #[arg(long = "transport", value_name = "NAME")]
    pub transports: Vec<String>,

    /// Ad-hoc rsync flag set to validate for oc-vs-upstream content and metadata
    /// parity across every transport (repeatable, whitespace-separated), e.g.
    /// `--flags "-a --sparse"`. Lets any option be checked without new code.
    #[arg(long = "flags", value_name = "FLAGS")]
    pub flags: Vec<String>,

    /// Run the many-small-files benchmark after the correctness matrix.
    #[arg(long)]
    pub bench: bool,

    /// Select the Validation category (core drop-in checks, the default set).
    #[arg(long)]
    pub validation: bool,

    /// Enrich fixtures with edge cases (empty files, spaces/unicode names, deep
    /// nesting, dangling symlinks) and select the EdgeCases category. Off by
    /// default for a fast, lean matrix.
    #[arg(long)]
    pub edge_cases: bool,

    /// Select the Security category (path escapes, privilege handling).
    #[arg(long)]
    pub security: bool,

    /// Select the Wire category (wire-format and protocol fidelity).
    #[arg(long)]
    pub wire: bool,

    /// List the available checks grouped by category, then exit.
    #[arg(long)]
    pub list: bool,

    /// Run root-only validations (device/FIFO/socket nodes, id remaps). Only
    /// takes effect when the process is actually running as root.
    #[arg(long)]
    pub root: bool,

    /// File count for the benchmark workload.
    #[arg(long, value_name = "N")]
    pub bench_files: Option<usize>,

    /// Print each transfer's command and stdout on failure.
    #[arg(long)]
    pub verbose: bool,
}

/// Benchmark mode.
#[derive(Debug, Clone, Copy, Default, ValueEnum, PartialEq, Eq)]
pub enum BenchmarkMode {
    /// Use local rsync daemon (requires kernel source download).
    #[default]
    Local,
    /// Use remote rsync:// servers (public mirrors).
    Remote,
    /// Use local loopback daemons (one per version, deterministic).
    Loopback,
}

/// Data profile for loopback benchmark test data generation.
#[derive(Debug, Clone, Copy, Default, ValueEnum, PartialEq, Eq)]
pub enum DataProfile {
    /// 1,000 files in 10 dirs, ~5 MB total.
    Small,
    /// 10,000 files in 100 dirs, ~50 MB total.
    #[default]
    Medium,
    /// 50,000 files in 500 dirs, ~500 MB total.
    Large,
}

/// Arguments for the `benchmark` command.
#[derive(Parser, Debug, Default)]
pub struct BenchmarkArgs {
    /// Directory for benchmark data and daemon.
    #[arg(long, value_name = "DIR")]
    pub bench_dir: Option<std::path::PathBuf>,

    /// Rsync daemon port (local mode only).
    #[arg(long, value_name = "PORT")]
    pub port: Option<u16>,

    /// Number of runs per version.
    #[arg(long, value_name = "N", default_value = "5")]
    pub runs: Option<usize>,

    /// Specific versions to benchmark (default: last 3 releases + dev).
    #[arg(long, value_name = "VER")]
    pub versions: Vec<String>,

    /// Skip building versions (use existing binaries).
    #[arg(long)]
    pub skip_build: bool,

    /// Output results as JSON.
    #[arg(long)]
    pub json: bool,

    /// Benchmark mode: local (daemon) or remote (public mirrors).
    #[arg(long, value_enum, default_value = "local")]
    pub mode: BenchmarkMode,

    /// Custom remote rsync:// URLs to benchmark (can be specified multiple times).
    #[arg(long = "url", value_name = "URL")]
    pub urls: Vec<String>,

    /// List available public rsync mirrors and exit.
    #[arg(long)]
    pub list_mirrors: bool,

    /// Data profile for loopback mode test data generation.
    #[arg(long, value_enum, default_value = "medium")]
    pub data_profile: DataProfile,
}

/// Output format for branding command.
#[derive(Debug, Clone, Copy, Default, ValueEnum, PartialEq, Eq)]
pub enum BrandingFormat {
    /// Human-readable text report.
    #[default]
    Text,
    /// Structured JSON report suitable for automation.
    Json,
}

/// Arguments for the `branding` command.
#[derive(Parser, Debug, Default)]
pub struct BrandingArgs {
    /// Emit branding metadata in JSON format.
    #[arg(long)]
    pub json: bool,
}

/// Arguments for the `docs` command.
#[derive(Parser, Debug, Default)]
pub struct DocsArgs {
    /// Open documentation after building.
    #[arg(long)]
    pub open: bool,

    /// Validate branding references in Markdown documents.
    #[arg(long)]
    pub validate: bool,

    /// Run only the static document checks of `--validate`, skipping
    /// `cargo doc` and the doctests.
    #[arg(long, conflicts_with = "open")]
    pub static_only: bool,
}

/// Arguments for the `doc-package` command.
#[derive(Parser, Debug)]
pub struct DocPackageArgs {
    /// Output directory for the documentation tarball.
    #[arg(short, long, default_value = "target/doc-dist")]
    pub output: PathBuf,

    /// Open documentation in browser after building.
    #[arg(long)]
    pub open: bool,
}

impl Default for DocPackageArgs {
    fn default() -> Self {
        Self {
            output: PathBuf::from("target/doc-dist"),
            open: false,
        }
    }
}

/// Arguments for the `interop` command.
#[derive(Parser, Debug)]
pub struct InteropArgs {
    #[command(subcommand)]
    pub command: Option<InteropCommand>,
}

/// Interop subcommands.
#[derive(Subcommand, Debug, Clone)]
pub enum InteropCommand {
    /// Validate exit codes against upstream rsync.
    ExitCodes(InteropCommonArgs),

    /// Validate message formats against upstream rsync.
    Messages(InteropCommonArgs),

    /// Compare behavior between oc-rsync and upstream rsync.
    Behavior(BehaviorArgs),

    /// Run all validations (exit codes + messages).
    All,
}

/// Arguments for the behavior comparison command.
#[derive(Parser, Debug, Clone, Default)]
pub struct BehaviorArgs {
    /// Test against specific upstream version (3.0.9, 3.1.3, 3.4.4, 3.5.0, 3.5.1, 3.5.2).
    #[arg(long, value_name = "VER")]
    pub version: Option<String>,

    /// Run only a specific scenario by name.
    #[arg(long, value_name = "NAME")]
    pub scenario: Option<String>,

    /// Enable verbose output.
    #[arg(short, long)]
    pub verbose: bool,

    /// Show stdout/stderr from rsync commands.
    #[arg(short = 'o', long)]
    pub show_output: bool,

    /// Stop on first failure.
    #[arg(long)]
    pub fail_fast: bool,
}

/// Common arguments for interop subcommands.
#[derive(Parser, Debug, Clone, Default)]
pub struct InteropCommonArgs {
    /// Regenerate golden files instead of validating.
    #[arg(long)]
    pub regenerate: bool,

    /// Test against specific upstream version (3.0.9, 3.1.3, 3.4.4, 3.5.0, 3.5.1, 3.5.2).
    #[arg(long, value_name = "VER")]
    pub version: Option<String>,

    /// Implementation to test: "upstream" (default) or "oc-rsync".
    #[arg(long = "impl", value_name = "IMPL")]
    pub implementation: Option<String>,

    /// Enable verbose output.
    #[arg(short, long)]
    pub verbose: bool,

    /// Show stdout/stderr from rsync commands.
    #[arg(short = 'o', long)]
    pub show_output: bool,

    /// Save rsync logs to directory (uses rsync --log-file).
    #[arg(long, value_name = "DIR")]
    pub log_dir: Option<String>,
}

/// Arguments for the `package` command.
#[derive(Parser, Debug, Default)]
pub struct PackageArgs {
    /// Build only the Debian package.
    #[arg(long)]
    pub deb: bool,

    /// Build only the RPM package.
    #[arg(long)]
    pub rpm: bool,

    /// Build only the tar.gz distributions.
    #[arg(long)]
    pub tarball: bool,

    /// Restrict tarball generation to the specified target triple.
    #[arg(long, value_name = "TARGET")]
    pub tarball_target: Option<String>,

    /// Build deb using the specified variant (e.g., "focal" for Ubuntu 20.04).
    #[arg(long, value_name = "VARIANT")]
    pub deb_variant: Option<String>,

    /// Build using the dist profile (default).
    #[arg(long, group = "profile_group")]
    pub release: bool,

    /// Build using the debug profile.
    #[arg(long, group = "profile_group")]
    pub debug: bool,

    /// Build using the named cargo profile.
    #[arg(long, value_name = "NAME", group = "profile_group")]
    pub profile: Option<String>,

    /// Do not override the cargo profile.
    #[arg(long, group = "profile_group")]
    pub no_profile: bool,
}

/// Arguments for the `release` command.
#[derive(Parser, Debug, Default)]
pub struct ReleaseArgs {
    /// Skip building docs and running doctests.
    #[arg(long)]
    pub skip_docs: bool,

    /// Skip placeholder detection scans.
    #[arg(long)]
    pub skip_placeholder_scan: bool,

    /// Skip checking the git index for binary files.
    #[arg(long)]
    pub skip_binary_scan: bool,

    /// Skip building release packages.
    #[arg(long)]
    pub skip_packages: bool,

    /// Skip uploading release packages to GitHub.
    #[arg(long)]
    pub skip_upload: bool,
}

/// Arguments for the `citations` command.
#[derive(Args, Debug, Clone)]
pub struct CitationsArgs {
    /// Regenerate the committed line-count manifest from the pinned source.
    #[arg(long)]
    pub write_manifest: bool,
    /// Regenerate the committed OpenSSH line-count manifest from the pinned OpenSSH source.
    #[arg(long, conflicts_with = "write_manifest")]
    pub write_openssh_manifest: bool,
}

/// Arguments for the `release-notes` command.
#[derive(Parser, Debug)]
pub struct ReleaseNotesArgs {
    #[command(subcommand)]
    pub command: ReleaseNotesSubcommand,
}

/// Release-notes subcommands.
#[derive(Subcommand, Debug, Clone)]
pub enum ReleaseNotesSubcommand {
    /// Render the release template with version placeholders.
    Render(RenderArgs),

    /// Validate CVE statuses between release body and SECURITY.md.
    Validate(ValidateArgs),

    /// Create or update a GitHub release via the `gh` CLI.
    Publish(PublishArgs),
}

/// Arguments for the `release-notes render` subcommand.
#[derive(Parser, Debug, Clone, Default)]
pub struct RenderArgs {
    /// Override the version string (default: from workspace metadata).
    #[arg(long, value_name = "VERSION")]
    pub version: Option<String>,

    /// Output file path (default: stdout).
    #[arg(short, long, value_name = "PATH")]
    pub output: Option<std::path::PathBuf>,
}

/// Arguments for the `release-notes validate` subcommand.
#[derive(Parser, Debug, Clone, Default)]
pub struct ValidateArgs {
    /// Path to a rendered release body file (default: `.github/RELEASE_TEMPLATE.md`).
    #[arg(long, value_name = "PATH")]
    pub body: Option<std::path::PathBuf>,
}

/// Arguments for the `release-notes publish` subcommand.
#[derive(Parser, Debug, Clone)]
pub struct PublishArgs {
    /// Git tag for the release (e.g., `v0.7.0`).
    #[arg(long, value_name = "TAG")]
    pub tag: String,

    /// Path to the rendered release body file.
    #[arg(long, value_name = "PATH")]
    pub body_file: std::path::PathBuf,

    /// Create the release as a draft.
    #[arg(long)]
    pub draft: bool,
}

/// Arguments for the `sbom` command.
#[derive(Parser, Debug, Default)]
pub struct SbomArgs {
    /// Override the SBOM output path (relative to workspace root unless absolute).
    #[arg(long, value_name = "PATH")]
    pub output: Option<PathBuf>,
}

/// Arguments for the `test` command.
#[derive(Parser, Debug, Default)]
pub struct TestArgs {
    /// Force running cargo test even when cargo-nextest is available.
    #[arg(long)]
    pub use_cargo_test: bool,

    /// Install cargo-nextest when missing before falling back to cargo test.
    #[arg(long)]
    pub install_nextest: bool,
}

use crate::task::Task;
use crate::task::tasks::{
    CitationsTask, DocPackageTask, DocsTask, NoBinariesTask, NoPlaceholdersTask, PackageTask,
    PreflightTask, ReleaseTask, SbomTask, TestTask,
};

/// Extension trait for converting commands to task trees.
pub trait CommandExt {
    /// Converts this command into a task tree for visualization.
    fn as_task(&self) -> Box<dyn Task>;
}

impl CommandExt for Command {
    fn as_task(&self) -> Box<dyn Task> {
        match self {
            Command::Benchmark(args) => args.as_task(),
            Command::Branding(args) => args.as_task(),
            Command::Citations(_) => Box::new(CitationsTask),
            Command::CrossCheck => Box::new(CrossCheckTask),
            Command::Docs(args) => args.as_task(),
            Command::DocPackage(args) => args.as_task(),
            Command::GapReport(args) => args.as_task(),
            Command::Interop(args) => args.as_task(),
            Command::ManPage => Box::new(ManPageTask),
            Command::NoBinaries => Box::new(NoBinariesTask),
            Command::NoPlaceholders => Box::new(NoPlaceholdersTask),
            Command::Package(args) => args.as_task(),
            Command::Preflight => Box::new(PreflightTask),
            Command::ReadmeVersion => Box::new(ReadmeVersionTask),
            Command::Release(args) => args.as_task(),
            Command::ReleaseNotes(_) => Box::new(ReleaseNotesTask),
            Command::Sbom(_) => Box::new(SbomTask),
            Command::Test(args) => args.as_task(),
            Command::Validate(_) => Box::new(ValidateTask),
        }
    }
}

impl CommandExt for BenchmarkArgs {
    fn as_task(&self) -> Box<dyn Task> {
        Box::new(BenchmarkTask)
    }
}

impl CommandExt for BrandingArgs {
    fn as_task(&self) -> Box<dyn Task> {
        Box::new(BrandingTask)
    }
}

impl CommandExt for DocsArgs {
    fn as_task(&self) -> Box<dyn Task> {
        Box::new(DocsTask {
            open: self.open,
            validate: self.validate,
            static_only: self.static_only,
        })
    }
}

impl CommandExt for DocPackageArgs {
    fn as_task(&self) -> Box<dyn Task> {
        Box::new(DocPackageTask { open: self.open })
    }
}

impl CommandExt for GapReportArgs {
    fn as_task(&self) -> Box<dyn Task> {
        Box::new(GapReportTask)
    }
}

impl CommandExt for InteropArgs {
    fn as_task(&self) -> Box<dyn Task> {
        Box::new(InteropTask)
    }
}

impl CommandExt for PackageArgs {
    fn as_task(&self) -> Box<dyn Task> {
        let build_all = !self.deb && !self.rpm && !self.tarball;
        Box::new(PackageTask {
            build_deb: self.deb || build_all,
            build_rpm: self.rpm || build_all,
            build_tarball: self.tarball || build_all,
            deb_variant: self.deb_variant.clone(),
        })
    }
}

impl CommandExt for ReleaseArgs {
    fn as_task(&self) -> Box<dyn Task> {
        Box::new(ReleaseTask {
            skip_docs: self.skip_docs,
            skip_placeholder_scan: self.skip_placeholder_scan,
            skip_binary_scan: self.skip_binary_scan,
            skip_packages: self.skip_packages,
            skip_upload: self.skip_upload,
        })
    }
}

impl CommandExt for TestArgs {
    fn as_task(&self) -> Box<dyn Task> {
        Box::new(TestTask {
            use_nextest: !self.use_cargo_test,
        })
    }
}

use std::time::Duration;

/// Task for performance benchmarking.
struct BenchmarkTask;

impl Task for BenchmarkTask {
    fn name(&self) -> &'static str {
        "benchmark"
    }

    fn description(&self) -> &'static str {
        "Run performance benchmarks"
    }

    fn explicit_duration(&self) -> Option<Duration> {
        Some(Duration::from_secs(300)) // Benchmarks can take a while
    }
}

/// Task for branding validation.
struct BrandingTask;

impl Task for BrandingTask {
    fn name(&self) -> &'static str {
        "branding"
    }

    fn description(&self) -> &'static str {
        "Validate workspace branding"
    }

    fn explicit_duration(&self) -> Option<Duration> {
        Some(Duration::from_secs(2))
    }
}

/// Task for cross-platform pre-push verification.
struct CrossCheckTask;

impl Task for CrossCheckTask {
    fn name(&self) -> &'static str {
        "cross-check"
    }

    fn description(&self) -> &'static str {
        "Run required-CI cross-platform checks before pushing"
    }

    fn explicit_duration(&self) -> Option<Duration> {
        Some(Duration::from_secs(180))
    }
}

/// Task for man page generation.
struct ManPageTask;

impl Task for ManPageTask {
    fn name(&self) -> &'static str {
        "man-page"
    }

    fn description(&self) -> &'static str {
        "Generate man page from markdown source"
    }

    fn explicit_duration(&self) -> Option<Duration> {
        Some(Duration::from_secs(5))
    }
}

/// Task for drop-in fidelity validation.
struct ValidateTask;

impl Task for ValidateTask {
    fn name(&self) -> &'static str {
        "validate"
    }

    fn description(&self) -> &'static str {
        "Validate drop-in fidelity vs upstream rsync across all transports, then run cross-platform checks"
    }

    fn explicit_duration(&self) -> Option<Duration> {
        Some(Duration::from_secs(60))
    }
}

/// Task for interop validation.
struct InteropTask;

impl Task for InteropTask {
    fn name(&self) -> &'static str {
        "interop"
    }

    fn description(&self) -> &'static str {
        "Validate upstream rsync compatibility"
    }

    fn explicit_duration(&self) -> Option<Duration> {
        Some(Duration::from_secs(60))
    }
}

/// Task for README version validation.
struct ReadmeVersionTask;

impl Task for ReadmeVersionTask {
    fn name(&self) -> &'static str {
        "readme-version"
    }

    fn description(&self) -> &'static str {
        "Validate README version references"
    }

    fn explicit_duration(&self) -> Option<Duration> {
        Some(Duration::from_secs(1))
    }
}

/// Task for the receiver-option propagation gap report.
struct GapReportTask;

impl Task for GapReportTask {
    fn name(&self) -> &'static str {
        "gap-report"
    }

    fn description(&self) -> &'static str {
        "Report receiver-option propagation coverage"
    }

    fn explicit_duration(&self) -> Option<Duration> {
        Some(Duration::from_secs(1))
    }
}

/// Task for release notes management.
struct ReleaseNotesTask;

impl Task for ReleaseNotesTask {
    fn name(&self) -> &'static str {
        "release-notes"
    }

    fn description(&self) -> &'static str {
        "Render, validate, or publish release notes"
    }

    fn explicit_duration(&self) -> Option<Duration> {
        Some(Duration::from_secs(5))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn verify_cli_structure() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parse_branding_json_flag() {
        let cli = Cli::parse_from(["cargo-xtask", "branding", "--json"]);
        match cli.command {
            Command::Branding(args) => assert!(args.json),
            _ => panic!("expected branding command"),
        }
    }

    #[test]
    fn parse_sbom_output_flag() {
        let cli = Cli::parse_from(["cargo-xtask", "sbom", "--output", "custom.json"]);
        match cli.command {
            Command::Sbom(args) => {
                assert_eq!(args.output, Some(PathBuf::from("custom.json")));
            }
            _ => panic!("expected sbom command"),
        }
    }

    #[test]
    fn parse_interop_exit_codes() {
        let cli = Cli::parse_from([
            "cargo-xtask",
            "interop",
            "exit-codes",
            "--regenerate",
            "--version",
            "3.4.1",
        ]);
        match cli.command {
            Command::Interop(args) => match args.command {
                Some(InteropCommand::ExitCodes(common)) => {
                    assert!(common.regenerate);
                    assert_eq!(common.version, Some("3.4.1".to_owned()));
                }
                _ => panic!("expected exit-codes subcommand"),
            },
            _ => panic!("expected interop command"),
        }
    }

    #[test]
    fn parse_interop_behavior() {
        let cli = Cli::parse_from([
            "cargo-xtask",
            "interop",
            "behavior",
            "--version",
            "3.4.1",
            "--scenario",
            "copy_single_file",
            "--verbose",
            "--fail-fast",
        ]);
        match cli.command {
            Command::Interop(args) => match args.command {
                Some(InteropCommand::Behavior(behavior)) => {
                    assert_eq!(behavior.version, Some("3.4.1".to_owned()));
                    assert_eq!(behavior.scenario, Some("copy_single_file".to_owned()));
                    assert!(behavior.verbose);
                    assert!(behavior.fail_fast);
                }
                _ => panic!("expected behavior subcommand"),
            },
            _ => panic!("expected interop command"),
        }
    }

    #[test]
    fn parse_package_tarball_target() {
        let cli = Cli::parse_from([
            "cargo-xtask",
            "package",
            "--tarball",
            "--tarball-target",
            "x86_64-unknown-linux-gnu",
        ]);
        match cli.command {
            Command::Package(args) => {
                assert!(args.tarball);
                assert_eq!(
                    args.tarball_target,
                    Some("x86_64-unknown-linux-gnu".to_owned())
                );
            }
            _ => panic!("expected package command"),
        }
    }

    #[test]
    fn parse_package_deb_variant() {
        let cli = Cli::parse_from(["cargo-xtask", "package", "--deb", "--deb-variant", "focal"]);
        match cli.command {
            Command::Package(args) => {
                assert!(args.deb);
                assert_eq!(args.deb_variant, Some("focal".to_owned()));
            }
            _ => panic!("expected package command"),
        }
    }

    #[test]
    fn parse_release_skip_flags() {
        let cli = Cli::parse_from(["cargo-xtask", "release", "--skip-docs", "--skip-upload"]);
        match cli.command {
            Command::Release(args) => {
                assert!(args.skip_docs);
                assert!(args.skip_upload);
                assert!(!args.skip_packages);
            }
            _ => panic!("expected release command"),
        }
    }

    #[test]
    fn parse_test_options() {
        let cli = Cli::parse_from(["cargo-xtask", "test", "--use-cargo-test"]);
        match cli.command {
            Command::Test(args) => {
                assert!(args.use_cargo_test);
                assert!(!args.install_nextest);
            }
            _ => panic!("expected test command"),
        }
    }

    #[test]
    fn parse_tree_flag_before_command() {
        let cli = Cli::parse_from(["cargo-xtask", "--tree", "package"]);
        assert!(cli.tree);
    }

    #[test]
    fn parse_tree_flag_after_command() {
        let cli = Cli::parse_from(["cargo-xtask", "package", "--tree"]);
        assert!(cli.tree);
    }

    #[test]
    fn command_ext_package_creates_task() {
        let args = PackageArgs {
            deb: true,
            rpm: false,
            tarball: false,
            ..Default::default()
        };
        let task = args.as_task();
        assert_eq!(task.name(), "package");
    }

    #[test]
    fn command_ext_release_creates_task() {
        let args = ReleaseArgs::default();
        let task = args.as_task();
        assert_eq!(task.name(), "release");
    }

    #[test]
    fn parse_benchmark_remote_mode() {
        let cli = Cli::parse_from(["cargo-xtask", "benchmark", "--mode", "remote"]);
        match cli.command {
            Command::Benchmark(args) => {
                assert_eq!(args.mode, BenchmarkMode::Remote);
            }
            _ => panic!("expected benchmark command"),
        }
    }

    #[test]
    fn parse_benchmark_custom_urls() {
        let cli = Cli::parse_from([
            "cargo-xtask",
            "benchmark",
            "--mode",
            "remote",
            "--url",
            "rsync://example.com/test/",
            "--url",
            "rsync://other.com/data/",
        ]);
        match cli.command {
            Command::Benchmark(args) => {
                assert_eq!(args.mode, BenchmarkMode::Remote);
                assert_eq!(args.urls.len(), 2);
                assert_eq!(args.urls[0], "rsync://example.com/test/");
                assert_eq!(args.urls[1], "rsync://other.com/data/");
            }
            _ => panic!("expected benchmark command"),
        }
    }

    #[test]
    fn parse_benchmark_list_mirrors() {
        let cli = Cli::parse_from(["cargo-xtask", "benchmark", "--list-mirrors"]);
        match cli.command {
            Command::Benchmark(args) => {
                assert!(args.list_mirrors);
            }
            _ => panic!("expected benchmark command"),
        }
    }

    #[test]
    fn parse_benchmark_versions() {
        let cli = Cli::parse_from([
            "cargo-xtask",
            "benchmark",
            "--versions",
            "v0.5.2",
            "--versions",
            "v0.5.3",
        ]);
        match cli.command {
            Command::Benchmark(args) => {
                assert_eq!(args.versions.len(), 2);
                assert_eq!(args.versions[0], "v0.5.2");
                assert_eq!(args.versions[1], "v0.5.3");
            }
            _ => panic!("expected benchmark command"),
        }
    }

    #[test]
    fn parse_benchmark_loopback_mode() {
        let cli = Cli::parse_from(["cargo-xtask", "benchmark", "--mode", "loopback"]);
        match cli.command {
            Command::Benchmark(args) => {
                assert_eq!(args.mode, BenchmarkMode::Loopback);
                assert_eq!(args.data_profile, DataProfile::Medium);
            }
            _ => panic!("expected benchmark command"),
        }
    }

    #[test]
    fn parse_benchmark_loopback_with_profile() {
        let cli = Cli::parse_from([
            "cargo-xtask",
            "benchmark",
            "--mode",
            "loopback",
            "--data-profile",
            "small",
        ]);
        match cli.command {
            Command::Benchmark(args) => {
                assert_eq!(args.mode, BenchmarkMode::Loopback);
                assert_eq!(args.data_profile, DataProfile::Small);
            }
            _ => panic!("expected benchmark command"),
        }
    }

    #[test]
    fn parse_release_notes_render() {
        let cli = Cli::parse_from([
            "cargo-xtask",
            "release-notes",
            "render",
            "--version",
            "0.7.0",
            "--output",
            "notes.md",
        ]);
        match cli.command {
            Command::ReleaseNotes(args) => match args.command {
                ReleaseNotesSubcommand::Render(render) => {
                    assert_eq!(render.version.as_deref(), Some("0.7.0"));
                    assert_eq!(render.output, Some(std::path::PathBuf::from("notes.md")),);
                }
                _ => panic!("expected render subcommand"),
            },
            _ => panic!("expected release-notes command"),
        }
    }

    #[test]
    fn parse_release_notes_render_defaults() {
        let cli = Cli::parse_from(["cargo-xtask", "release-notes", "render"]);
        match cli.command {
            Command::ReleaseNotes(args) => match args.command {
                ReleaseNotesSubcommand::Render(render) => {
                    assert!(render.version.is_none());
                    assert!(render.output.is_none());
                }
                _ => panic!("expected render subcommand"),
            },
            _ => panic!("expected release-notes command"),
        }
    }

    #[test]
    fn parse_release_notes_validate() {
        let cli = Cli::parse_from([
            "cargo-xtask",
            "release-notes",
            "validate",
            "--body",
            "release.md",
        ]);
        match cli.command {
            Command::ReleaseNotes(args) => match args.command {
                ReleaseNotesSubcommand::Validate(validate) => {
                    assert_eq!(validate.body, Some(std::path::PathBuf::from("release.md")),);
                }
                _ => panic!("expected validate subcommand"),
            },
            _ => panic!("expected release-notes command"),
        }
    }

    #[test]
    fn parse_release_notes_publish() {
        let cli = Cli::parse_from([
            "cargo-xtask",
            "release-notes",
            "publish",
            "--tag",
            "v0.7.0",
            "--body-file",
            "notes.md",
            "--draft",
        ]);
        match cli.command {
            Command::ReleaseNotes(args) => match args.command {
                ReleaseNotesSubcommand::Publish(publish) => {
                    assert_eq!(publish.tag, "v0.7.0");
                    assert_eq!(publish.body_file, std::path::PathBuf::from("notes.md"));
                    assert!(publish.draft);
                }
                _ => panic!("expected publish subcommand"),
            },
            _ => panic!("expected release-notes command"),
        }
    }

    #[test]
    fn parse_release_notes_publish_no_draft() {
        let cli = Cli::parse_from([
            "cargo-xtask",
            "release-notes",
            "publish",
            "--tag",
            "v0.8.0",
            "--body-file",
            "body.md",
        ]);
        match cli.command {
            Command::ReleaseNotes(args) => match args.command {
                ReleaseNotesSubcommand::Publish(publish) => {
                    assert_eq!(publish.tag, "v0.8.0");
                    assert_eq!(publish.body_file, std::path::PathBuf::from("body.md"));
                    assert!(!publish.draft);
                }
                _ => panic!("expected publish subcommand"),
            },
            _ => panic!("expected release-notes command"),
        }
    }
}
