//! Golden file management for exit codes.

use super::runner::ScenarioResult;
use crate::error::{TaskError, TaskResult};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The exit code a golden file expects for one scenario.
///
/// Usually a single code. A set is for a scenario whose upstream code is
/// decided by a race inside upstream itself, so either value is genuine
/// upstream behaviour.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ExpectedExit {
    /// Exactly this code.
    Exact(i32),
    /// Any one of these codes.
    AnyOf(Vec<i32>),
}

impl ExpectedExit {
    /// Whether `code` satisfies this expectation.
    pub fn matches(&self, code: i32) -> bool {
        match self {
            Self::Exact(expected) => *expected == code,
            Self::AnyOf(codes) => codes.contains(&code),
        }
    }
}

impl std::fmt::Display for ExpectedExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exact(code) => write!(f, "{code}"),
            Self::AnyOf(codes) => write!(f, "one of {codes:?}"),
        }
    }
}

/// Golden file data structure: maps scenario names to expected exit codes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoldenData {
    /// Version of upstream rsync this golden file represents.
    pub version: String,
    /// Map of scenario name -> expected exit code.
    pub exit_codes: HashMap<String, ExpectedExit>,
}

impl GoldenData {
    /// Create a new golden data structure for a specific version.
    pub fn new(version: String) -> Self {
        Self {
            version,
            exit_codes: HashMap::new(),
        }
    }

    /// Add a scenario result to the golden data.
    pub fn add_result(&mut self, result: &ScenarioResult) {
        self.exit_codes.insert(
            result.scenario_name.clone(),
            ExpectedExit::Exact(result.actual_exit_code),
        );
    }

    /// Get the expected exit code for a scenario.
    pub fn expected_exit(&self, scenario_name: &str) -> Option<&ExpectedExit> {
        self.exit_codes.get(scenario_name)
    }
}

/// Get the path to a golden file for a specific upstream version.
pub fn golden_file_path(workspace: &Path, version: &str) -> PathBuf {
    workspace.join(format!("tests/interop/exit_codes/golden-{}.toml", version))
}

/// Load golden data from a file.
pub fn load_golden(workspace: &Path, version: &str) -> TaskResult<GoldenData> {
    let path = golden_file_path(workspace, version);

    if !path.exists() {
        return Err(TaskError::Metadata(format!(
            "Golden file not found for version {}: {}\nRun with --regenerate to create it.",
            version,
            path.display()
        )));
    }

    let content = std::fs::read_to_string(&path).map_err(|e| {
        TaskError::Io(std::io::Error::new(
            e.kind(),
            format!("Failed to read golden file {}: {}", path.display(), e),
        ))
    })?;

    let golden: GoldenData = toml::from_str(&content).map_err(|e| {
        TaskError::Metadata(format!(
            "Failed to parse golden file {}: {}",
            path.display(),
            e
        ))
    })?;

    Ok(golden)
}

/// Save golden data to a file.
pub fn save_golden(workspace: &Path, golden: &GoldenData) -> TaskResult<()> {
    let path = golden_file_path(workspace, &golden.version);

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let content = toml::to_string_pretty(golden)
        .map_err(|e| TaskError::Metadata(format!("Failed to serialize golden data: {}", e)))?;

    std::fs::write(&path, content).map_err(|e| {
        TaskError::Io(std::io::Error::new(
            e.kind(),
            format!("Failed to write golden file {}: {}", path.display(), e),
        ))
    })?;

    eprintln!("[golden] Wrote golden file: {}", path.display());
    Ok(())
}

/// Generate golden data from scenario results.
pub fn generate_golden(version: String, results: &[ScenarioResult]) -> GoldenData {
    let mut golden = GoldenData::new(version);

    for result in results {
        golden.add_result(result);
    }

    golden
}

/// Validate scenario results against golden data.
pub fn validate_against_golden(results: &[ScenarioResult], golden: &GoldenData) -> Vec<String> {
    let mut errors = Vec::new();

    for result in results {
        match golden.expected_exit(&result.scenario_name) {
            Some(expected) => {
                if !expected.matches(result.actual_exit_code) {
                    errors.push(format!(
                        "Scenario '{}': expected exit code {}, got {}",
                        result.scenario_name, expected, result.actual_exit_code
                    ));
                }
            }
            None => {
                errors.push(format!(
                    "Scenario '{}' not found in golden file for version {}",
                    result.scenario_name, golden.version
                ));
            }
        }
    }

    errors
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A raced upstream code is recorded as a set: each listed code passes
    /// and any other still fails, so the set never turns into a waiver.
    #[test]
    fn a_code_set_accepts_only_its_members() {
        let golden: GoldenData =
            toml::from_str("version = \"3.1.3\"\n[exit_codes]\nexact = 1\nraced = [12, 14]\n")
                .expect("parse golden");
        let result = |name: &str, code| ScenarioResult {
            scenario_name: name.to_string(),
            actual_exit_code: code,
            expected_exit_code: code,
            passed: true,
        };

        for code in [12, 14] {
            assert!(validate_against_golden(&[result("raced", code)], &golden).is_empty());
        }
        let errors = validate_against_golden(&[result("raced", 23), result("exact", 2)], &golden);
        assert_eq!(
            errors,
            [
                "Scenario 'raced': expected exit code one of [12, 14], got 23",
                "Scenario 'exact': expected exit code 1, got 2",
            ]
        );
    }
}
