use super::{ClientConfig, Path};

impl ClientConfig {
    /// Reports whether symbolic links should be followed when copying files.
    #[must_use]
    #[doc(alias = "--copy-links")]
    #[doc(alias = "-L")]
    pub const fn copy_links(&self) -> bool {
        self.copy_links
    }

    /// Reports whether directory symlinks should be transformed into actual directories.
    #[must_use]
    #[doc(alias = "--copy-dirlinks")]
    pub const fn copy_dirlinks(&self) -> bool {
        self.copy_dirlinks
    }

    /// Reports whether device nodes should be copied as regular files.
    #[must_use]
    #[doc(alias = "--copy-devices")]
    pub const fn copy_devices(&self) -> bool {
        self.copy_devices
    }

    /// Reports whether file data should be written directly to device files.
    #[must_use]
    #[doc(alias = "--write-devices")]
    pub const fn write_devices(&self) -> bool {
        self.write_devices
    }

    /// Reports whether unsafe links should be copied rather than dereferenced.
    #[must_use]
    #[doc(alias = "--copy-unsafe-links")]
    pub const fn copy_unsafe_links(&self) -> bool {
        self.copy_unsafe_links
    }

    /// Returns whether existing destination directory symlinks should be preserved.
    #[must_use]
    #[doc(alias = "--keep-dirlinks")]
    pub const fn keep_dirlinks(&self) -> bool {
        self.keep_dirlinks
    }

    /// Reports whether unsafe symlinks should be ignored (`--safe-links`).
    #[must_use]
    #[doc(alias = "--safe-links")]
    pub const fn safe_links(&self) -> bool {
        self.safe_links
    }

    /// Reports whether symlinks should be munged for daemon mode safety.
    ///
    /// When enabled, symlinks are transformed by prefixing a special marker
    /// so they cannot escape the module directory in daemon mode. This is
    /// a security feature for rsyncd.
    #[must_use]
    #[doc(alias = "--munge-links")]
    pub const fn munge_links(&self) -> bool {
        self.munge_links
    }

    /// Reports whether `--insecure-links` dropped the ownership check on
    /// operator-supplied path symlinks.
    #[must_use]
    #[doc(alias = "--insecure-links")]
    pub const fn insecure_links(&self) -> bool {
        self.insecure_links
    }

    /// The `--confine-root=DIR` confinement root, when one was given.
    #[must_use]
    #[doc(alias = "--confine-root")]
    pub fn confine_root(&self) -> Option<&Path> {
        self.confine_root.as_deref()
    }

    /// Reports whether the sender's file list is trusted without safety checks.
    ///
    /// When false (default), the receiver validates paths from the sender to
    /// prevent directory traversal attacks (absolute paths and `..` components
    /// are rejected). When true, these checks are skipped.
    #[must_use]
    #[doc(alias = "--trust-sender")]
    pub const fn trust_sender(&self) -> bool {
        self.trust_sender
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_config() -> ClientConfig {
        ClientConfig::default()
    }

    #[test]
    fn copy_links_default_is_false() {
        let config = default_config();
        assert!(!config.copy_links());
    }

    #[test]
    fn copy_dirlinks_default_is_false() {
        let config = default_config();
        assert!(!config.copy_dirlinks());
    }

    #[test]
    fn copy_devices_default_is_false() {
        let config = default_config();
        assert!(!config.copy_devices());
    }

    #[test]
    fn write_devices_default_is_false() {
        let config = default_config();
        assert!(!config.write_devices());
    }

    #[test]
    fn copy_unsafe_links_default_is_false() {
        let config = default_config();
        assert!(!config.copy_unsafe_links());
    }

    #[test]
    fn keep_dirlinks_default_is_false() {
        let config = default_config();
        assert!(!config.keep_dirlinks());
    }

    #[test]
    fn safe_links_default_is_false() {
        let config = default_config();
        assert!(!config.safe_links());
    }

    #[test]
    fn munge_links_default_is_false() {
        let config = default_config();
        assert!(!config.munge_links());
    }

    #[test]
    fn trust_sender_default_is_false() {
        let config = default_config();
        assert!(!config.trust_sender());
    }
}
