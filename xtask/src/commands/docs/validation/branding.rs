use super::{ensure_contains, read_file};
use crate::error::TaskResult;
use crate::workspace::WorkspaceBranding;
use std::path::{Path, PathBuf};

pub(super) fn validate_branding_documents(
    workspace: &Path,
    branding: &WorkspaceBranding,
    failures: &mut Vec<String>,
) -> TaskResult<()> {
    let docs_dir = workspace.join("docs");

    let checks = [
        DocumentCheck::new(
            workspace.join("README.md"),
            [
                (
                    branding.rust_version.as_str(),
                    "Rust-branded version string",
                ),
                (branding.client_bin.as_str(), "client binary name"),
                (branding.daemon_bin.as_str(), "daemon binary name"),
                (branding.source.as_str(), "source repository URL"),
            ],
        ),
        DocumentCheck::new(
            docs_dir.join("feature_matrix.md"),
            [(branding.client_bin.as_str(), "client binary name")],
        ),
    ];

    for check in &checks {
        let contents = read_file(&check.path)?;
        for requirement in &check.requirements {
            ensure_contains(
                workspace,
                failures,
                &check.path,
                &contents,
                requirement.fragment,
                requirement.description,
            );
        }
    }

    validate_cross_compile_sections(workspace, branding, failures)?;

    Ok(())
}

struct DocumentCheck<'a> {
    path: PathBuf,
    requirements: Vec<DocumentRequirement<'a>>,
}

impl<'a> DocumentCheck<'a> {
    fn new(path: PathBuf, requirements: impl IntoIterator<Item = (&'a str, &'static str)>) -> Self {
        Self {
            path,
            requirements: requirements
                .into_iter()
                .map(|(fragment, description)| DocumentRequirement {
                    fragment,
                    description,
                })
                .collect(),
        }
    }
}

struct DocumentRequirement<'a> {
    fragment: &'a str,
    description: &'static str,
}

fn validate_cross_compile_sections(
    workspace: &Path,
    branding: &WorkspaceBranding,
    failures: &mut Vec<String>,
) -> TaskResult<()> {
    let docs = [workspace.join("docs").join("feature_matrix.md")];

    for path in &docs {
        let contents = read_file(path)?;
        for (os, archs) in &branding.cross_compile {
            let formatted = format!("{} ({})", display_os_name(os), archs.join(", "));
            ensure_contains(
                workspace,
                failures,
                path,
                &contents,
                &formatted,
                "cross-compilation target listing",
            );
        }

        if contents.contains("Windows (x86,") || contents.contains("Windows (aarch64") {
            let display_path = path.strip_prefix(workspace).map_or_else(
                |_| path.display().to_string(),
                |relative| relative.display().to_string(),
            );
            failures.push(format!(
                "{display_path}: references disabled Windows cross-compilation targets"
            ));
        }
    }

    Ok(())
}

fn display_os_name(os: &str) -> &str {
    match os {
        "linux" => "Linux",
        "macos" => "macOS",
        "windows" => "Windows",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support;
    use crate::workspace::load_workspace_branding;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn validate_branding_documents_reports_missing_content() {
        let unique_suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let workspace = std::env::temp_dir().join(format!("xtask_docs_validate_{unique_suffix}"));
        if workspace.exists() {
            fs::remove_dir_all(&workspace).expect("cleanup stale workspace");
        }
        fs::create_dir(&workspace).expect("create workspace");
        fs::create_dir(workspace.join("docs")).expect("create docs directory");

        let manifest = test_support::manifest_snippet();
        fs::write(workspace.join("Cargo.toml"), manifest).expect("write manifest");
        fs::write(workspace.join("README.md"), "placeholder").expect("write README");
        fs::write(
            workspace.join("docs").join("feature_matrix.md"),
            "placeholder",
        )
        .expect("write feature matrix");

        let branding = load_workspace_branding(&workspace).expect("load branding");
        let mut failures = Vec::new();
        validate_branding_documents(&workspace, &branding, &mut failures)
            .expect("validation should complete");

        assert!(failures.iter().any(|message| message.contains("README.md")));
        assert!(
            failures
                .iter()
                .any(|message| message.contains("feature_matrix.md"))
        );

        fs::remove_dir_all(&workspace).expect("cleanup workspace");
    }
}
