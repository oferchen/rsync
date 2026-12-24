use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use super::super::{
    CopyOutcome, DestinationSpec, LocalCopyArgumentError, LocalCopyError, LocalCopyOptions,
    SourceSpec, copy_sources, operand_is_remote,
};
use super::{LocalCopyExecution, LocalCopyRecordHandler, LocalCopyReport, LocalCopySummary};

/// Plan describing a local filesystem copy.
///
/// Instances are constructed from CLI-style operands using
/// [`LocalCopyPlan::from_operands`]. Execution copies regular files, directories,
/// and symbolic links while preserving permissions, timestamps, and
/// optional ownership metadata.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalCopyPlan {
    pub(super) sources: Vec<SourceSpec>,
    /// How often each entry of `sources` was given. Upstream counts every
    /// operand toward `file_total` (flist.c:3060) although only one copy of a
    /// repeated name is transferred.
    pub(super) occurrences: Vec<usize>,
    /// The index into `sources` of every source operand, in the order given.
    /// Upstream stats and reports each operand as it reaches it
    /// (flist.c:2948-2977), a repeated one included.
    pub(super) operand_order: Vec<usize>,
    pub(super) destination: DestinationSpec,
    /// The source argument of a `--files-from` list that names no entry.
    /// `Some` is the only state in which `sources` is empty.
    pub(super) empty_list_base: Option<PathBuf>,
}

impl LocalCopyPlan {
    /// Constructs the plan of a `--files-from` list that names no entry.
    ///
    /// Nothing is transferred, and `base` is never a source: it is only the
    /// directory the entries would have been resolved from. Both it and the
    /// destination are still checked, and a destination directory is still
    /// created, as for any other list.
    ///
    /// upstream: `flist.c:2799-2821` `send_file_list()` enters `argv[0]` and
    /// reads the list to its end; `main.c:1248` `do_server_recv()` then runs
    /// `get_local_name()` on the empty file list.
    ///
    /// # Errors
    ///
    /// An empty or remote destination operand is reported via
    /// [`crate::local_copy::LocalCopyErrorKind::InvalidArgument`].
    pub fn from_empty_file_list(
        base: &OsStr,
        destination: &OsString,
    ) -> Result<Self, LocalCopyError> {
        Ok(Self {
            sources: Vec::new(),
            occurrences: Vec::new(),
            operand_order: Vec::new(),
            destination: parse_destination(destination)?,
            empty_list_base: Some(PathBuf::from(base)),
        })
    }

    /// Constructs a plan from CLI-style operands, with `--relative` off.
    ///
    /// Use [`Self::from_operands_with_relative`] when the flag is known; it is
    /// the operand rule at `flist.c:2835-2842` that reads it.
    ///
    /// The operands must contain at least one source and a destination. A
    /// trailing path separator on a source operand mirrors upstream rsync's
    /// behaviour of copying the directory *contents* rather than the directory
    /// itself. Remote operands such as `host::module`, `host:/path`, or
    /// `rsync://server/module` are rejected with
    /// [`LocalCopyArgumentError::RemoteOperandUnsupported`] so callers receive a
    /// deterministic diagnostic explaining that this build only supports local
    /// filesystem copies.
    ///
    /// # Errors
    ///
    /// Returns [`crate::local_copy::LocalCopyErrorKind::MissingSourceOperands`] when fewer than two
    /// operands are supplied. Empty operands and invalid destination states are
    /// reported via [`crate::local_copy::LocalCopyErrorKind::InvalidArgument`].
    ///
    /// # Examples
    ///
    /// ```
    /// use engine::local_copy::LocalCopyPlan;
    /// use std::ffi::OsString;
    ///
    /// let operands = vec![OsString::from("src"), OsString::from("dst")];
    /// let plan = LocalCopyPlan::from_operands(&operands).expect("plan succeeds");
    /// assert_eq!(plan.destination(), std::path::Path::new("dst"));
    /// ```
    pub fn from_operands(operands: &[OsString]) -> Result<Self, LocalCopyError> {
        Self::from_operands_with_relative(operands, false)
    }

