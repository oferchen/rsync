//! Test-only seams into fast_io's trust decisions.
//!
//! This module exists only in fast_io's own unit tests and in builds that
//! enable the `test-seams` feature. Crates turn that feature on from
//! `[dev-dependencies]` alone, and `tools/ci/test_seam_gate.py` fails CI if a
//! production dependency table, a `[features]` entry or non-test code ever
//! does.
//!
//! A shipped build cannot reach it: the release and packaging builds name
//! their features explicitly and never include `test-seams`. Even in a test
//! build that compiles it in (for example `--all-features`), the only way to
//! arm it is to call `judge_symlink_owner` or `force_xattr_arm` from Rust. There is no
//! environment variable, command-line flag, configuration key or file that
//! does it, so no external input can change what the walk decides.

use std::ffi::{OsStr, OsString};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicU8, AtomicUsize};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Fast path for the walk: false whenever no override is armed, so an
/// unarmed walk never takes the lock.
static ARMED: AtomicBool = AtomicBool::new(false);

/// The armed override: a symlink component name and the owner to report for it.
static OVERRIDE: Mutex<Option<(OsString, u32)>> = Mutex::new(None);

fn slot() -> MutexGuard<'static, Option<(OsString, u32)>> {
    OVERRIDE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Keeps a symlink-owner override armed; dropping it restores real owners.
///
/// Test-only. See the module documentation for why it is inert in shipped
/// builds.
#[must_use = "the override is disarmed as soon as the guard is dropped"]
#[derive(Debug)]
pub struct SymlinkOwnerGuard {
    _private: (),
}

impl Drop for SymlinkOwnerGuard {
    fn drop(&mut self) {
        let mut armed = slot();
        *armed = None;
        ARMED.store(false, Ordering::Release);
    }
}

/// Makes every owner walk judge a symlink component named `component` as
/// owned by `uid`, until the returned guard is dropped.
///
/// The override is process-global, so it also applies to walks run on other
/// threads, such as a transfer's worker threads. nextest runs each test in its
/// own process, so tests do not see each other's overrides.
///
/// Only symlinks are affected: a planted symlink with that name is judged as
/// owned by `uid` instead of its real owner, which lets an unprivileged test
/// plant a "foreign-owned" link. Components that are not symlinks, and
/// symlinks with other names, are judged as before.
///
/// Test-only. See the module documentation for why it is inert in shipped
/// builds.
///
/// # Panics
///
/// Panics if an override is already armed. Drop the first guard before arming
/// a second one.
pub fn judge_symlink_owner(component: impl Into<OsString>, uid: u32) -> SymlinkOwnerGuard {
    let mut armed = slot();
    if armed.is_some() {
        drop(armed);
        panic!("a symlink-owner override is already armed; drop its guard before arming another");
    }
    *armed = Some((component.into(), uid));
    ARMED.store(true, Ordering::Release);
    SymlinkOwnerGuard { _private: () }
}

/// The owner armed for a symlink component named `name`, if any.
pub(crate) fn judged_owner(name: &OsStr) -> Option<u32> {
    if !ARMED.load(Ordering::Acquire) {
        return None;
    }
    slot()
        .as_ref()
        .filter(|(component, _)| component.as_os_str() == name)
        .map(|(_, uid)| *uid)
}

/// The forced xattr descriptor arm: 0 for none, else 1 + the arm's index.
#[cfg(target_os = "linux")]
static XATTR_ARM: AtomicU8 = AtomicU8::new(0);

#[cfg(target_os = "linux")]
const XATTR_ARMS: [crate::xattr::DescriptorArm; 2] = [
    crate::xattr::DescriptorArm::Getxattrat,
    crate::xattr::DescriptorArm::Procfs,
];

