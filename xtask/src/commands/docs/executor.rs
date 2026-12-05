use super::cli::DocsOptions;
use super::validation;
use crate::error::{TaskError, TaskResult};
use crate::util::run_cargo_tool;
use cargo_metadata::{MetadataCommand, Package, Target, TargetKind};
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::Path;

/// Executes the `docs` command.
///
/// With `static_only`, only the document checks run: they need no compiled
/// crate, so CI can run them on documentation-only changes.
pub fn execute(workspace: &Path, options: DocsOptions) -> TaskResult<()> {
    if !options.static_only {
        build_and_test(workspace, options.open)?;
    }

    if options.validate || options.static_only {
        println!("Validating documentation");
        validation::validate_documents(workspace)?;
    }

    Ok(())
}

fn build_and_test(workspace: &Path, open: bool) -> TaskResult<()> {
    println!("Building API documentation");
    let mut doc_args = vec![
        OsString::from("doc"),
        OsString::from("--workspace"),
        OsString::from("--no-deps"),
        OsString::from("--locked"),
    ];
    if open {
        doc_args.push(OsString::from("--open"));
    }

    run_cargo_tool(
        workspace,
        doc_args,
        "cargo doc",
        "ensure the Rust toolchain is installed",
    )?;

    println!("Running doctests");
    let packages = library_packages(workspace)?;
    if packages.is_empty() {
        println!("Skipping doctests; no library targets were found in the workspace");
    } else {
        let mut test_args = vec![
            OsString::from("test"),
            OsString::from("--doc"),
            OsString::from("--locked"),
        ];

        for package in &packages {
            test_args.push(OsString::from("--package"));
            test_args.push(OsString::from(package));
        }

        run_cargo_tool(
            workspace,
            test_args,
            "cargo test --doc",
            "ensure the Rust toolchain is installed",
        )?;
    }

    Ok(())
}

/// Crates excluded from doctests due to name conflicts with std::core or other issues.
const DOCTEST_EXCLUDED_CRATES: &[&str] = &[
    // The "core" crate name shadows std::core, causing thiserror's derive macros
    // to fail when they generate code referencing core::fmt and core::write!.
    "core",
];

fn library_packages(workspace: &Path) -> TaskResult<Vec<String>> {
    let mut command = MetadataCommand::new();
    command.current_dir(workspace);
    let metadata = command.exec().map_err(|error| {
        TaskError::Metadata(format!("failed to load workspace metadata: {error}"))
    })?;

    let members: HashSet<_> = metadata.workspace_members.into_iter().collect();
    let mut packages: Vec<_> = metadata
        .packages
        .into_iter()
        .filter(|package| members.contains(&package.id))
        .filter(has_library_target)
        .filter(|package| {
            !DOCTEST_EXCLUDED_CRATES
                .iter()
                .any(|name| package.name == *name)
        })
        .map(|package| package.name.to_string())
        .collect();

    packages.sort();
    packages.dedup();

    Ok(packages)
}

fn has_library_target(package: &Package) -> bool {
    package.targets.iter().any(target_has_library_kind)
}

fn target_has_library_kind(target: &Target) -> bool {
    target.kind.iter().any(is_library_kind)
}

fn is_library_kind(kind: &TargetKind) -> bool {
    matches!(
        kind,
        TargetKind::Lib
            | TargetKind::ProcMacro
            | TargetKind::RLib
            | TargetKind::DyLib
            | TargetKind::CDyLib
            | TargetKind::StaticLib
    )
}

#[cfg(test)]
mod tests {
    use super::{execute, is_library_kind};
    use crate::commands::docs::DocsOptions;
    use crate::error::TaskError;
    use crate::test_support;
    use cargo_metadata::TargetKind;
    use std::fs;

    /// The static mode must reach the document checks without running any
    /// cargo build: in this workspace `cargo doc` would fail first with a
    /// tool error, so only a skipped build yields the validation failure.
    #[test]
    fn static_only_runs_the_document_checks_without_building() {
        let workspace = tempfile::tempdir().expect("tempdir");
        fs::create_dir(workspace.path().join("docs")).expect("docs dir");
        fs::write(
            workspace.path().join("Cargo.toml"),
            test_support::manifest_snippet(),
        )
        .expect("manifest");
        fs::write(workspace.path().join("README.md"), "placeholder").expect("readme");
        fs::write(
            workspace.path().join("docs/feature_matrix.md"),
            "placeholder",
        )
        .expect("feature matrix");

        let options = DocsOptions {
            static_only: true,
            ..DocsOptions::default()
        };
        match execute(workspace.path(), options) {
            Err(TaskError::Validation(message)) => assert!(message.contains("README.md")),
            other => panic!("expected a document validation failure, got {other:?}"),
        }
    }

    #[test]
    fn detects_library_kinds() {
        assert!(is_library_kind(&TargetKind::Lib));
        assert!(is_library_kind(&TargetKind::ProcMacro));
        assert!(is_library_kind(&TargetKind::StaticLib));
        assert!(!is_library_kind(&TargetKind::Bin));
        assert!(!is_library_kind(&TargetKind::Example));
    }
}