    /// [`Self::from_operands`] with `--relative` known.
    ///
    /// The flag scopes one operand rule: upstream's trailing-`..` DOTDIR
    /// append (`flist.c:2835-2842`) sits in the arm `--relative` short-circuits
    /// past (`flist.c:2821-2823`). See
    /// `operands::operand_ends_in_parent_dir`, which carries the full citation.
    ///
    /// # Errors
    ///
    /// As [`Self::from_operands`].
    pub fn from_operands_with_relative(
        operands: &[OsString],
        relative_paths: bool,
    ) -> Result<Self, LocalCopyError> {
        if operands.len() < 2 {
            return Err(LocalCopyError::missing_operands());
        }

        // upstream: flist.c:3605-3635 - flist_sort_and_clean() deduplicates
        // entries with identical paths via FLAG_DUPLICATE, keeping only the
        // first occurrence. We deduplicate source operands here to prevent
        // the same directory or file from being processed multiple times.
        // `a/` and `a` are two entries, `.` and `a`, so neither repeats the
        // other (flist.c:2837-2845). Under --relative both are named `a`.
        let all_sources: Vec<SourceSpec> = operands[..operands.len() - 1]
            .iter()
            .map(|operand| SourceSpec::from_operand(operand, relative_paths))
            .collect::<Result<_, _>>()?;
        let mut index_of = HashMap::with_capacity(all_sources.len());
        let mut sources = Vec::with_capacity(all_sources.len());
        let mut occurrences: Vec<usize> = Vec::with_capacity(all_sources.len());
        let mut operand_order: Vec<usize> = Vec::with_capacity(all_sources.len());
        for source in all_sources {
            let names_contents = source.copy_contents() && !relative_paths;
            match index_of.entry((source.path().to_path_buf(), names_contents)) {
                Entry::Occupied(slot) => {
                    occurrences[*slot.get()] += 1;
                    operand_order.push(*slot.get());
                }
                Entry::Vacant(slot) => {
                    operand_order.push(sources.len());
                    slot.insert(sources.len());
                    sources.push(source);
                    occurrences.push(1);
                }
            }
        }

        if sources.is_empty() {
            return Err(LocalCopyError::invalid_argument(
                LocalCopyArgumentError::EmptySourceOperand,
            ));
        }

        let destination = parse_destination(&operands[operands.len() - 1])?;

        Ok(Self {
            sources,
            occurrences,
            operand_order,
            destination,
            empty_list_base: None,
        })
    }

    /// The source argument of a `--files-from` list that names no entry, or
    /// `None` when the plan has sources.
    #[must_use]
    pub(crate) fn empty_list_base(&self) -> Option<&Path> {
        self.empty_list_base.as_deref()
    }

    /// Returns the planned source operands.
    #[must_use]
    pub(crate) fn sources(&self) -> &[SourceSpec] {
        &self.sources
    }

    /// Returns how often each entry of [`Self::sources`] was given.
    #[must_use]
    pub(crate) fn source_occurrences(&self) -> &[usize] {
        &self.occurrences
    }

    /// Returns the index into [`Self::sources`] of every source operand, in
    /// the order given, a repeated operand once per occurrence.
    #[must_use]
    pub(crate) fn operand_order(&self) -> &[usize] {
        &self.operand_order
    }

    /// Returns the planned destination path.
    #[must_use]
    pub fn destination(&self) -> &Path {
        self.destination.path()
    }

    /// Returns the full destination specification including trailing-slash semantics.
    pub(in crate::local_copy) const fn destination_spec(&self) -> &DestinationSpec {
        &self.destination
    }

    /// Executes the planned copy.
    ///
    /// # Errors
    ///
    /// Reports [`LocalCopyError`] variants when operand validation fails or I/O
    /// operations encounter errors.
    pub fn execute(&self) -> Result<LocalCopySummary, LocalCopyError> {
        self.execute_with_options(LocalCopyExecution::Apply, LocalCopyOptions::default())
    }

    /// Executes the planned copy using the requested execution mode.
    ///
    /// When [`LocalCopyExecution::DryRun`] is selected the filesystem is left
    /// untouched while operand validation and readability checks still occur.
    pub fn execute_with(
        &self,
        mode: LocalCopyExecution,
    ) -> Result<LocalCopySummary, LocalCopyError> {
        self.execute_with_options(mode, LocalCopyOptions::default())
    }

    /// Executes the planned copy with additional behavioural options.
    pub fn execute_with_options(
        &self,
        mode: LocalCopyExecution,
        options: LocalCopyOptions,
    ) -> Result<LocalCopySummary, LocalCopyError> {
        self.execute_with_options_and_handler(mode, options, None)
    }

    /// Executes the planned copy and returns a detailed report of performed actions.
    pub fn execute_with_report(
        &self,
        mode: LocalCopyExecution,
        options: LocalCopyOptions,
    ) -> Result<LocalCopyReport, LocalCopyError> {
        self.execute_with_report_and_handler(mode, options, None)
    }