/// Keeps an xattr descriptor arm forced; dropping it restores the probed arm.
///
/// Test-only. See the module documentation for why it is inert in shipped
/// builds.
#[cfg(target_os = "linux")]
#[must_use = "the arm is released as soon as the guard is dropped"]
#[derive(Debug)]
pub struct XattrArmGuard {
    _private: (),
}

#[cfg(target_os = "linux")]
impl Drop for XattrArmGuard {
    fn drop(&mut self) {
        XATTR_ARM.store(0, Ordering::Release);
    }
}

/// Makes every descriptor xattr read take `arm`, whatever the kernel has,
/// until the returned guard is dropped. Process-global, like
/// [`judge_symlink_owner`].
///
/// Test-only. See the module documentation for why it is inert in shipped
/// builds.
///
/// # Panics
///
/// Panics if an arm is already forced.
#[cfg(target_os = "linux")]
pub fn force_xattr_arm(arm: crate::xattr::DescriptorArm) -> XattrArmGuard {
    let code = XATTR_ARMS
        .iter()
        .position(|a| *a == arm)
        .map_or(0, |i| i as u8 + 1);
    if XATTR_ARM
        .compare_exchange(0, code, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        panic!("an xattr arm is already forced; drop its guard before forcing another");
    }
    XattrArmGuard { _private: () }
}

/// The forced xattr descriptor arm, if any.
#[cfg(target_os = "linux")]
pub(crate) fn forced_xattr_arm() -> Option<crate::xattr::DescriptorArm> {
    let code = XATTR_ARM.load(Ordering::Acquire);
    XATTR_ARMS.get(usize::from(code).checked_sub(1)?).copied()
}

/// Size queries and reads made by `fast_io::xattr`'s staged re-reads.
#[cfg(target_os = "linux")]
static XATTR_CALLS: AtomicUsize = AtomicUsize::new(0);

/// How many size queries and reads `fast_io::xattr`'s staged re-reads have
/// made in this process, for a test to compare before and after one read.
#[cfg(target_os = "linux")]
pub fn xattr_calls() -> usize {
    XATTR_CALLS.load(Ordering::Relaxed)
}

/// Counts one size query or read for [`xattr_calls`].
#[cfg(target_os = "linux")]
pub(crate) fn count_xattr_call() {
    XATTR_CALLS.fetch_add(1, Ordering::Relaxed);
}

/// The running kernel's release, as `uname -r` prints it.
#[cfg(target_os = "linux")]
fn kernel_release() -> String {
    rustix::system::uname()
        .release()
        .to_string_lossy()
        .into_owned()
}

/// Whether the running kernel is 6.13 or later, the first with
/// `getxattrat(2)`.
///
/// # Panics
///
/// Panics on a release with no `major.minor` prefix.
#[cfg(target_os = "linux")]
pub fn kernel_has_getxattrat() -> bool {
    let release = kernel_release();
    let mut numbers = release
        .split(|c: char| !c.is_ascii_digit())
        .map(str::parse::<u32>);
    match (numbers.next(), numbers.next()) {
        (Some(Ok(major)), Some(Ok(minor))) => (major, minor) >= (6, 13),
        _ => panic!("kernel release {release:?} has no major.minor prefix"),
    }
}

/// Runs `check` once per xattr descriptor arm, each forced through
/// [`force_xattr_arm`].
///
/// An arm this machine cannot take is not run and the reason is printed; `getxattrat(2)` missing from a kernel that should have
/// it (6.13 or later, a seccomp filter returning `ENOSYS`) fails instead.
///
/// # Panics
///
/// Panics when the kernel should have `getxattrat(2)` and the call is
/// missing, and when `check` panics.
#[cfg(target_os = "linux")]
pub fn for_each_xattr_arm(mut check: impl FnMut(crate::xattr::DescriptorArm)) {
    use crate::xattr::DescriptorArm;
    let release = kernel_release();
    if crate::xattr::getxattrat_supported() {
        let _arm = force_xattr_arm(DescriptorArm::Getxattrat);
        check(DescriptorArm::Getxattrat);
    } else {
        assert!(
            !kernel_has_getxattrat(),
            "kernel {release} should have getxattrat(2) but it returns ENOSYS"
        );
        eprintln!("getxattrat arm NOT RUN: kernel {release} predates getxattrat(2) (6.13)");
    }
    if crate::xattr::proc_fd_mounted() {
        let _arm = force_xattr_arm(DescriptorArm::Procfs);
        check(DescriptorArm::Procfs);
    } else {
        eprintln!("procfs arm NOT RUN: /proc/self/fd is not mounted");
    }
}

