// Locates the Cargo workspace root without git. Shared by the branding build
// script and its tests through `#[path]`, so there is one copy.

use std::{
    fs,
    path::{Path, PathBuf},
};

/// Returns the nearest directory at or above `manifest_dir` whose
/// `Cargo.toml` declares a `[workspace]` table.
///
/// This is Cargo's own rule for a tree whose members carry no
/// `package.workspace` key. A `Cargo.toml` that cannot be read or parsed is
/// skipped rather than accepted, so a stray or partial manifest never becomes
/// the root. Returns `None` when no ancestor declares a workspace.
pub fn find_workspace_root(manifest_dir: &Path) -> Option<PathBuf> {
    manifest_dir
        .ancestors()
        .find(|dir| declares_workspace(&dir.join("Cargo.toml")))
        .map(Path::to_path_buf)
}

fn declares_workspace(manifest: &Path) -> bool {
    fs::read_to_string(manifest)
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .is_some_and(|table| table.get("workspace").is_some_and(toml::Value::is_table))
}
