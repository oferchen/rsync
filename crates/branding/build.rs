//! Compile-time branding and build-provenance constants.
//!
//! Resolves the build revision - `OC_RSYNC_BUILD_OVERRIDE` first so packagers
//! and reproducible builds can pin it, then `git describe`, then a fallback -
//! and reads the workspace `Cargo.toml` for the branding metadata the binary
//! reports in `--version`. The workspace root is found by walking up from the
//! crate to the first `Cargo.toml` with a `[workspace]` table, so a tree
//! without `.git` (a release tarball, vendored sources, a container that does
//! not mount the repository's git directory) still builds; git only supplies
//! the optional revision stamp.
//!
//! Every input is registered with `cargo:rerun-if-changed` /
//! `cargo:rerun-if-env-changed`, because a stale revision baked into a cached
//! artifact is worse than a slower build: it misattributes bug reports.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

use toml::Table;

#[path = "build_support/workspace_root.rs"]
mod workspace_root;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));

    println!("cargo:rerun-if-env-changed=CARGO_WORKSPACE_DIR");
    println!("cargo:rerun-if-env-changed=CARGO_MANIFEST_DIR");
    println!("cargo:rerun-if-env-changed=OC_RSYNC_BUILD_OVERRIDE");

    if let Some(git_dir) = git_directory(&manifest_dir) {
        emit_rerun_if_exists(&git_dir.join("HEAD"));
        emit_rerun_if_exists(&git_dir.join("refs/heads"));
        emit_rerun_if_exists(&git_dir.join("refs/remotes"));
        emit_rerun_if_exists(&git_dir.join("packed-refs"));
    }

    let workspace_root = workspace_root::find_workspace_root(&manifest_dir).unwrap_or_else(|| {
        panic!(
            "no Cargo.toml with a [workspace] table at or above {}",
            manifest_dir.display()
        )
    });
    emit_rerun_if_exists(&workspace_root.join("Cargo.toml"));

    let metadata = load_workspace_metadata(&workspace_root);
    metadata.validate(&workspace_root.join("Cargo.toml"));

    let build_revision = determine_build_revision(&manifest_dir);

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let dest = out_dir.join("workspace_generated.rs");

    fs::write(&dest, metadata.render(&build_revision, &workspace_root))
        .unwrap_or_else(|err| panic!("failed to write {}: {err}", dest.display()));
}

fn determine_build_revision(manifest_dir: &Path) -> String {
    if let Ok(override_revision) = env::var("OC_RSYNC_BUILD_OVERRIDE") {
        let trimmed = override_revision.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }

    git_revision(manifest_dir).unwrap_or_else(|| "unknown".to_owned())
}

fn git_revision(manifest_dir: &Path) -> Option<String> {
    run_git(manifest_dir, &["rev-parse", "--short", "HEAD"])
}

fn git_directory(manifest_dir: &Path) -> Option<PathBuf> {
    run_git(manifest_dir, &["rev-parse", "--git-dir"]).map(|output| {
        let path = PathBuf::from(output);
        if path.is_relative() {
            manifest_dir.join(path)
        } else {
            path
        }
    })
}