#[cfg(test)]
mod tests {
    use super::{judge_symlink_owner, judged_owner};
    use crate::owner_walk::operator_open_basis_read;
    use std::ffi::OsStr;
    use std::path::Path;

    fn foreign_uid() -> u32 {
        let euid = rustix::process::geteuid().as_raw();
        (1..=8u32)
            .find(|candidate| *candidate != euid)
            .expect("at least one of uids 1..=8 differs from the euid")
    }

    /// `root/alt` is a symlink to `root/real`, which holds `f`.
    fn plant(root: &Path) -> std::path::PathBuf {
        let real = root.join("real");
        std::fs::create_dir(&real).expect("real dir");
        std::fs::write(real.join("f"), b"DATA\n").expect("write");
        std::os::unix::fs::symlink(&real, root.join("alt")).expect("symlink");
        root.join("alt").join("f")
    }

    #[test]
    fn an_armed_override_reports_its_owner_for_the_named_component_only() {
        let guard = judge_symlink_owner("alt", 7);
        assert_eq!(judged_owner(OsStr::new("alt")), Some(7));
        assert_eq!(judged_owner(OsStr::new("other")), None);
        drop(guard);
    }

    /// Transfers walk on worker threads, so an override armed on the test
    /// thread must reach a walk run on another thread. A thread-local could
    /// not do this.
    #[test]
    fn a_walk_on_another_thread_sees_the_override() {
        let temp = tempfile::tempdir().expect("tempdir");
        let through_link = plant(temp.path());
        let _owner = judge_symlink_owner("alt", foreign_uid());

        let refused = std::thread::spawn(move || operator_open_basis_read(&through_link))
            .join()
            .expect("walk thread");

        let error = refused.expect_err("a foreign-owned parent symlink must be refused");
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
    }

    /// Dropping the guard puts the real owner back: the same walk that was
    /// refused while the override was armed follows the link again.
    #[test]
    fn dropping_the_guard_restores_the_real_owner() {
        let temp = tempfile::tempdir().expect("tempdir");
        let through_link = plant(temp.path());

        let owner = judge_symlink_owner("alt", foreign_uid());
        assert!(operator_open_basis_read(&through_link).is_err());
        drop(owner);

        assert_eq!(judged_owner(OsStr::new("alt")), None);
        operator_open_basis_read(&through_link).expect("the operator's own link is followed again");
    }

    /// A forced arm wins over the probed one until its guard drops, and a
    /// second force while one is live is refused.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_forced_xattr_arm_holds_until_its_guard_drops() {
        use crate::xattr::{DescriptorArm, descriptor_arm};
        let probed = descriptor_arm();
        for arm in super::XATTR_ARMS {
            let guard = super::force_xattr_arm(arm);
            assert_eq!(descriptor_arm(), Some(arm));
            let again = std::panic::catch_unwind(|| super::force_xattr_arm(DescriptorArm::Procfs));
            assert!(again.is_err(), "a second force must panic");
            drop(guard);
            assert_eq!(descriptor_arm(), probed);
        }
    }

    #[test]
    #[should_panic(expected = "already armed")]
    fn arming_a_second_override_while_one_is_live_panics() {
        let _first = judge_symlink_owner("alt", 7);
        let _second = judge_symlink_owner("other", 8);
    }
}
