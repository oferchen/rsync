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

/// The filesystem a directory met during a removal must be on to be entered.
#[derive(Clone, Copy, Debug)]
pub struct MountBoundary {
    device: u64,
    /// No directory may be entered, not even one on `device`.
    closed: bool,
}

impl MountBoundary {
    /// The boundary of a pass that is on `device`.
    #[must_use]
    pub const fn new(device: u64) -> Self {
        Self {
            device,
            closed: false,
        }
    }

    /// Narrows the boundary for what is removed from a directory on
    /// `directory`, `None` when its device is not known.
    ///
    /// A removal can be measured against another directory than its own: a
    /// `--delete-delay` replay against the last one the pass listed, a missing
    /// argument or a directory in the way against the one the pass is in
    /// (upstream: generator.c:300-313, :1790 and :2190). When that is on another
    /// filesystem, plain subdirectories count as mount points and stay. `-x`
    /// asks to stay on one filesystem, so one that is mounted among them is not
    /// entered either, whichever it is.
    #[must_use]
    pub fn within(self, directory: Option<u64>) -> Self {
        Self {
            closed: self.closed || directory != Some(self.device),
            ..self
        }
    }

    /// Whether a directory on `device` may be entered.
    ///
    /// upstream: flist.c:1719 - `st.st_dev != filesystem_dev`.
    #[must_use]
    pub const fn admits(self, device: u64) -> bool {
        !self.closed && device == self.device
    }

    /// Whether the listing under `-xx` contains a directory on `device`.
    ///
    /// This is about the filesystem alone, unlike [`Self::admits`]: a closed
    /// boundary refuses a directory on its own filesystem, but the directory
    /// stays listed and so keeps its parent as not empty. Only one on another
    /// filesystem is left out.
    ///
    /// upstream: flist.c:1719-1727 drops it; delete.c:144-152 lets one that is
    /// listed pin its parent.
    #[must_use]
    pub const fn lists(self, device: u64) -> bool {
        device == self.device
    }
}

#[cfg(test)]
mod tests {
    use super::{DeleteDevices, MountBoundary};

    const ROOT: u64 = 1;
    const MOUNT: u64 = 2;
    const OTHER: u64 = 3;

    /// Closing the boundary changes what may be entered, not what is listed.
    #[test]
    fn a_closed_boundary_still_lists_its_own_filesystem() {
        let open = MountBoundary::new(ROOT);
        let closed = open.within(Some(MOUNT));
        assert!(open.admits(ROOT) && open.lists(ROOT));
        assert!(!closed.admits(ROOT) && closed.lists(ROOT));
        assert!(!open.lists(MOUNT) && !closed.lists(MOUNT));
    }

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

    /// A replay that ended on another filesystem enters nothing in an earlier
    /// directory: neither its own subdirectories nor a mount of the last one.
    #[test]
    fn a_boundary_left_by_another_directory_admits_nothing() {
        let boundary = MountBoundary::new(MOUNT);
        assert!(boundary.admits(MOUNT) && !boundary.admits(ROOT));
        assert!(boundary.within(Some(MOUNT)).admits(MOUNT));
        for directory in [Some(ROOT), None] {
            let narrowed = boundary.within(directory);
            assert!(!narrowed.admits(MOUNT) && !narrowed.admits(ROOT));
        }
    }

    /// Without any top directory only the starting filesystem is open.
    #[test]
    fn without_a_top_dir_only_the_starting_filesystem_is_open() {
        let mut devices = DeleteDevices::new(ROOT);
        assert!(devices.admits(false, ROOT));
        assert!(!devices.admits(false, MOUNT));
    }
}