    /// Executes the planned copy while routing records to the supplied handler.
    pub fn execute_with_options_and_handler(
        &self,
        mode: LocalCopyExecution,
        options: LocalCopyOptions,
        handler: Option<&mut dyn LocalCopyRecordHandler>,
    ) -> Result<LocalCopySummary, LocalCopyError> {
        copy_sources(self, mode, options, handler).map(CopyOutcome::into_summary)
    }

    /// Executes the planned copy, returning a detailed report and notifying the handler.
    pub fn execute_with_report_and_handler(
        &self,
        mode: LocalCopyExecution,
        options: LocalCopyOptions,
        handler: Option<&mut dyn LocalCopyRecordHandler>,
    ) -> Result<LocalCopyReport, LocalCopyError> {
        copy_sources(self, mode, options, handler).map(|outcome| {
            let (_summary, report) = outcome.into_summary_and_report();
            report
        })
    }
}

/// Validates the destination operand and splits off its trailing-slash intent.
fn parse_destination(operand: &OsString) -> Result<DestinationSpec, LocalCopyError> {
    if operand.is_empty() {
        return Err(LocalCopyError::invalid_argument(
            LocalCopyArgumentError::EmptyDestinationOperand,
        ));
    }
    if operand_is_remote(operand.as_os_str()) {
        return Err(LocalCopyError::invalid_argument(
            LocalCopyArgumentError::RemoteOperandUnsupported,
        ));
    }
    Ok(DestinationSpec::from_operand(operand))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn from_operands_single_source() {
        let operands = vec![OsString::from("src"), OsString::from("dst")];
        let plan = LocalCopyPlan::from_operands(&operands).unwrap();
        assert_eq!(plan.sources().len(), 1);
        assert_eq!(plan.destination(), Path::new("dst"));
    }

    #[test]
    fn from_operands_multiple_sources() {
        let operands = vec![
            OsString::from("src1"),
            OsString::from("src2"),
            OsString::from("dst"),
        ];
        let plan = LocalCopyPlan::from_operands(&operands).unwrap();
        assert_eq!(plan.sources().len(), 2);
    }

    #[test]
    fn from_operands_fewer_than_two_fails() {
        let operands = vec![OsString::from("only_one")];
        let result = LocalCopyPlan::from_operands(&operands);
        assert!(result.is_err());
    }

    #[test]
    fn from_operands_empty_fails() {
        let operands: Vec<OsString> = vec![];
        let result = LocalCopyPlan::from_operands(&operands);
        assert!(result.is_err());
    }

    #[test]
    fn from_operands_empty_destination_fails() {
        let operands = vec![OsString::from("src"), OsString::from("")];
        let result = LocalCopyPlan::from_operands(&operands);
        assert!(result.is_err());
    }

    #[test]
    fn from_operands_absolute_paths() {
        let operands = vec![OsString::from("/tmp/src"), OsString::from("/tmp/dst")];
        let plan = LocalCopyPlan::from_operands(&operands).unwrap();
        assert_eq!(plan.destination(), Path::new("/tmp/dst"));
    }

    #[test]
    fn from_operands_remote_destination_fails() {
        let operands = vec![OsString::from("src"), OsString::from("host::module")];
        let result = LocalCopyPlan::from_operands(&operands);
        assert!(result.is_err());
    }

    #[test]
    fn from_operands_rsync_url_destination_fails() {
        let operands = vec![
            OsString::from("src"),
            OsString::from("rsync://server/module"),
        ];
        let result = LocalCopyPlan::from_operands(&operands);
        assert!(result.is_err());
    }

    #[test]
    fn from_operands_ssh_style_destination_fails() {
        let operands = vec![OsString::from("src"), OsString::from("host:/path")];
        let result = LocalCopyPlan::from_operands(&operands);
        assert!(result.is_err());
    }

    #[test]
    fn destination_returns_correct_path() {
        let operands = vec![OsString::from("source"), OsString::from("dest_dir")];
        let plan = LocalCopyPlan::from_operands(&operands).unwrap();
        assert_eq!(plan.destination(), Path::new("dest_dir"));
    }

    #[test]
    fn sources_returns_all_sources() {
        let operands = vec![
            OsString::from("a"),
            OsString::from("b"),
            OsString::from("c"),
            OsString::from("dest"),
        ];
        let plan = LocalCopyPlan::from_operands(&operands).unwrap();
        assert_eq!(plan.sources().len(), 3);
    }

    #[test]
    fn plan_is_clone() {
        let operands = vec![OsString::from("src"), OsString::from("dst")];
        let plan = LocalCopyPlan::from_operands(&operands).unwrap();
        let cloned = plan.clone();
        assert_eq!(plan, cloned);
    }

    #[test]
    fn plan_is_eq() {
        let operands = vec![OsString::from("src"), OsString::from("dst")];
        let plan1 = LocalCopyPlan::from_operands(&operands).unwrap();
        let plan2 = LocalCopyPlan::from_operands(&operands).unwrap();
        assert_eq!(plan1, plan2);
    }

    #[test]
    fn plan_debug_format() {
        let operands = vec![OsString::from("src"), OsString::from("dst")];
        let plan = LocalCopyPlan::from_operands(&operands).unwrap();
        let debug = format!("{plan:?}");
        assert!(debug.contains("LocalCopyPlan"));
    }

    /// upstream: flist.c:3605-3635 - flist_sort_and_clean() marks duplicate
    /// entries with FLAG_DUPLICATE. Passing the same source operand multiple
    /// times must not produce duplicate entries in the plan.
    #[test]
    fn from_operands_deduplicates_identical_sources() {
        let operands = vec![
            OsString::from("src"),
            OsString::from("src"),
            OsString::from("src"),
            OsString::from("dst"),
        ];
        let plan = LocalCopyPlan::from_operands(&operands).unwrap();
        assert_eq!(plan.sources().len(), 1);
        assert_eq!(plan.source_occurrences(), [3]);
    }

    #[test]
    fn from_operands_deduplicates_trailing_slash_sources() {
        let operands = vec![
            OsString::from("dir/"),
            OsString::from("dir/"),
            OsString::from("dir/"),
            OsString::from("dir/"),
            OsString::from("dir/"),
            OsString::from("dst"),
        ];
        let plan = LocalCopyPlan::from_operands(&operands).unwrap();
        assert_eq!(plan.sources().len(), 1);
        assert!(plan.sources()[0].copy_contents());
    }

    #[test]
    fn from_operands_preserves_distinct_sources() {
        let operands = vec![
            OsString::from("src1"),
            OsString::from("src2"),
            OsString::from("src1"),
            OsString::from("src3"),
            OsString::from("src2"),
            OsString::from("dst"),
        ];
        let plan = LocalCopyPlan::from_operands(&operands).unwrap();
        assert_eq!(plan.sources().len(), 3);
        assert_eq!(plan.sources()[0].path(), Path::new("src1"));
        assert_eq!(plan.sources()[1].path(), Path::new("src2"));
        assert_eq!(plan.sources()[2].path(), Path::new("src3"));
    }

    /// upstream: flist.c:2948-2977 - send_file_list() stats and reports every
    /// operand as it reaches it, so a repeated operand keeps its place in the
    /// command line even though only one copy of it is transferred.
    #[test]
    fn from_operands_keeps_the_command_line_order_of_repeated_sources() {
        let operands = vec![
            OsString::from("src1"),
            OsString::from("src2"),
            OsString::from("src1"),
            OsString::from("src3"),
            OsString::from("src2"),
            OsString::from("dst"),
        ];
        let plan = LocalCopyPlan::from_operands(&operands).unwrap();
        assert_eq!(plan.operand_order(), [0, 1, 0, 2, 1]);
        assert_eq!(plan.source_occurrences(), [2, 2, 1]);
    }

    /// upstream: flist.c:2837-2845 - `src/` becomes the entry `.` and `src` the
    /// entry `src`, so flist_sort_and_clean() (flist.c:3600-3637) merges
    /// neither into the other. Dropping one leaves its files out of the copy
    /// without an error.
    #[test]
    fn from_operands_keeps_a_directory_and_its_contents_apart() {
        let operands = ["src/", "src", "src/", "src/.", "dst"].map(OsString::from);
        let plan = LocalCopyPlan::from_operands(&operands).unwrap();
        let contents: Vec<bool> = plan
            .sources()
            .iter()
            .map(SourceSpec::copy_contents)
            .collect();
        assert_eq!(contents, [true, false]);
        assert_eq!(plan.operand_order(), [0, 1, 0, 0]);
        assert_eq!(plan.source_occurrences(), [3, 1]);
    }

    /// Two sources postpone the delete sweep under --relative, so `src/ src`
    /// must stay the one source that upstream's file list makes of it.
    ///
    /// upstream: flist.c:2822-2830 keeps the name of an operand under
    /// --relative, and flist.c:3600-3637 merges equal names.
    #[test]
    fn relative_operands_that_differ_in_the_slash_are_one_source() {
        for operands in [["src/", "src", "dst"], ["src", "src/", "dst"]] {
            let operands = operands.map(OsString::from);
            let plan = LocalCopyPlan::from_operands_with_relative(&operands, true).unwrap();
            assert_eq!(plan.sources().len(), 1);
            assert_eq!(plan.source_occurrences(), [2]);
        }
    }
}
