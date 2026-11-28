#![deny(unsafe_code)]
#![deny(missing_docs)]
#![deny(rustdoc::broken_intra_doc_links)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc = include_str!("../README.md")]
#![cfg_attr(not(test), warn(clippy::unwrap_used))]

mod generated;

/// Branding constants and helpers shared across the workspace.
pub mod branding;
/// Validation utilities for branding configuration.
pub mod validation;
/// Workspace metadata exported as compile-time constants.
pub mod workspace;

pub use generated::{BUILD_REVISION, BUILD_TOOLCHAIN, WORKSPACE_ROOT};

/// Returns the sanitized build revision embedded in the binaries.
#[must_use]
pub const fn build_revision() -> &'static str {
    BUILD_REVISION
}

/// Returns the human-readable toolchain description rendered by version banners.
#[must_use]
pub const fn build_toolchain() -> &'static str {
    BUILD_TOOLCHAIN
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_helpers_expose_generated_constants() {
        assert_eq!(build_toolchain(), BUILD_TOOLCHAIN);
        assert_eq!(build_revision(), BUILD_REVISION);
    }

    #[test]
    fn workspace_root_is_the_manifest_that_declares_the_workspace() {
        let root = std::path::Path::new(WORKSPACE_ROOT);
        assert!(root.is_absolute(), "{WORKSPACE_ROOT}");
        assert!(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).starts_with(root),
            "{WORKSPACE_ROOT} must contain the branding crate"
        );
        let manifest =
            std::fs::read_to_string(root.join("Cargo.toml")).expect("workspace Cargo.toml");
        let table: toml::Table = manifest.parse().expect("workspace Cargo.toml parses");
        assert!(table.get("workspace").is_some_and(toml::Value::is_table));
    }
}
