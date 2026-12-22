//! The `--one-file-system` device rule of the delete pass.

/// The filesystems a `--one-file-system` delete pass may list, tracked in the
/// order the pass reaches its directories.
///
/// The rule depends on that order: a top directory opens its own filesystem to
/// every directory after it, never to one before it. Callers therefore ask
/// [`admits`](Self::admits) once per content directory in file-list order, and
/// may run the listing and the removals in parallel only once the answers are
/// known.
///
/// The destination root's device is where the pass starts, not a filesystem it
/// may return to: unless a top directory lives on it, it is closed as soon as
/// the first top directory is reached.
///
/// # Upstream Reference
///
/// - `generator.c:351-361` - `delete_in_dir()`, `dev_tbl` and `filesystem_dev`
/// - `main.c:783` - `filesystem_dev` starts as the destination root's device
#[derive(Clone, Debug)]
pub struct DeleteDevices {
    /// Upstream's `filesystem_dev`.
    current: u64,
    /// Upstream's `dev_tbl`: the distinct devices of the top directories so far.
    top_dirs: Vec<u64>,
}

impl DeleteDevices {
    /// Starts the pass on `root`, the destination root's device.
    #[must_use]
    pub const fn new(root: u64) -> Self {
        Self {
            current: root,
            top_dirs: Vec::new(),
        }
    }

    /// Whether the pass may list the next content directory, which is on
    /// `device`. An admitted directory's device becomes the
    /// [`current`](Self::current) one.
    ///
    /// `top_dir` is upstream's receiver-side `FLAG_TOP_DIR`: an operand
    /// directory whose contents are sent. A parent implied by `--relative` is
    /// not one.
    pub fn admits(&mut self, top_dir: bool, device: u64) -> bool {
        let known = self.top_dirs.contains(&device);
        if top_dir {
            if !known {
                self.top_dirs.push(device);
            }
        } else if device != self.current && !known {
            return false;
        }
        self.current = device;
        true
    }

    /// The device of the directory admitted last. An entry on any other device
    /// is a mount point, which is never removed.
    ///
    /// upstream: flist.c:1719-1729 - `st.st_dev != filesystem_dev` sets
    /// `FLAG_MOUNT_DIR` on a listed directory.
    #[must_use]
    pub const fn current(&self) -> u64 {
        self.current
    }
}

#[cfg(test)]
mod tests {
    use super::DeleteDevices;

    const ROOT: u64 = 1;
    const MOUNT: u64 = 2;
    const OTHER: u64 = 3;

    /// `rsync src/ dst`: the root is the top directory, so what is mounted
    /// below it stays closed and the root's own filesystem stays open.
    #[test]
    fn a_top_root_keeps_its_filesystem_open_and_mounts_closed() {
        let mut devices = DeleteDevices::new(ROOT);
        assert!(devices.admits(true, ROOT));
        assert!(!devices.admits(false, MOUNT));
        assert_eq!(devices.current(), ROOT, "a refusal moves nothing");
        assert!(devices.admits(false, ROOT));
    }

    /// `rsync top dst` with `dst/top` mounted: the root is not in the list, so
    /// a directory below the mount that is back on the root's filesystem is
    /// foreign and its files must survive.
    #[test]
    fn a_mounted_top_dir_closes_the_root_filesystem() {
        let mut devices = DeleteDevices::new(ROOT);
        assert!(devices.admits(true, MOUNT));
        assert!(!devices.admits(false, ROOT));
        assert_eq!(devices.current(), MOUNT);
    }

    /// A later top directory never opens its filesystem to an earlier directory.
    #[test]
    fn a_top_dir_opens_its_filesystem_only_from_its_place_in_the_list() {
        let mut devices = DeleteDevices::new(ROOT);
        assert!(devices.admits(true, ROOT));
        assert!(!devices.admits(false, MOUNT), "before the mounted top dir");
        assert!(devices.admits(true, MOUNT));
        assert!(devices.admits(true, OTHER));
        assert!(devices.admits(false, MOUNT), "after the mounted top dir");
        assert_eq!(
            devices.current(),
            MOUNT,
            "an earlier device is current again"
        );
    }

    /// Without any top directory only the starting filesystem is open.
    #[test]
    fn without_a_top_dir_only_the_starting_filesystem_is_open() {
        let mut devices = DeleteDevices::new(ROOT);
        assert!(devices.admits(false, ROOT));
        assert!(!devices.admits(false, MOUNT));
    }
}