fn run_git(manifest_dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(manifest_dir)
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let text = String::from_utf8(output.stdout).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn emit_rerun_if_exists(path: &Path) {
    if path.exists() {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}

fn load_workspace_metadata(workspace_root: &Path) -> WorkspaceMetadata {
    let manifest_path = workspace_root.join("Cargo.toml");
    let manifest = fs::read_to_string(&manifest_path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", manifest_path.display()));
    let table: Table = manifest
        .parse()
        .unwrap_or_else(|err| panic!("failed to parse {}: {err}", manifest_path.display()));

    let workspace_table = table
        .get("workspace")
        .and_then(toml::Value::as_table)
        .unwrap_or_else(|| {
            panic!(
                "workspace.metadata.oc_rsync missing in {}",
                manifest_path.display()
            )
        });

    let metadata_table = workspace_table
        .get("metadata")
        .and_then(toml::Value::as_table)
        .unwrap_or_else(|| {
            panic!(
                "workspace.metadata.oc_rsync missing in {}",
                manifest_path.display()
            )
        });

    let rsync_table = metadata_table
        .get("oc_rsync")
        .and_then(toml::Value::as_table)
        .unwrap_or_else(|| {
            panic!(
                "workspace.metadata.oc_rsync missing in {}",
                manifest_path.display()
            )
        });

    WorkspaceMetadata {
        brand: str_field(rsync_table, "brand"),
        upstream_version: str_field(rsync_table, "upstream_version"),
        rust_version: str_field(rsync_table, "rust_version"),
        protocol: int_field(rsync_table, "protocol"),
        client_bin: str_field(rsync_table, "client_bin"),
        daemon_bin: str_field(rsync_table, "daemon_bin"),
        legacy_client_bin: str_field(rsync_table, "legacy_client_bin"),
        legacy_daemon_bin: str_field(rsync_table, "legacy_daemon_bin"),
        daemon_config_dir: str_field(rsync_table, "daemon_config_dir"),
        daemon_config: str_field(rsync_table, "daemon_config"),
        daemon_secrets: str_field(rsync_table, "daemon_secrets"),
        legacy_daemon_config_dir: str_field(rsync_table, "legacy_daemon_config_dir"),
        legacy_daemon_config: str_field(rsync_table, "legacy_daemon_config"),
        legacy_daemon_secrets: str_field(rsync_table, "legacy_daemon_secrets"),
        source: str_field(rsync_table, "source"),
    }
}

fn str_field(table: &Table, key: &str) -> String {
    table
        .get(key)
        .and_then(toml::Value::as_str)
        .unwrap_or_else(|| panic!("workspace.metadata.oc_rsync.{key} missing"))
        .to_owned()
}

fn int_field(table: &Table, key: &str) -> u32 {
    table
        .get(key)
        .and_then(toml::Value::as_integer)
        .unwrap_or_else(|| panic!("workspace.metadata.oc_rsync.{key} missing")) as u32
}

struct WorkspaceMetadata {
    brand: String,
    upstream_version: String,
    rust_version: String,
    protocol: u32,
    client_bin: String,
    daemon_bin: String,
    legacy_client_bin: String,
    legacy_daemon_bin: String,
    daemon_config_dir: String,
    daemon_config: String,
    daemon_secrets: String,
    legacy_daemon_config_dir: String,
    legacy_daemon_config: String,
    legacy_daemon_secrets: String,
    source: String,
}

impl WorkspaceMetadata {
    fn validate(&self, manifest_path: &Path) {
        self.validate_branding(manifest_path);
        self.validate_versions(manifest_path);
        self.validate_protocol(manifest_path);
        self.validate_legacy_paths(manifest_path);
        self.validate_source(manifest_path);
    }

    fn validate_branding(&self, manifest_path: &Path) {
        match self.brand.as_str() {
            "oc" | "upstream" => {}
            other => panic!(
                "unsupported workspace brand '{other}' in {}",
                manifest_path.display()
            ),
        }

        ensure_binary_name(&self.client_bin, manifest_path, "client_bin");
        ensure_binary_name(&self.daemon_bin, manifest_path, "daemon_bin");

        if self.client_bin != self.daemon_bin {
            panic!(
                "workspace.metadata.oc_rsync.client_bin ('{}') and daemon_bin ('{}') must match so a single binary handles both roles in {}",
                self.client_bin,
                self.daemon_bin,
                manifest_path.display()
            );
        }

        ensure_absolute_path(&self.daemon_config_dir, manifest_path, "daemon_config_dir");
        ensure_absolute_path(&self.daemon_config, manifest_path, "daemon_config");
        ensure_absolute_path(&self.daemon_secrets, manifest_path, "daemon_secrets");

        ensure_has_file_name(&self.daemon_config, manifest_path, "daemon_config");
        ensure_has_file_name(&self.daemon_secrets, manifest_path, "daemon_secrets");

        ensure_under_dir(
            &self.daemon_config,
            &self.daemon_config_dir,
            manifest_path,
            "daemon_config",
            "daemon_config_dir",
        );
        ensure_under_dir(
            &self.daemon_secrets,
            &self.daemon_config_dir,
            manifest_path,
            "daemon_secrets",
            "daemon_config_dir",
        );
    }

    fn validate_versions(&self, manifest_path: &Path) {
        parse_version(&self.upstream_version, manifest_path, "upstream_version");
        parse_version(&self.rust_version, manifest_path, "rust_version");
    }

    fn validate_protocol(&self, manifest_path: &Path) {
        if !(28..=33).contains(&self.protocol) {
            panic!(
                "workspace.metadata.oc_rsync.protocol must be between 28 and 33 in {}",
                manifest_path.display()
            );
        }
    }

    fn validate_legacy_paths(&self, manifest_path: &Path) {
        expect_eq(
            &self.legacy_client_bin,
            "rsync",
            manifest_path,
            "legacy_client_bin",
        );
        expect_eq(
            &self.legacy_daemon_bin,
            "rsync",
            manifest_path,
            "legacy_daemon_bin",
        );
        expect_eq(
            &self.legacy_daemon_config_dir,
            "/etc",
            manifest_path,
            "legacy_daemon_config_dir",
        );
        expect_eq(
            &self.legacy_daemon_config,
            "/etc/rsyncd.conf",
            manifest_path,
            "legacy_daemon_config",
        );
        expect_eq(
            &self.legacy_daemon_secrets,
            "/etc/rsyncd.secrets",
            manifest_path,
            "legacy_daemon_secrets",
        );
    }

    fn validate_source(&self, manifest_path: &Path) {
        if self.source.is_empty() {
            panic!(
                "workspace.metadata.oc_rsync.source must not be empty in {}",
                manifest_path.display()
            );
        }
    }

    fn render(&self, build_revision: &str, workspace_root: &Path) -> String {
        let mut output = String::new();
        output.push_str("pub const BRAND: &str = \"");
        output.push_str(&self.brand);
        output.push_str("\";\n");
        output.push_str("pub const UPSTREAM_VERSION: &str = \"");
        output.push_str(&self.upstream_version);
        output.push_str("\";\n");
        output.push_str("pub const RUST_VERSION: &str = \"");
        output.push_str(&self.rust_version);
        output.push_str("\";\n");
        output.push_str("pub const PROTOCOL_VERSION: u32 = ");
        output.push_str(&self.protocol.to_string());
        output.push_str(";\n");
        output.push_str("pub const CLIENT_PROGRAM_NAME: &str = \"");
        output.push_str(&self.client_bin);
        output.push_str("\";\n");
        output.push_str("pub const DAEMON_PROGRAM_NAME: &str = \"");
        output.push_str(&self.daemon_bin);
        output.push_str("\";\n");
        output.push_str("pub const LEGACY_CLIENT_PROGRAM_NAME: &str = \"");
        output.push_str(&self.legacy_client_bin);
        output.push_str("\";\n");
        output.push_str("pub const LEGACY_DAEMON_PROGRAM_NAME: &str = \"");
        output.push_str(&self.legacy_daemon_bin);
        output.push_str("\";\n");
        output.push_str("pub const DAEMON_CONFIG_DIR: &str = \"");
        output.push_str(&self.daemon_config_dir);
        output.push_str("\";\n");
        output.push_str("pub const DAEMON_CONFIG_PATH: &str = \"");
        output.push_str(&self.daemon_config);
        output.push_str("\";\n");
        output.push_str("pub const DAEMON_SECRETS_PATH: &str = \"");
        output.push_str(&self.daemon_secrets);
        output.push_str("\";\n");
        output.push_str("pub const LEGACY_DAEMON_CONFIG_DIR: &str = \"");
        output.push_str(&self.legacy_daemon_config_dir);
        output.push_str("\";\n");
        output.push_str("pub const LEGACY_DAEMON_CONFIG_PATH: &str = \"");
        output.push_str(&self.legacy_daemon_config);
        output.push_str("\";\n");
        output.push_str("pub const LEGACY_DAEMON_SECRETS_PATH: &str = \"");
        output.push_str(&self.legacy_daemon_secrets);
        output.push_str("\";\n");
        output.push_str("pub const SOURCE_URL: &str = \"");
        output.push_str(&self.source);
        output.push_str("\";\n");
        output.push_str("/// Human-readable toolchain description embedded at compile time.\n");
        output.push_str("pub const BUILD_TOOLCHAIN: &str = \"Built in Rust 2024\";\n");
        output.push_str("/// Sanitised build revision derived from the workspace VCS state.\n");
        output.push_str("pub const BUILD_REVISION: &str = \"");
        output.push_str(&sanitize_revision(build_revision));
        output.push_str("\";\n");
        output.push_str("/// Absolute path of the workspace root this build was compiled from.\n");
        // Debug formatting yields a valid Rust string literal, escaping the
        // backslashes of a Windows path. A non-UTF-8 root is rendered lossily:
        // consumers only strip it as a prefix for display.
        output.push_str(&format!(
            "pub const WORKSPACE_ROOT: &str = {:?};\n",
            workspace_root.to_string_lossy()
        ));
        output
    }
}

fn expect_eq(actual: &str, expected: &str, manifest_path: &Path, field: &str) {
    if actual != expected {
        panic!(
            "workspace.metadata.oc_rsync.{field} must be '{expected}' in {} but was '{actual}'",
            manifest_path.display()
        );
    }
}

fn ensure_binary_name(value: &str, manifest_path: &Path, field: &str) {
    if value.trim().is_empty() {
        panic!(
            "workspace.metadata.oc_rsync.{field} must not be empty in {}",
            manifest_path.display()
        );
    }

    if value.chars().any(char::is_whitespace) {
        panic!(
            "workspace.metadata.oc_rsync.{field} must not contain whitespace in {}",
            manifest_path.display()
        );
    }

    if value.chars().any(std::path::is_separator) {
        panic!(
            "workspace.metadata.oc_rsync.{field} must be a binary name without path separators in {}",
            manifest_path.display()
        );
    }
}

fn ensure_absolute_path(value: &str, manifest_path: &Path, field: &str) {
    let path = Path::new(value);
    let is_native_abs = path.is_absolute();
    let is_unix_abs = value.starts_with('/');

    if !(is_native_abs || is_unix_abs) {
        panic!(
            "workspace.metadata.oc_rsync.{field} ('{}') must be an absolute path in {}",
            value,
            manifest_path.display()
        );
    }
}

fn ensure_has_file_name(value: &str, manifest_path: &Path, field: &str) {
    let path = Path::new(value);
    if path.file_name().is_none() {
        panic!(
            "workspace.metadata.oc_rsync.{field} ('{}') must include a file name in {}",
            value,
            manifest_path.display()
        );
    }
}

fn ensure_under_dir(
    child: &str,
    parent: &str,
    manifest_path: &Path,
    child_field: &str,
    parent_field: &str,
) {
    let child_path = Path::new(child);
    let parent_path = Path::new(parent);

    if !child_path.starts_with(parent_path) {
        panic!(
            "workspace.metadata.oc_rsync.{child_field} ('{}') must reside under workspace.metadata.oc_rsync.{parent_field} ('{}') in {}",
            child,
            parent,
            manifest_path.display()
        );
    }

    if child_path == parent_path {
        panic!(
            "workspace.metadata.oc_rsync.{child_field} ('{}') must not be identical to workspace.metadata.oc_rsync.{parent_field} ('{}'); specify a file name in {}",
            child,
            parent,
            manifest_path.display()
        );
    }
}

fn sanitize_revision(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return "unknown".to_owned();
    }

    let head = trimmed.split(['\r', '\n']).next().unwrap_or("");
    let cleaned = head.trim();
    if cleaned.is_empty() || cleaned.chars().any(char::is_control) {
        "unknown".to_owned()
    } else {
        cleaned.to_owned()
    }
}

/// Validates that a version string is in x.y.z format.
fn parse_version(version_str: &str, manifest_path: &Path, field: &str) {
    let trimmed = version_str.trim();
    if trimmed.is_empty() {
        panic!(
            "workspace.metadata.oc_rsync.{field} must not be empty in {}",
            manifest_path.display()
        );
    }

    let parts: Vec<&str> = trimmed.split('.').collect();
    if parts.len() != 3 {
        panic!(
            "workspace.metadata.oc_rsync.{field} ('{}') must have exactly three components (x.y.z) in {}",
            version_str,
            manifest_path.display()
        );
    }

    for (i, component_name) in ["major", "minor", "patch"].iter().enumerate() {
        let s = parts[i];
        if s.is_empty() {
            panic!(
                "workspace.metadata.oc_rsync.{field} ('{}') has empty {component_name} component in {}",
                version_str,
                manifest_path.display()
            );
        }
        if s.parse::<u32>().is_err() {
            panic!(
                "workspace.metadata.oc_rsync.{field} ('{}') has invalid {component_name} component: must be a non-negative integer in {}",
                version_str,
                manifest_path.display()
            );
        }
    }
}
