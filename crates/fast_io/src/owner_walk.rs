//! Ownership-trusted resolution for **operator-supplied** paths.
//!
//! An operator path - a `--backup-dir`, `--temp-dir`, `--partial-dir` or
//! alt-dest the person running rsync named - may legitimately point outside the
//! transfer tree, so the confined walk in [`crate::dir_sandbox`] is the wrong
//! policy for it: location cannot be the trust signal. Upstream's answer is to
//! make **authority** the signal instead - follow a symlink owned by uid 0 or
//! our own euid (the operator's own layout), refuse any other-uid one, at every
//! component.
//!
//! That distinction is the whole defence in upstream's
//! `backup-dir-symlink-race` test: an attacker who can create entries inside the
//! backup tree flips a parent component between a real directory and a symlink
//! pointing outside, and a path-based rename lands the backup wherever the
//! symlink pointed at the instant the kernel resolved it.
//!
//! # Upstream Reference
//!
//! - `syscall.c:980` `owner_walk_parent()` - open the parent of an
//!   operator path via the ownership walk, hand back the final component.
//! - `syscall.c:494` `ona_open()` - the per-component walk itself.
//! - `syscall.c:665` - the ownership test:
//!   `if (lst.st_uid != 0 && lst.st_uid != trusted_uid)` refuse with `ELOOP`.
//! - `syscall.c:925-932` - "An operator path may legitimately point
//!   outside the tree, so the trust signal is authority (ownership), not
//!   location."

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Component, Path, PathBuf};

use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;

use crate::dir_sandbox::at_syscalls;

/// Issue the walk's `openat(2)` through the platform C library.
///
/// Every syscall this resolver makes goes through `fast_io`'s own libc-backed
/// `*at` primitives rather than `rustix`, whose `linux_raw` backend issues the
/// syscall instruction directly and bypasses libc entirely. Upstream's walk is
/// plain C - `syscall.c:780` calls `openat(2)` from libc - so anything that
/// interposes on the libc symbol (an operator's `LD_PRELOAD` shim, `fakeroot`,
/// an audit or sandbox preload) sees upstream's resolution and, before this,
/// did NOT see oc's. That is the same class of divergence as reading the euid
/// from a raw syscall while upstream reads it from libc: the two answer
/// different questions in an interposed process.
///
/// The `*at` form is also what the daemon's seccomp allowlist admits; see
/// `open_start_dir` for why the no-dirfd `open(2)` is never used here.
///
/// `O_LARGEFILE` is added on Linux because `rustix`'s `linux_raw` backend adds
/// it unconditionally and the plain libc `openat` symbol does not. It is a
/// no-op on every 64-bit target, so this is not a behaviour choice - it keeps
/// the emitted flag word identical to what this walk issued before, which is
/// what makes the switch a backend change and nothing else.
pub(crate) fn walk_openat(
    dirfd: BorrowedFd<'_>,
    name: &OsStr,
    flags: OFlags,
    mode: Mode,
) -> io::Result<OwnedFd> {
    #[allow(unused_mut)]
    let mut raw_flags = flags.bits() as libc::c_int;
    #[cfg(target_os = "linux")]
    {
        raw_flags |= libc::O_LARGEFILE;
    }
    // `Mode::bits()` returns `rustix::fs::RawMode`, which IS `libc::mode_t`:
    // `u32` on Linux but `u16` on macOS. The widening is load-bearing there and
    // reflexive here, so clippy flags it on Linux only. Both spellings lose:
    // `u32::from(..)` trips `useless_conversion` and `.. as u32` trips
    // `unnecessary_cast`, each on the target where the width already matches.
    // Obeying either lint drops the conversion and breaks the macOS build, so
    // the allow is the portable answer - same reason as the `unused_mut` above.
    #[allow(clippy::useless_conversion)]
    let raw_mode = u32::from(mode.bits());
    at_syscalls::openat(dirfd, name, raw_flags, raw_mode).map(OwnedFd::from)
}

/// Symlink-follow budget for one walk, spent across every component.
///
/// upstream: `syscall.c:582` `int loops = 40;` - "SYMLOOP_MAX-ish;
/// breaks symlink cycles. Counts symlink expansions only, NOT path depth."
const MAX_SYMLINK_HOPS: u32 = 40;

/// Effective uid, the second trusted owner alongside root.
///
/// upstream: `syscall.c:509` `const uid_t trusted_uid = geteuid();`
fn trusted_uid() -> u32 {
    nix::unistd::geteuid().as_raw()
}

/// Is a symlink owned by `uid` the operator's own, and therefore followable?
///
/// Ownership - not location - is the trust signal for an operator-supplied
/// path: uid 0 or our own euid is the operator's own layout (the
/// `/backup -> /mnt/disk` admin pattern), any other uid is an attacker's
/// plant. An operator path may legitimately point outside the tree, which is
/// why the confined beneath-walk is the wrong resolver for it.
///
/// # Upstream Reference
///
/// - `syscall.c:665` - `st_uid != 0 && st_uid != trusted_uid`
///   refuses the symlink; otherwise the walk follows it.
/// - `util1.c:1435` `change_dir()` - resolves the operator-named
///   destination with `open_no_attacker_symlinks()` on exactly this rule.
#[must_use]
pub fn symlink_owner_is_trusted(uid: u32) -> bool {
    uid == 0 || uid == trusted_uid()
}

/// The owner the walk judges a symlink component by: its real owner, or in a
/// test build the one armed through [`crate::test_seams`] for that name.
fn judged_symlink_owner(name: &std::ffi::OsStr, uid: u32) -> u32 {
    #[cfg(any(test, feature = "test-seams"))]
    if let Some(owner) = crate::test_seams::judged_owner(name) {
        return owner;
    }
    #[cfg(not(any(test, feature = "test-seams")))]
    let _ = name;
    uid
}

/// Open an interior directory component beneath `dirfd`, refusing a symlink at
/// the leaf.
///
/// The caller has already `statat`'d the component and found it is not a
/// symlink; `O_NOFOLLOW` closes the window between that check and this open, so
/// a component flipped to a symlink in between fails rather than resolves.
///
/// `flags` comes from [`traversal_dir_flags`] - this descriptor is a step, not
/// the answer.
fn open_dir_component(dirfd: BorrowedFd<'_>, name: &OsStr, flags: OFlags) -> io::Result<OwnedFd> {
    walk_openat(dirfd, name, flags | OFlags::NOFOLLOW, Mode::empty())
}

/// The components a walk must step through, in order.
///
/// `/` is expressed by the walk starting at the root and `.` is a no-op, so
/// both drop out. `..` is kept as a literal component: the walk spends it as
/// movement against the directory it has actually reached, which is not the
/// same as collapsing it textually. A Windows prefix cannot occur on a
/// Unix-only module.
fn walk_components(path: &Path) -> Vec<OsString> {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_os_string()),
            Component::ParentDir => Some(OsString::from("..")),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => None,
        })
        .collect()
}

/// Push the components of `path` onto the front of `pending`, in order.
fn prepend_components(pending: &mut Vec<OsString>, path: &Path) {
    let mut head = walk_components(path);
    head.append(pending);
    *pending = head;
}

/// The absolute path the walk has actually resolved so far.
///
/// Ownership alone cannot bound a peer-driven path: a trusted-owned symlink is
/// FOLLOWED by design (`syscall.c:665`), so it can redirect the resolved target
/// out of the tree. Tracking where the walk has really arrived is what lets the
/// leaf be judged against the confinement root.
///
/// The path is tracked whenever the walk is ANCHORED - it started at `/`,
/// followed an absolute target, or was seeded from the cwd because the session
/// has a root - since it also tells the walk when it is standing in a
/// `/dev/fd`-style directory. A relative walk in a session with no root is
/// unanchored: its components cannot be placed, so a spoofed `dev/fd/N` under
/// the cwd is never mistaken for the kernel's.
///
/// Only a [`Confined`](crate::confinement::PathKind::Confined) walk in a
/// session with a root is JUDGED; an [`Ancillary`](crate::confinement::PathKind::Ancillary)
/// open has nothing to be outside of (`syscall.c:310`, `syscall.c:334`).
///
/// upstream: `syscall.c:519-543` - the `abspath` seed and
/// `is_anchored`, advanced by `abspath_step()`.
struct AbsPathTracker {
    /// The resolved absolute path, or `None` while the walk is unanchored.
    abspath: Option<PathBuf>,
    /// Whether the resolved path is judged against the confinement root.
    judged: bool,
    /// Whether the walk is still inside an fd-pin prefix it was handed, where
    /// the confinement judgement is suspended.
    ///
    /// upstream: `syscall.c:545-546` `pin_transit`.
    pin_transit: bool,
}

impl AbsPathTracker {
    /// Seed the tracker for a walk of `path`.
    ///
    /// An absolute path starts at `/`. A relative one in a session with a root
    /// starts where the walk itself does: the held base when one is given,
    /// else the process's physical working directory - read, not assumed.
    /// Upstream shortcuts the daemon arm to `module_dir` because it knows a
    /// daemon's cwd IS the module root; reading the real cwd agrees with that
    /// whenever the assumption holds. It is the PHYSICAL cwd, as upstream's own
    /// comment requires: a lexical name would sit at a different depth after
    /// descending a trusted symlink, and a `..` that really escapes would look
    /// like it landed inside.
    ///
    /// An fd pin (`/dev/fd/N`, `/proc/self/fd/N`) is spelled outside any
    /// `--confine-root` by construction, so the walk is let through that prefix
    /// unjudged; following the pin restarts at its absolute target and every
    /// component of THAT is judged again.
    fn start(
        path: &Path,
        kind: crate::confinement::PathKind,
        base: Option<&WalkBase<'_>>,
    ) -> io::Result<Self> {
        let rooted = crate::confinement::session_confinement_root().is_some();
        let abspath = if path.is_absolute() {
            Some(PathBuf::from("/"))
        } else if !rooted {
            None
        } else if let Some(base) = base {
            Some(base.physical.to_path_buf())
        } else {
            Some(std::env::current_dir()?)
        };
        Ok(Self {
            abspath,
            judged: rooted && kind == crate::confinement::PathKind::Confined,
            pin_transit: crate::confinement::session_local_confine_root().is_some()
                && fd_pin_tail(path).is_some(),
        })
    }

    /// Advance by one resolved component, normalising `.` and `..` exactly as
    /// `openat` does so the check sees the REAL resolved target.
    ///
    /// upstream: `syscall.c:368` `abspath_step()`.
    fn step(&mut self, name: &OsStr) {
        let Some(abspath) = self.abspath.as_mut() else {
            return;
        };
        if name == OsStr::new(".") {
            return;
        }
        if name == OsStr::new("..") {
            // `pop` at the root is a no-op, which is what `/..` resolves to.
            abspath.pop();
            return;
        }
        abspath.push(name);
    }

    /// A followed absolute symlink target restarts resolution at `/`; the
    /// fd-pin exemption survives only while the rebuilt path is still a pin.
    ///
    /// upstream: `syscall.c:746-755`.
    fn restart_at_root(&mut self, rebuilt: &Path) {
        self.abspath = Some(PathBuf::from("/"));
        self.pin_transit = self.pin_transit && fd_pin_tail(rebuilt).is_some();
    }

    /// The anchored absolute path, whether or not it is judged.
    fn anchored(&self) -> Option<&Path> {
        self.abspath.as_deref()
    }

    /// The absolute path the walk has resolved, or `None` when it is not
    /// judged.
    ///
    /// The parent-walk entry point needs the value and not just the verdict:
    /// upstream judges `<resolved parent>/<leaf>`, not the parent alone, so a
    /// backup landing in an ANCESTOR of the root - which the parent-only test
    /// reads as "still descending" - is still refused.
    ///
    /// upstream: `syscall.c:547-549` - `ona_open()`'s `out_abs`
    /// out-parameter, which is what `owner_walk_parent()` builds `leafabs`
    /// from.
    fn resolved(&self) -> Option<&Path> {
        self.abspath.as_deref().filter(|_| self.judged)
    }

    /// Refuse with `ELOOP` when the resolved path has left the confinement
    /// root.
    ///
    /// `ELOOP` and deliberately not `EXDEV`: callers treat `EXDEV` as
    /// cross-device and fall back to copy+remove, which would launder the
    /// refusal.
    ///
    /// upstream: `syscall.c:634` (a created leaf), `:776` (leaf),
    /// `:801` (interior), `:832` (a walk that resolved entirely to a directory),
    /// each skipped while `pin_transit` holds.
    fn refuse_if_outside(&self, arrival: crate::confinement::Arrival) -> io::Result<()> {
        if !self.judged || self.pin_transit {
            return Ok(());
        }
        let Some(abspath) = self.abspath.as_deref() else {
            return Ok(());
        };
        if crate::confinement::outside_session_root(
            abspath,
            crate::confinement::PathKind::Confined,
            arrival,
        ) {
            return Err(io::Error::from_raw_os_error(libc::ELOOP));
        }
        Ok(())
    }
}

/// Split a recognised fd-pin prefix off `path`, returning the tail - empty for
/// the pin directory itself, otherwise starting with `/`. `None` when `path` is
/// not in an fd-pin namespace.
///
/// `/dev/stdin`, `/dev/stdout` and `/dev/stderr` map to the tails `/0`, `/1`
/// and `/2`; any other `/dev/` path is not a pin.
///
/// upstream: `syscall.c:196-263` `fd_pin_tail()`.
fn fd_pin_tail(path: &Path) -> Option<&[u8]> {
    use std::os::unix::ffi::OsStrExt as _;

    let p = path.as_os_str().as_bytes();
    if let Some(s) = p.strip_prefix(b"/dev/") {
        if let Some(t) = s.strip_prefix(b"fd") {
            return (t.is_empty() || t[0] == b'/').then_some(t);
        }
        return match s {
            b"stdin" => Some(b"/0"),
            b"stdout" => Some(b"/1"),
            b"stderr" => Some(b"/2"),
            _ => None,
        };
    }
    let s = p.strip_prefix(b"/proc/")?;
    let s = if s.starts_with(b"self/") {
        &s[4..]
    } else {
        let digits = s.iter().take_while(|b| b.is_ascii_digit()).count();
        if digits == 0 || s.get(digits) != Some(&b'/') {
            return None;
        }
        &s[digits..]
    };
    let t = s.strip_prefix(b"/fd")?;
    (t.is_empty() || t[0] == b'/').then_some(t)
}

/// Whether a readlink target names an anonymous kernel object rather than a
/// path: what `/proc/self/fd/N` reads as for a pipe, socket or anon inode.
///
/// upstream: `syscall.c:688-690`.
fn is_kernel_object_target(target: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;

    let t = target.as_os_str().as_bytes();
    t.starts_with(b"pipe:[") || t.starts_with(b"socket:[") || t.starts_with(b"anon_inode:")
}

/// Whether a symlink met at `name` under `abspath` is one of the kernel's own
/// `/proc/self` or `/dev/{fd,stdin,stdout,stderr}` links.
///
/// In a user namespace those links can report the overflow uid, which is
/// neither root nor the euid, so the ownership test would refuse the very
/// pins a namespaced run hands rsync.
///
/// upstream: `syscall.c:655-661` `namespace_pin`.
fn is_namespace_pin(abspath: Option<&Path>, name: &OsStr) -> bool {
    match abspath {
        Some(abs) if abs == Path::new("/proc") => name == OsStr::new("self"),
        Some(abs) if abs == Path::new("/dev") => ["fd", "stdin", "stdout", "stderr"]
            .iter()
            .any(|pin| name == OsStr::new(pin)),
        _ => false,
    }
}

/// Flags for a dirfd the walk only *steps through*, never hands back.
///
/// # Why `O_PATH`
///
/// Upstream 3.5.1 opens intermediates with `directory_traverse_flags()`, which
/// is `O_PATH|O_DIRECTORY` where `O_PATH` exists (`syscall.c:102-111`, used at
/// `syscall.c:498` and `:807`), so the Linux arm matches upstream.
///
/// `O_PATH` also matters for Landlock. Upstream confines a daemon with
/// **chroot**, which relocates `/`; oc confines with **Landlock**, which does
/// not. The walk from `/` must step through `/`, `/tmp`, `/tmp/.tmpXXXX`, ...,
/// none of which the ruleset grants. In Landlock's model
/// `openat(O_RDONLY|O_DIRECTORY)` is an access needing
/// `LANDLOCK_ACCESS_FS_READ_DIR`, while `O_PATH` names a location and needs
/// nothing, so only `O_PATH` lets the walk reach a leaf inside the granted tree.
///
/// `O_PATH` is the minimum privilege traversal requires - POSIX traversal
/// needs `x`, not `r`.
///
/// # What is preserved
///
/// EVERY CHECK is byte-identical; only the intermediate open MODE changes:
/// the per-component `statat(AT_SYMLINK_NOFOLLOW)`, the
/// [`symlink_owner_is_trusted`] test and its `ELOOP`, the hop budget, the
/// interior-non-directory `ENOTDIR`, the confinement predicate at the leaf, and
/// the leaf itself opened with the CALLER's flags. Pinned by
/// `every_check_survives_the_o_path_traversal`.
///
/// ⚠ `O_PATH`'s exemption is a kernel property, not a promise - measured
/// permissive on Linux 7.1.5. A kernel that began governing `O_PATH` opens
/// under Landlock would refuse these exactly as it refuses `O_RDONLY` today,
/// which fails CLOSED: the walk stops and nothing escapes.
#[cfg(target_os = "linux")]
pub(crate) fn traversal_dir_flags() -> OFlags {
    OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC
}

/// Non-Linux arm: `O_RDONLY|O_DIRECTORY`, upstream's fallback where `O_PATH`
/// is unavailable.
///
/// Deviation from upstream: a platform that does define `O_PATH` (e.g.
/// FreeBSD 14) gets `O_PATH|O_DIRECTORY` from upstream but `O_RDONLY` here.
///
/// upstream: `syscall.c:102-111` `directory_traverse_flags()`.
#[cfg(not(target_os = "linux"))]
pub(crate) fn traversal_dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC
}

/// [`traversal_dir_flags`] as the raw `open(2)` flag word, for the resolvers
/// that issue the call through `libc` rather than `rustix`.
///
/// A directory fd held only for traversal, `fchdir()` or as `*at()` authority
/// needs search permission, not read: on Linux it is `O_PATH`, so a mode 0111
/// parent or a 0333 destination can still be walked and written beneath.
///
/// upstream: `syscall.c:102-111` `directory_traverse_flags()`.
pub(crate) fn traversal_dir_raw_flags() -> libc::c_int {
    traversal_dir_flags().bits() as libc::c_int
}

/// Whether the walk's anchor must be reopened before it is handed back.
///
/// True exactly where [`traversal_dir_flags`] returns an `O_PATH` descriptor,
/// which names a location rather than being a working directory handle.
const fn traversal_is_by_location() -> bool {
    cfg!(target_os = "linux")
}

/// Open the walk's starting directory: `/` for an absolute path, `.` otherwise.
///
/// `flags` comes from [`traversal_dir_flags`]; upstream opens the same two
/// directories with the same meaning at `syscall.c:558-564`.
fn open_start_dir(absolute: bool, flags: OFlags) -> io::Result<OwnedFd> {
    // `openat` with `CWD`, never the legacy `open`: on x86_64 rustix issues
    // the raw `SYS_open` for the no-dirfd form, and the daemon's seccomp
    // allowlist admits only the `*at` variants, so a plain `open` is EPERM'd
    // inside a worker. `openat(AT_FDCWD, p, ..)` is the same operation.
    walk_openat(
        rustix::fs::CWD,
        OsStr::new(if absolute { "/" } else { "." }),
        flags,
        Mode::empty(),
    )
}

/// The actionable diagnostic upstream prints when the walk refuses a symlink
/// owned by an untrusted user.
///
/// upstream: `syscall.c:665-670` - `rprintf(FERROR, ...)` in
/// `ona_open()`, ahead of the `ELOOP`.
pub const UNTRUSTED_SYMLINK_REFUSAL: &str = "refusing to follow a symlink owned by an untrusted \
     user; use --insecure-links locally or \"insecure links = yes\" in a daemon module ONLY if \
     every path component is trusted";

/// Report a refused untrusted-owner symlink on the error channel, as
/// upstream's `rprintf(FERROR, ...)` does before the walk fails with `ELOOP`.
fn report_untrusted_symlink() {
    logging::emit_info_coded(
        logging::InfoFlag::Misc,
        0,
        logging::LogCode::Error,
        UNTRUSTED_SYMLINK_REFUSAL.to_owned(),
    );
}

/// Open an fd-directory entry that names a kernel object.
///
/// The entry is reopened without `O_NOFOLLOW` so the kernel applies the
/// caller's flags to the object itself; a descriptor that turned out to be a
/// regular file or directory - the entry was swapped for a filesystem object
/// between the readlink and the open - is refused. Under a `--confine-root` the
/// object is refused outright: an anonymous object cannot be shown to live
/// beneath the root.
///
/// upstream: `syscall.c:691-716`.
fn open_kernel_object(
    dirfd: BorrowedFd<'_>,
    name: &OsStr,
    is_last: bool,
    flags: OFlags,
    mode: Mode,
) -> io::Result<OwnedFd> {
    if !is_last {
        return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
    }
    if crate::confinement::session_local_confine_root().is_some() {
        return Err(io::Error::from_raw_os_error(libc::ENOENT));
    }
    let file = std::fs::File::from(walk_openat(
        dirfd,
        name,
        (flags - OFlags::NOFOLLOW) | OFlags::CLOEXEC,
        mode,
    )?);
    match file.metadata() {
        Ok(meta) if !meta.is_file() && !meta.is_dir() => Ok(OwnedFd::from(file)),
        _ => Err(io::Error::from_raw_os_error(libc::ELOOP)),
    }
}

/// Open the walk's final component with the caller's flags.
///
/// `O_NOFOLLOW` is added unconditionally, but by this point the component is
/// already known not to be a symlink - the walk resolved that above. It is a
/// race backstop, closing the window between the `statat` and this `openat`,
/// not the leaf policy.
///
/// upstream: `syscall.c:780`.
fn open_final(
    dirfd: BorrowedFd<'_>,
    name: &OsStr,
    flags: OFlags,
    mode: Mode,
) -> io::Result<OwnedFd> {
    walk_openat(
        dirfd,
        name,
        flags | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        mode,
    )
}

/// Walk `path` component-by-component and open its final component.
///
/// This is the whole resolver. Every component - **parents and leaf alike** -
/// is inspected with `AT_SYMLINK_NOFOLLOW` and then classified by one rule: a
/// symlink owned by uid 0 or the euid is the operator's own layout and is
/// followed (its target spliced into the remaining path, an absolute target
/// restarting the walk at `/`), and a symlink owned by anyone else is refused.
/// Only a component that is *not* a symlink is opened.
///
/// The leaf is not a special case, and that is the point. Upstream applies the
/// ownership test to `is_last` exactly as it does to a parent - see the
/// contract at `syscall.c:477-479`: "refusing to traverse any symlink (parent
/// or leaf) not owned by uid 0 or our euid. A trusted-owned symlink (e.g.
/// root's `/var/log -> /data/log`) is still followed; an untrusted one fails
/// `ELOOP`." Refusing every leaf symlink instead would break the operator's own
/// `/var/log -> /data/log`, which is the ordinary case this resolver exists to
/// keep working.
///
/// # Upstream Reference
///
/// - `syscall.c:494` `ona_open()` - this walk. The loop at `:588`,
///   the `O_CREAT` leaf arm at `:612-639`, the ownership test at `:665`, the
///   splice at `:719-762`, the `is_last` open at `:767-780`, and the
///   `S_ISDIR`/`ENOTDIR` guard on interior components at `:790`.
/// - `syscall.c:860` `open_no_attacker_symlinks()` - `ona_open` on
///   the full path, which is `operator_open_with`.
/// - `syscall.c:980` `owner_walk_parent()` - the same `ona_open` on
///   the *parent directory*, which is [`owner_trusted_parent`]. One walk, two
///   entry points; the difference is only what path each hands it.
///
/// # Errors
///
/// - `ELOOP` when a component is a symlink owned by an untrusted uid, or the
///   hop budget is exhausted. This is the security refusal, and it is
///   deliberately not `EXDEV`: callers treat `EXDEV` as cross-device and fall
///   back to copy+remove, which would defeat the refusal.
/// - `ENOTDIR` when an interior component is not a directory.
/// - Otherwise the `openat`/`statat`/`readlinkat` errno verbatim.
fn owner_walk_open(
    path: &Path,
    flags: OFlags,
    mode: Mode,
    kind: crate::confinement::PathKind,
) -> io::Result<OwnedFd> {
    let mut discarded = None;
    owner_walk_open_tracked(path, flags, mode, kind, None, &mut discarded)
}

/// The directory a relative walk starts from, in place of the process cwd.
///
/// Upstream's sender `chdir`s into the `--files-from` base before it walks a
/// list entry, so the walk starts there and the confinement tracker is seeded
/// with that directory's PHYSICAL path (`getcwd()`). oc does not `chdir`; the
/// base is held open instead and its physical path carried alongside.
///
/// upstream: `syscall.c:531` - the `getcwd()` seed.
pub(crate) struct WalkBase<'a> {
    /// The held base directory.
    pub(crate) dir: BorrowedFd<'a>,
    /// Its physical absolute path.
    pub(crate) physical: &'a Path,
}

/// [`owner_walk_open`], additionally reporting where the walk actually landed.
///
/// `resolved` receives the physical absolute path of the opened component, and
/// only while the tracker is live - a [`Confined`](crate::confinement::PathKind::Confined)
/// walk in a session that has a confinement root. Every other walk leaves it
/// `None`, which is upstream's `pabs[0] == '\0'` and means "nothing to judge".
///
/// A relative `path` starts at `base` when one is given, else at the cwd.
///
/// upstream: `syscall.c:494` `ona_open()` with its `out_abs` /
/// `out_cap` pair.
pub(crate) fn owner_walk_open_tracked(
    path: &Path,
    flags: OFlags,
    mode: Mode,
    kind: crate::confinement::PathKind,
    base: Option<&WalkBase<'_>>,
    resolved: &mut Option<PathBuf>,
) -> io::Result<OwnedFd> {
    let base = base.filter(|_| !path.is_absolute());
    // upstream: syscall.c:505-507 - "Opted out (local --insecure-links, or a
    // daemon module with `insecure links = yes`): restore the legacy
    // symlink-following open." The test sits at the top of ona_open(), so it
    // covers open_no_attacker_symlinks() and owner_walk_parent() alike; the
    // single short-circuit here covers this walk's two entry points for the
    // same reason. Opting out is not "confine less" - it is the pre-3.4.3
    // resolver verbatim, which is what the option promises.
    if crate::confinement::session_optout_allowed() {
        // `owner_trusted_parent` hands the walk an EMPTY parent for a bare
        // relative leaf ("rsync.log"), which the walk below resolves by
        // starting at ".". A plain open() has no such convention and would
        // report ENOENT, so the same meaning has to be spelled out here.
        let target = if path.as_os_str().is_empty() {
            Path::new(".")
        } else {
            path
        };
        // `openat`/`CWD` for the same seccomp reason as `open_start_dir`.
        let start = base.map_or(rustix::fs::CWD, |base| base.dir);
        return walk_openat(start, target.as_os_str(), flags, mode);
    }

    let mut pending = walk_components(path);
    let by_location = traversal_is_by_location();
    let traverse = traversal_dir_flags();
    let mut dirfd = match base {
        Some(base) => base.dir.try_clone_to_owned()?,
        None => open_start_dir(path.is_absolute(), traverse)?,
    };
    let mut hops = MAX_SYMLINK_HOPS;
    let mut tracker = AbsPathTracker::start(path, kind, base)?;

    while !pending.is_empty() {
        let name = pending.remove(0);
        let is_last = pending.is_empty();

        let stat = match at_syscalls::fstatat_nofollow(dirfd.as_fd(), name.as_os_str()) {
            Ok(stat) => stat,
            // upstream: syscall.c:612-639 - the leaf may legitimately not exist
            // yet under O_CREAT (the `--log-file=/tmp/dir/rsync.log` shape).
            // Open it with O_NOFOLLOW so a leaf raced into a symlink between
            // this failed stat and the open is still refused.
            Err(error)
                if is_last
                    && error.raw_os_error() == Some(libc::ENOENT)
                    && flags.contains(OFlags::CREATE) =>
            {
                // upstream: syscall.c:630-634 - the confinement is checked on
                // this arm too. A create is exactly where a redirected leaf
                // does its damage, so skipping it here would leave the
                // `--partial-dir`/`--temp-dir` shapes unconfined.
                tracker.step(&name);
                tracker.refuse_if_outside(crate::confinement::Arrival::Final)?;
                *resolved = tracker.resolved().map(Path::to_path_buf);
                match open_final(dirfd.as_fd(), name.as_os_str(), flags, mode) {
                    Ok(fd) => return Ok(fd),
                    // On macOS XNU/APFS, two processes racing `openat(O_CREAT | O_NOFOLLOW)`
                    // on a non-existent leaf can fail the loser with `ENOENT` even though the
                    // winner just created the file. Re-check `fstatat_nofollow`: if the leaf
                    // now exists, retry `open_final` (which keeps `O_NOFOLLOW` so a raced
                    // symlink is still refused); if `fstatat_nofollow` still fails, return
                    // the original `ENOENT`.
                    #[cfg(target_os = "macos")]
                    Err(open_err)
                        if open_err.raw_os_error() == Some(libc::ENOENT)
                            && at_syscalls::fstatat_nofollow(dirfd.as_fd(), name.as_os_str())
                                .is_ok() =>
                    {
                        return open_final(dirfd.as_fd(), name.as_os_str(), flags, mode);
                    }
                    Err(open_err) => return Err(open_err),
                }
            }
            Err(error) => return Err(error),
        };
        // upstream: syscall.c ona_open() - an exclusive create refuses any
        // entry at the name, a symlink that leads nowhere included.
        if is_last && flags.contains(OFlags::CREATE | OFlags::EXCL) {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }

        if stat.is_symlink() {
            // upstream: syscall.c:665 - an other-uid symlink is the attacker's
            // and is refused; uid 0 or our own euid is the operator's own
            // layout and is followed. This arm is reached for the leaf too.
            if !symlink_owner_is_trusted(judged_symlink_owner(name.as_os_str(), stat.uid()))
                && !is_namespace_pin(tracker.anchored(), &name)
            {
                report_untrusted_symlink();
                return Err(io::Error::from_raw_os_error(libc::ELOOP));
            }
            if hops == 0 {
                return Err(io::Error::from_raw_os_error(libc::ELOOP));
            }
            hops -= 1;

            let target = at_syscalls::readlinkat(dirfd.as_fd(), name.as_os_str())?;
            // upstream: syscall.c:685-717 - standing in an fd
            // directory, a link to a pipe, socket or anon inode names a kernel
            // object, not a path to splice. Process substitution hands rsync
            // exactly these (`--log-file=>(...)` is `/dev/fd/63`).
            if tracker
                .anchored()
                .is_some_and(|abs| fd_pin_tail(abs) == Some(&b""[..]))
                && is_kernel_object_target(&target)
            {
                return open_kernel_object(dirfd.as_fd(), &name, is_last, flags, mode);
            }
            if target.is_absolute() {
                // upstream: syscall.c:750 "followed an absolute target: restart from /".
                dirfd = open_start_dir(true, traverse)?;
                prepend_components(&mut pending, &target);
                let rebuilt: PathBuf = std::iter::once(OsStr::new("/"))
                    .chain(pending.iter().map(OsString::as_os_str))
                    .collect();
                tracker.restart_at_root(&rebuilt);
                continue;
            }
            prepend_components(&mut pending, &target);
            continue;
        }

        if is_last {
            // upstream: syscall.c:772-776 - `abspath_step()` then
            // `abspath_outside_confinement(abspath, 1)`: the completed target,
            // so an ancestor of the root is outside here.
            tracker.step(&name);
            tracker.refuse_if_outside(crate::confinement::Arrival::Final)?;
            *resolved = tracker.resolved().map(Path::to_path_buf);
            return open_final(dirfd.as_fd(), name.as_os_str(), flags, mode);
        }
        // upstream: syscall.c:795-801 - an interior component is
        // judged too, with `final` clear: an absolute walk passes through the
        // root's own ancestors on the way down, but a path that has DIVERGED
        // is refused before the walk descends any further.
        tracker.step(&name);
        tracker.refuse_if_outside(crate::confinement::Arrival::Descending)?;

        // upstream: syscall.c:790 - an interior component that is not a
        // directory is ENOTDIR, not a silent stop.
        if !stat.is_dir() {
            return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        dirfd = open_dir_component(dirfd.as_fd(), name.as_os_str(), traverse)?;
    }

    // No components at all (`/`, `.`, or empty): the start directory is itself
    // the answer. Reached via `owner_trusted_parent` for a bare relative leaf
    // such as `rsync.log`, whose parent is "" and whose anchor is therefore ".".
    //
    // The anchor is the RESULT on this arm rather than a step, so it has to
    // carry the caller's flags: `traversal_dir_flags` may have opened it
    // `O_PATH`, which names a location and is not a working descriptor. The
    // reopen is the same open the caller would have got before, and it is
    // subject to the sandbox exactly as that one was.
    //
    // upstream: syscall.c:831-832 - a directory open that ends here
    // has arrived, so an ancestor of the root is outside.
    if flags.contains(OFlags::DIRECTORY) {
        tracker.refuse_if_outside(crate::confinement::Arrival::Final)?;
    }
    *resolved = tracker.resolved().map(Path::to_path_buf);
    if by_location {
        return walk_openat(
            dirfd.as_fd(),
            OsStr::new("."),
            flags | OFlags::CLOEXEC,
            mode,
        );
    }
    Ok(dirfd)
}

/// Open the parent directory of `path` via the ownership walk.
///
/// Returns the parent descriptor plus the final component, ready for a `*at`
/// operation. The leaf is deliberately *not* resolved here: a rename or link
/// targets the name itself, so replacing a symlink sitting at that name is the
/// correct outcome, not something to refuse.
///
/// upstream: `syscall.c:980` `owner_walk_parent()` - the same walk
/// as `owner_walk_open`, handed the parent directory instead of the path.
///
/// # Errors
///
/// - `EINVAL` when `path` has no final component (`/`, `.`, `..`, or empty),
///   which no operator path being renamed onto can have.
/// - Otherwise see `owner_walk_open`.
pub fn owner_trusted_parent(path: &Path) -> io::Result<(OwnedFd, OsString)> {
    owner_trusted_parent_kind(path, crate::confinement::PathKind::Ancillary)
}

/// [`owner_trusted_parent`] with the caller's
/// [`PathKind`](crate::confinement::PathKind).
///
/// The parent walk and the confinement judgement are one decision upstream -
/// `owner_walk_parent()` reads `operator_path_resolve`, which its call sites
/// set around themselves - so a site whose path must stay under the session
/// root has to say so here. [`owner_trusted_parent`] is the
/// [`Ancillary`](crate::confinement::PathKind::Ancillary) spelling and keeps
/// its existing callers unchanged.
///
/// A [`Confined`](crate::confinement::PathKind::Confined) walk additionally
/// carries upstream's SECOND check: once the parent is resolved, the LEAF's
/// would-be absolute path is judged against the confinement root. Judging the
/// parent alone is not the same rule - an absolute walk is allowed to pass
/// through the root's own ancestors on the way down, so a parent resolving to
/// `/srv` under a root of `/srv/mod` reads as "still descending" while
/// `/srv/<leaf>` has plainly diverged. An ancillary walk leaves the tracker
/// disabled, so it reports no resolved path and that second check cannot fire
/// for it.
///
/// upstream: `syscall.c:980` `owner_walk_parent()`, and
/// `syscall.c:933` `int operator_path_resolve = 0;` - the flag this
/// parameter replaces. The leaf judgement is `syscall.c:965-973` -
/// the `snprintf(leafabs, "%s/%s", pabs, *bname)` and the
/// `abspath_outside_confinement(leafabs)` that follows it, both gated on that
/// same flag.
///
/// # Errors
///
/// - `ELOOP` when the walk refuses an untrusted-owner symlink, or when the
///   resolved leaf lands outside the confinement root.
/// - Otherwise see [`owner_trusted_parent`].
pub fn owner_trusted_parent_kind(
    path: &Path,
    kind: crate::confinement::PathKind,
) -> io::Result<(OwnedFd, OsString)> {
    owner_trusted_parent_from(path, kind, None)
}

/// [`owner_trusted_parent_kind`] with a relative `path` walked from `base`
/// instead of the process cwd; an absolute `path` ignores `base`.
pub(crate) fn owner_trusted_parent_from(
    path: &Path,
    kind: crate::confinement::PathKind,
    base: Option<&WalkBase<'_>>,
) -> io::Result<(OwnedFd, OsString)> {
    let Some(leaf) = path.file_name().map(OsStr::to_os_string) else {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    };
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let mut parent_abs = None;
    // upstream: syscall.c:952,961 - the parent is opened with
    // `directory_traverse_flags()`: it is `*at()` authority only.
    let dirfd = owner_walk_open_tracked(
        parent,
        traversal_dir_flags(),
        Mode::empty(),
        kind,
        base,
        &mut parent_abs,
    )?;
    // upstream: `if (pabs[0])` - an untracked walk has nothing to judge.
    if let Some(abs) = parent_abs
        && crate::confinement::outside_session_root(
            &abs.join(&leaf),
            crate::confinement::PathKind::Confined,
            crate::confinement::Arrival::Final,
        )
    {
        return Err(io::Error::from_raw_os_error(libc::ELOOP));
    }
    Ok((dirfd, leaf))
}

/// Create a directory at an operator-supplied path through the ownership walk.
///
/// The `mkdir` counterpart to the `operator_open_*` family: the parent chain is
/// resolved by the ownership walk and the leaf created with `mkdirat` on the
/// resulting descriptor, so a symlink planted at any component by a foreign uid
/// cannot redirect the new directory out of the tree. An existing directory at
/// the leaf is success, which makes the call idempotent across runs that reuse a
/// reserved `--partial-dir`.
///
/// # Upstream Reference
///
/// - `util1.c:1718` `handle_partial_dir()` - sets
///   `operator_path_resolve = 1` around its `do_lstat_at()`/`do_mkdir_at(dir,
///   0700)` pair precisely so the partial dir is created through the ownership
///   walk rather than by a plain path-based `mkdir`.
///
/// # Errors
///
/// Surfaces any walk error (including the refusal of a foreign-owned symlink)
/// and any `mkdirat` error other than `EEXIST`.
pub fn operator_mkdir(path: &Path, mode: u32) -> io::Result<()> {
    operator_mkdir_kind(
        path,
        mode,
        crate::confinement::PathKind::Ancillary,
        Exists::AnyEntry,
    )
}

/// Which existing leaf an `EEXIST` from `mkdirat` accepts as success.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Exists {
    /// Any entry, as `copy_valid_path()` and `handle_partial_dir()` take it
    /// (backup.c:412, util1.c:1718).
    AnyEntry,
    /// Only a directory, as `make_path()` takes it (util1.c:245-247): an
    /// existing file keeps the `EEXIST`.
    DirectoryOnly,
}

/// Whether `path` ends in a `..` component, which names no leaf of its own.
fn ends_in_parent_dir(path: &Path) -> bool {
    path.components().next_back() == Some(Component::ParentDir)
}

/// The body behind [`operator_mkdir`] and the per-component step of
/// [`operator_create_dir_all_kind`], with the confinement decision handed in
/// rather than duplicated.
///
/// There is no public single-component `_confined` spelling: every operator
/// path oc creates a directory at under a confinement root is a `--backup-dir`
/// chain, and upstream builds those with `make_path()`, which is the recursive
/// form.
fn operator_mkdir_kind(
    path: &Path,
    mode: u32,
    kind: crate::confinement::PathKind,
    exists: Exists,
) -> io::Result<()> {
    // upstream: syscall.c:948 owner_walk_parent() takes the text after the
    // last slash as the leaf, so a path ending in `..` reaches
    // `mkdirat(dfd, "..")`. That reports EEXIST, which both callers accept for
    // a directory (util1.c:245-247, backup.c:412-416). `Path::file_name()` has
    // no leaf to hand over for such a path, so the directory is resolved by
    // the same walk instead, which also judges where the `..` really lands.
    if ends_in_parent_dir(path) {
        return owner_walk_open(path, traversal_dir_flags(), Mode::empty(), kind).map(drop);
    }
    let (parent, leaf) = owner_trusted_parent_kind(path, kind)?;
    match rustix::fs::mkdirat(
        &parent,
        leaf.as_os_str(),
        // `RawMode` is u16 on macOS and u32 on Linux, so route the cast through
        // it rather than naming either width here.
        Mode::from_bits_truncate(mode as rustix::fs::RawMode),
    ) {
        Ok(()) => Ok(()),
        Err(Errno::EXIST)
            if exists == Exists::AnyEntry
                || rustix::fs::statat(&parent, leaf.as_os_str(), rustix::fs::AtFlags::empty())
                    .is_ok_and(|st| rustix::fs::FileType::from_raw_mode(st.st_mode).is_dir()) =>
        {
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

/// Recursive directory create that issues `mkdirat` for every component.
///
/// Mirrors [`std::fs::create_dir_all`]'s contract - build missing ancestors,
/// treat an existing directory as success - but routes each component through
/// [`operator_mkdir`], so the syscall is always `mkdirat` and never the legacy
/// `mkdir(2)`.
///
/// The daemon worker's seccomp allowlist admits only the `*at` syscall
/// variants. On x86_64 glibc lowers `mkdir()` to the legacy `SYS_mkdir`, which
/// that allowlist omits, so a bare `create_dir_all` is refused with `EPERM`;
/// aarch64 has no legacy form to lower to and succeeds either way. That split
/// is why the defect is invisible on one architecture.
///
/// # Errors
///
/// Surfaces any walk or `mkdirat` error. Only a missing ancestor is recursed
/// on; every other failure is reported as-is so a refused component stays
/// refused rather than being retried unconfined.
pub fn operator_create_dir_all(path: &Path, mode: u32) -> io::Result<()> {
    operator_create_dir_all_kind(
        path,
        mode,
        crate::confinement::PathKind::Ancillary,
        Exists::AnyEntry,
    )
}

/// [`operator_create_dir_all`] with `make_path()`'s rule for an existing
/// component: `EEXIST` is success only for a directory, so a regular file
/// where a directory is needed fails with that `EEXIST`.
///
/// # Upstream Reference
///
/// - `util1.c:242-247` `make_path()` - `do_mkdir_at()`, then an
///   `EEXIST` whose `do_stat()` is not a directory is an error, and `errno`
///   is left as `EEXIST` for `main.c:872-875`'s `mkdir %s failed`.
///
/// # Errors
///
/// As [`operator_create_dir_all`], plus `EEXIST` for an existing non-directory.
pub fn operator_make_path(path: &Path, mode: u32) -> io::Result<()> {
    operator_create_dir_all_kind(
        path,
        mode,
        crate::confinement::PathKind::Ancillary,
        Exists::DirectoryOnly,
    )
}

/// [`operator_create_dir_all`] additionally bound to the session's confinement
/// root, judging every component and not only the deepest.
///
/// The `--backup-dir` parent chain. Upstream builds it with the same
/// `do_mkdir_at()` as the partial dir, but under `make_backup()`'s
/// `operator_path_resolve`, where `owner_walk_parent()` also judges the
/// resolved leaf against the confinement root. That second half is what this
/// spelling adds, and it is load-bearing for a backup: a non-chrooted daemon
/// owns everything it creates, so a directory symlink standing where the
/// operator named `--backup-dir` is TRUSTED-owned by construction and the
/// ownership half follows it by design. Without the root check the daemon
/// creates the backup subtree - and, tiers later, deposits an in-module file's
/// pre-transfer bytes - outside the module it serves.
///
/// # Upstream Reference
///
/// - `backup.c:980-994` `make_backup()` - `operator_path_resolve =
///   1` around the WHOLE backup, `copy_valid_path()`'s directory creation
///   included.
/// - `backup.c:412` `copy_valid_path()` - `do_mkdir_at(backup_dir_buf,
///   ACCESSPERMS)` per new element, and `backup.c:498` `make_path()` for the
///   backup root, which is `do_mkdir_at()` again (`util1.c:242`).
/// - `util1.c:211` `make_path()` - the per-component
///   `do_mkdir_at()` loop this mirrors.
/// - `syscall.c:2626-2638` `do_mkdir_at()` under
///   `operator_path_resolve` - `owner_walk_parent()`, then `mkdirat`.
/// - `syscall.c:965-973` - the resolved-leaf confinement judgement
///   inside `owner_walk_parent()`.
///
/// # Errors
///
/// As [`operator_create_dir_all`], plus the `ELOOP` reported when a resolved
/// component lands outside the confinement root.
pub fn operator_create_dir_all_confined(path: &Path, mode: u32) -> io::Result<()> {
    operator_create_dir_all_kind(
        path,
        mode,
        crate::confinement::PathKind::Confined,
        Exists::AnyEntry,
    )
}

/// The shared body of the two `operator_create_dir_all*` spellings.
fn operator_create_dir_all_kind(
    path: &Path,
    mode: u32,
    kind: crate::confinement::PathKind,
    exists: Exists,
) -> io::Result<()> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    match operator_mkdir_kind(path, mode, kind, exists) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let parent = path.parent().ok_or(error)?;
            operator_create_dir_all_kind(parent, mode, kind, exists)?;
            // upstream: util1.c:281-282 make_path() - once it has made an
            // ancestor, every later `do_mkdir_at()` failure is an error, the
            // EEXIST of a trailing `..` included.
            if ends_in_parent_dir(path) {
                return Err(io::Error::from_raw_os_error(libc::EEXIST));
            }
            operator_mkdir_kind(path, mode, kind, exists)
        }
        Err(error) => Err(error),
    }
}

/// Rename `old_path` to `new_path` with both endpoints resolved by the
/// ownership walk.
///
/// This is the operator-path counterpart to
/// [`confined_rename`](crate::confined_rename): that one confines beneath a
/// transfer root, this one trusts by ownership so an operator directory outside
/// the tree still works. Each side is walked independently, mirroring upstream.
///
/// # Upstream Reference
///
/// - `syscall.c:2435` `do_rename_at()` under `operator_path_resolve`
///   - `owner_walk_parent` on each side, then `renameat`.
/// - `backup.c:492-511` `make_backup()` - the caller that sets the
///   operator-path mode around the backup rename.
///
/// # Errors
///
/// Propagates the walk's refusal (`ELOOP`) or the `renameat(2)` errno.
pub fn operator_rename(old_path: &Path, new_path: &Path, replace: bool) -> io::Result<()> {
    let (old_dirfd, old_leaf) = owner_trusted_parent(old_path)?;
    let (new_dirfd, new_leaf) = owner_trusted_parent(new_path)?;
    crate::renameat(
        old_dirfd.as_fd(),
        &old_leaf,
        new_dirfd.as_fd(),
        &new_leaf,
        replace,
    )
}

/// [`operator_rename`] additionally bound to the session's confinement root.
///
/// The rename tier of the same `--backup-dir` backup as
/// [`operator_link_confined`], and the tier that actually runs wherever the
/// link tier cannot: a `--backup-dir` on another mount, a non-regular
/// pre-image, or a receiver whose nested-path link is refused by its own
/// beneath-confinement. A trusted-owned directory symlink standing at the
/// backup dir sends the destination's pre-transfer bytes out of the module
/// wholesale, since the rename MOVES the inode rather than copying it.
///
/// # Upstream Reference
///
/// - `backup.c:986-994` `make_backup()` - `operator_path_resolve =
///   1` around the whole backup.
/// - `syscall.c:2435` `do_rename_at()` under
///   `operator_path_resolve`.
///
/// # Errors
///
/// - `ELOOP` when a component is an untrusted-owner symlink, or when either
///   resolved endpoint lands outside the confinement root. Deliberately not
///   `EXDEV`: callers treat that as cross-device and fall back to copy+remove,
///   which would launder the refusal.
/// - Otherwise the `renameat(2)` errno.
pub fn operator_rename_confined(old_path: &Path, new_path: &Path, replace: bool) -> io::Result<()> {
    let kind = crate::confinement::PathKind::Confined;
    let (old_dirfd, old_leaf) = owner_trusted_parent_kind(old_path, kind)?;
    let (new_dirfd, new_leaf) = owner_trusted_parent_kind(new_path, kind)?;
    crate::renameat(
        old_dirfd.as_fd(),
        &old_leaf,
        new_dirfd.as_fd(),
        &new_leaf,
        replace,
    )
}

/// [`operator_rename_confined`] with relative endpoints walked from a held
/// base directory instead of the process cwd.
///
/// Upstream's receiver has `chdir`ed into the destination, so a backup's
/// relative names start their ownership walk there. oc does not `chdir`; the
/// destination is held open as `base` and its physical path, `base_physical`,
/// seeds the confinement tracker exactly as `getcwd()` does upstream. An
/// absolute endpoint (an absolute `--backup-dir`) walks from `/` as before.
///
/// upstream: `syscall.c:2431-2452` `do_rename_at()` under
/// `operator_path_resolve`.
///
/// # Errors
///
/// As [`operator_rename_confined`].
pub fn operator_rename_confined_at(
    base: BorrowedFd<'_>,
    base_physical: &Path,
    old_path: &Path,
    new_path: &Path,
    replace: bool,
) -> io::Result<()> {
    let base = WalkBase {
        dir: base,
        physical: base_physical,
    };
    let kind = crate::confinement::PathKind::Confined;
    let (old_dirfd, old_leaf) = owner_trusted_parent_from(old_path, kind, Some(&base))?;
    let (new_dirfd, new_leaf) = owner_trusted_parent_from(new_path, kind, Some(&base))?;
    crate::renameat(
        old_dirfd.as_fd(),
        &old_leaf,
        new_dirfd.as_fd(),
        &new_leaf,
        replace,
    )
}

/// [`operator_link_confined`] with relative endpoints walked from a held base
/// directory; see [`operator_rename_confined_at`] for the base contract.
///
/// upstream: `syscall.c:1572-1605` `do_link_at()` under
/// `operator_path_resolve`.
///
/// # Errors
///
/// As [`operator_link_confined`].
pub fn operator_link_confined_at(
    base: BorrowedFd<'_>,
    base_physical: &Path,
    old_path: &Path,
    new_path: &Path,
) -> io::Result<()> {
    let base = WalkBase {
        dir: base,
        physical: base_physical,
    };
    let kind = crate::confinement::PathKind::Confined;
    let (old_dirfd, old_leaf) = owner_trusted_parent_from(old_path, kind, Some(&base))?;
    let (new_dirfd, new_leaf) = owner_trusted_parent_from(new_path, kind, Some(&base))?;
    crate::linkat(old_dirfd.as_fd(), &old_leaf, new_dirfd.as_fd(), &new_leaf)
}

/// Hard-links `old_path` to `new_path` through the ownership walk, bound to
/// the session's confinement root.
///
/// The `--backup-dir` link tier. Ownership alone cannot bound this: a
/// non-chrooted daemon writes everything it creates as its own uid, so a
/// directory symlink standing where the operator named `--backup-dir` is
/// TRUSTED-owned by construction and the walk follows it by design. The link
/// then deposits a second name for the destination's pre-transfer inode outside
/// the module, and the temp-to-destination rename that follows leaves that name
/// holding the only copy of the pre-image. Ownership decides whether to follow;
/// the root decides whether the landing site is acceptable.
///
/// # Upstream Reference
///
/// - `backup.c:986-994` `make_backup()` - `operator_path_resolve =
///   1` around the WHOLE backup, so it covers `link_or_rename()`'s link tier
///   and not only the rename it falls back to.
/// - `backup.c:757-778` `link_or_rename()` - `do_link_at` first.
/// - `syscall.c:1572` `do_link_at()` under `operator_path_resolve`.
///
/// # Errors
///
/// - `ELOOP` when a component is an untrusted-owner symlink, or when either
///   resolved endpoint lands outside the confinement root.
/// - Otherwise the `linkat(2)` errno - notably `EXDEV`, which the caller treats
///   as its signal to fall through to the rename tier.
pub fn operator_link_confined(old_path: &Path, new_path: &Path) -> io::Result<()> {
    let kind = crate::confinement::PathKind::Confined;
    let (old_dirfd, old_leaf) = owner_trusted_parent_kind(old_path, kind)?;
    let (new_dirfd, new_leaf) = owner_trusted_parent_kind(new_path, kind)?;
    crate::linkat(old_dirfd.as_fd(), &old_leaf, new_dirfd.as_fd(), &new_leaf)
}

/// Create a symlink at an operator-supplied path through the ownership walk,
/// bound to the session's confinement root.
///
/// The SYMLINK tier of the backup ladder: when the pre-image is itself a
/// symlink and neither the hard-link nor the rename tier can place it (a
/// `--backup-dir` on another mount), the ladder recreates the link in the
/// backup area instead. `symlinkat(2)` never follows its own leaf - an
/// occupied name is `EEXIST` - so the exposure here is entirely in the PARENT
/// chain, which is exactly what the walk resolves and what a flipped component
/// redirects.
///
/// There is no `Ancillary` twin: every operator path oc creates a symlink at is
/// a backup path, and upstream's only `do_symlink_at()` call under
/// `operator_path_resolve` is the backup one.
///
/// # Upstream Reference
///
/// - `backup.c:920` `make_backup_inner()` - `do_symlink_at(sl, buf)`
///   for the copy-tier symlink branch, inside `make_backup()`'s
///   `operator_path_resolve = 1` window (`backup.c:980-994`).
/// - `syscall.c:1389-1400` `do_symlink_at()` under
///   `operator_path_resolve` - `owner_walk_parent()`, then the shared
///   `symlinkat` leaf create.
///
/// # Errors
///
/// - `ELOOP` when a component is an untrusted-owner symlink, or when the
///   resolved leaf lands outside the confinement root.
/// - Otherwise the `symlinkat(2)` errno, notably `EEXIST` for an occupied name.
pub fn operator_symlink_confined(target: &Path, path: &Path) -> io::Result<()> {
    let (parent, leaf) = owner_trusted_parent_kind(path, crate::confinement::PathKind::Confined)?;
    crate::symlinkat(target, parent.as_fd(), &leaf)
}

/// Unlink an operator-supplied path through the ownership walk, bound to the
/// session's confinement root.
///
/// The obstruction clear in the `--backup-dir` parent chain: an element that
/// exists but is not a directory is removed so the directory can be created in
/// its place. That removal is the most dangerous step in the chain - it is an
/// unlink whose target the attacker chose - and the confined `lstat` that
/// decided it does not protect the unlink itself, because the component can be
/// flipped in between. Both go through the walk for that reason, exactly as
/// upstream routes `validate_backup_dir()`'s `do_lstat_at()` and the
/// `delete_item()` that follows it.
///
/// `unlinkat(2)` never follows a terminal symlink, so this removes the link
/// itself and never its target - matching the `lstat`-based decision that
/// selected it.
///
/// # Upstream Reference
///
/// - `backup.c:319-348` `validate_backup_dir()` - `do_lstat_at()`,
///   then `delete_item(..., DEL_FOR_BACKUP | DEL_RECURSE)` for a non-directory.
/// - `syscall.c:1265-1276` `do_unlink_at()` under
///   `operator_path_resolve` - `owner_walk_parent()`, then `unlinkat`.
/// - `backup.c:980-994` `make_backup()` - the window both sit in.
///
/// # Errors
///
/// - `ELOOP` when a component is an untrusted-owner symlink, or when the
///   resolved leaf lands outside the confinement root.
/// - Otherwise the `unlinkat(2)` errno.
pub fn operator_remove_file_confined(path: &Path) -> io::Result<()> {
    let (parent, leaf) = owner_trusted_parent_kind(path, crate::confinement::PathKind::Confined)?;
    crate::unlinkat(parent.as_fd(), &leaf, crate::UnlinkFlags::File)
}

/// Re-materialise a device, FIFO or socket node at an operator-supplied path
/// through the ownership walk, bound to the session's confinement root.
///
/// The DEVICE tier of the backup ladder, and the last one that still resolved
/// its operator path with a path-based syscall. `mode` carries the file-type
/// bits alongside the permission bits, exactly as upstream passes `file->mode`
/// through; `dev` is the source node's `rdev` word, ignored for a FIFO or
/// socket. `fake_super` selects upstream's `am_root < 0` representation - an
/// inert `0600` regular placeholder whose privileged metadata is carried in a
/// `%stat` xattr - which is created against the SAME verified parent so the
/// confinement guarantee does not depend on which representation is in use.
///
/// Three arms, mirroring upstream:
///
/// - Opted out (`--insecure-links`, or a module with `insecure links = yes`):
///   the walk itself short-circuits to the legacy symlink-following resolution,
///   which is upstream's `return do_mknod(...)`.
/// - The walk succeeds: the node is created with `mknodat` on the held dirfd,
///   with the `mkfifoat` retry for the platforms whose `mknodat` cannot make a
///   FIFO, and an `EOPNOTSUPP` refusal for a socket, which has no
///   dirfd-relative `bind(2)`. That refusal is deliberate - re-resolving the
///   parent by path to bind a socket would launder the confinement.
/// - The walk fails: the error is returned. There is no fall-back to the
///   path-based `mknod`, because a refusal that retries unconfined is not a
///   refusal.
///
/// # Upstream Reference
///
/// - `backup.c:901-908` `make_backup_inner()` - the DEVICE branch
///   calls `do_mknod_at(buf, file->mode, sx.st.st_rdev)`.
/// - `backup.c:980-994` `make_backup()` - `operator_path_resolve =
///   1` around the WHOLE backup, so the DEVICE branch runs inside it.
/// - `syscall.c:1907-1945` `do_mknod_at()` - the
///   `operator_path_resolve` arm this mirrors, including the opt-out
///   short-circuit (1271-1272), the `dfd < 0` bail (1274-1275), the fake-super
///   placeholder (1276-1284) and the FIFO/socket retry (1288-1300).
///
/// # Errors
///
/// - `ELOOP` when a component is an untrusted-owner symlink, or when the
///   resolved leaf lands outside the confinement root.
/// - `EOPNOTSUPP` for a socket the platform cannot create beneath a dirfd.
/// - Otherwise the `mknodat(2)`/`mkfifoat(2)`/`openat(2)` errno verbatim.
pub fn operator_mknod_confined(
    path: &Path,
    mode: u32,
    dev: u64,
    fake_super: bool,
) -> io::Result<()> {
    let (parent, leaf) = owner_trusted_parent_kind(path, crate::confinement::PathKind::Confined)?;
    if fake_super {
        return at_syscalls::fake_super_placeholder_at(parent.as_fd(), &leaf);
    }
    at_syscalls::mknodat_with_retry(parent.as_fd(), leaf.as_os_str(), mode, dev)
}

/// Open `path` with every component resolved by the ownership walk.
///
/// One policy applies end to end, leaf included: follow a symlink owned by uid
/// 0 or our euid, refuse any other-uid one. Both directions matter here.
///
/// - It **defends** the `/tmp/attackerdir/rsync.log` shape, where a parent is
///   flipped to a symlink and the leaf does not exist yet - so there is nothing
///   for a leaf-only `O_NOFOLLOW` to reject.
/// - It **permits** the operator's own `/var/log -> /data/log`. Refusing every
///   leaf symlink would break the ordinary administrative layout this resolver
///   exists to keep working, which is why upstream tests it
///   (`operator-path-log-file`, the SAME-UID abs-leaf cell).
///
/// # Upstream Reference
///
/// - `syscall.c:477-479` - the contract in upstream's own words:
///   "refusing to traverse any symlink (parent or leaf) not owned by uid 0 or
///   our euid. A trusted-owned symlink (e.g. root's `/var/log -> /data/log`) is
///   still followed; an untrusted one fails `ELOOP`."
/// - `syscall.c:860` `open_no_attacker_symlinks()` - the public
///   entry point this mirrors, used for the opens that are not confined beneath
///   a root (`--log-file`, `--*-from`, lock/motd - `syscall.c:326`).
///
/// # Errors
///
/// - `EINVAL` when `path` has no final component.
/// - Otherwise see `owner_walk_open`.
fn operator_open_with(path: &Path, flags: OFlags, mode: Mode) -> io::Result<std::fs::File> {
    operator_open_kind(path, flags, mode, crate::confinement::PathKind::Ancillary)
}

/// `operator_open_with` with the caller's [`PathKind`](crate::confinement::PathKind).
///
/// Upstream expresses the same distinction as a global toggled around each call
/// site; passing it makes an unstated answer a compile error instead of a
/// control-flow accident.
fn operator_open_kind(
    path: &Path,
    flags: OFlags,
    mode: Mode,
    kind: crate::confinement::PathKind,
) -> io::Result<std::fs::File> {
    // `/`, `.` and `..` name a directory, never a file to open; the walk would
    // otherwise hand back its own anchor.
    if path.file_name().is_none() {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    owner_walk_open(path, flags, mode, kind).map(std::fs::File::from)
}

/// Open an operator-supplied DIRECTORY through the ownership walk.
///
/// This is upstream's `open_no_attacker_symlinks_dirfd(dir)`: the directory is
/// opened for traversal only (`O_PATH` on Linux), so a searchable but
/// unreadable directory resolves. Its one load-bearing caller is
/// `change_dir()`: a non-chrooted
/// daemon enters its module root through this walk rather than a plain
/// `chdir`, so a symlink an attacker planted at any component of the
/// configured `path =` is refused while the operator's own
/// `/backup -> /mnt/disk` is still followed. The trust signal is authority
/// (owned by uid 0 or our euid), not location, because an operator path may
/// legitimately point anywhere.
///
/// # Upstream Reference
///
/// - `syscall.c:919-922` `open_no_attacker_symlinks_dirfd()`
/// - `util1.c:1473-1482` `change_dir()` - the `am_daemon &&
///   !am_chrooted` arm, which opens the module root this way and `fchdir`s to
///   the result.
///
/// # Errors
///
/// See `operator_open_with`; additionally `ENOTDIR` when the path does not
/// name a directory.
pub fn operator_open_dir(path: &Path) -> io::Result<OwnedFd> {
    owner_walk_open(
        path,
        traversal_dir_flags(),
        Mode::empty(),
        crate::confinement::PathKind::Ancillary,
    )
}

/// Open the file, directory or FIFO `path` to change its attributes through the
/// handle.
///
/// A name that is swapped for a symlink meanwhile is refused, whoever owns the
/// symlink: it redirects no attribute, and is not given an owner that later walks
/// would trust. A FIFO is not waited for.
///
/// upstream: rsync.c set_file_attrs() - `op_leaf_fd`
///
/// # Errors
///
/// `ELOOP` for a symlink at the last name, an untrusted-owner symlink before it or
/// a path outside the confinement root, `EACCES` for an entry that cannot be read.
pub fn operator_open_for_attrs(path: &Path) -> io::Result<std::fs::File> {
    operator_open_leaf_nofollow(
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY,
        Mode::empty(),
    )
}

/// Open the source directory `path` for a session with a confinement root:
/// the ownership walk, then the root judges where it landed.
///
/// The ownership rule alone would follow a module's own symlink that leads out
/// of the module, because its owner is trusted.
///
/// Returns the directory and its physical path, `None` without a root.
///
/// # Errors
///
/// `ELOOP` when a component is an untrusted-owner symlink or the resolved path
/// lies outside the confinement root; otherwise as for [`operator_open_dir`].
pub fn enter_confined_dir(path: &Path) -> io::Result<(OwnedFd, Option<PathBuf>)> {
    let mut landed = None;
    let dir = owner_walk_open_tracked(
        path,
        traversal_dir_flags(),
        Mode::empty(),
        crate::confinement::PathKind::Confined,
        None,
        &mut landed,
    )?;
    if landed.as_deref().is_some_and(|abs| {
        crate::confinement::outside_session_root(
            abs,
            crate::confinement::PathKind::Confined,
            crate::confinement::Arrival::Final,
        )
    }) {
        return Err(io::Error::from_raw_os_error(libc::ELOOP));
    }
    Ok((dir, landed))
}

/// Open the destination a non-daemon receiver enters, through the ownership
/// walk.
///
/// A relative destination is resolved against the current directory, as
/// upstream resolves it against `curr_dir`, and trailing separators are
/// stripped first: `name/` always follows a final symlink, so the walk has to
/// see the bare name to judge it. The walk never consults a pinned
/// destination - this is what produces the pin.
///
/// # Upstream Reference
///
/// - `util1.c:1485-1515` `change_dir()` - the absolute arm, which
///   strips trailing slashes before `open_no_attacker_symlinks_dirfd()`.
/// - `util1.c:1572-1588` - the relative arm, which walks
///   `curr_dir`.
///
/// # Errors
///
/// See [`operator_open_dir`].
pub fn operator_open_destination(dest: &Path) -> io::Result<OwnedFd> {
    let absolute =
        std::env::current_dir().map_or_else(|_| dest.to_path_buf(), |cwd| cwd.join(dest));
    let trimmed: std::path::PathBuf = absolute.components().collect();
    operator_open_dir(&trimmed)
}
/// Open an operator-supplied path read-only through the ownership walk.
///
/// The read-side counterpart for the operator paths rsync only consumes -
/// `--password-file`, `--exclude-from`/`--include-from`/`--files-from`, the
/// daemon config and secrets files.
///
/// # Errors
///
/// See `operator_open_with`.
pub fn operator_open_read(path: &Path) -> io::Result<std::fs::File> {
    operator_open_with(path, OFlags::RDONLY, Mode::empty())
}

/// Open a filter/merge file read-only through the ownership walk, additionally
/// bound to the session's confinement root.
///
/// The ownership walk on its own is not enough for a peer-driven merge file: a
/// non-chrooted daemon writes `--backup-dir` entries as root, so a raced backup
/// symlink is ROOT-owned - exactly what the walk treats as trusted - and naming
/// it in a dir-merge rule would read an out-of-module file in as filter rules,
/// whose text comes back to the peer in "Unknown filter rule" errors. The root
/// check after the follow is what closes that.
///
/// The daemon's OWN `filter` / `include from` / `exclude from` parameters are
/// deliberately NOT opened through this: they are operator-configured and
/// legitimately live outside the module (`/etc/rsync/excludes` and the like).
///
/// # Upstream Reference
///
/// - `exclude.c:1683-1699` `parse_filter_file()` - the comment this
///   paraphrases, and the `if (!daemon_config_filter_file)
///   operator_path_resolve = 1;` that scopes it.
/// - `syscall.c:289-335` `abspath_outside_confinement()`.
///
/// # Errors
///
/// - `ELOOP` when a component is an untrusted-owner symlink, or when the
///   resolved path lands outside the confinement root.
/// - Otherwise see `operator_open_with`.
pub fn operator_open_read_confined(path: &Path) -> io::Result<std::fs::File> {
    operator_open_kind(
        path,
        OFlags::RDONLY,
        Mode::empty(),
        crate::confinement::PathKind::Confined,
    )
}

/// [`operator_open_read_confined`] for a `relative` name that starts at `root`
/// instead of the process working directory.
///
/// Upstream's daemon opens a client's merge file from its cwd, which is the
/// module root, and seeds the walk's tracker with `module_dir`. oc does not
/// change directory, so the root is opened through the ownership walk and the
/// walk starts there. Everything else is the same walk: an untrusted-owner
/// symlink is refused, a trusted one is followed, and a name that resolves
/// outside the session's confinement root - a `..` climbing above it, or a
/// symlink pointing out - is refused with `ELOOP`.
///
/// The judgement is against the SESSION root, as for every confined open;
/// `root` only says where a relative name starts. Without a session root
/// there would be nothing to judge against and the walk would run unconfined,
/// so that case is refused up front with `EPERM` instead.
///
/// # Upstream Reference
///
/// - `syscall.c:515-518` - a daemon seeds `abspath` with
///   `module_dir`.
/// - `exclude.c:1692-1708` - a peer-named merge file is opened
///   with `operator_path_resolve` set.
///
/// # Errors
///
/// - `EPERM` when no confinement root is installed for the session.
/// - `ELOOP` when a component is an untrusted-owner symlink, or when the
///   resolved path lands outside the confinement root.
/// - Otherwise see `operator_open_with` and `operator_open_dir`.
pub fn operator_open_read_confined_at(root: &Path, relative: &Path) -> io::Result<std::fs::File> {
    if crate::confinement::session_confinement_root().is_none() {
        return Err(io::Error::from_raw_os_error(libc::EPERM));
    }
    let dir = operator_open_dir(root)?;
    let physical = root.canonicalize()?;
    let base = WalkBase {
        dir: dir.as_fd(),
        physical: &physical,
    };
    let mut resolved = None;
    owner_walk_open_tracked(
        relative,
        OFlags::RDONLY,
        Mode::empty(),
        crate::confinement::PathKind::Confined,
        Some(&base),
        &mut resolved,
    )
    .map(std::fs::File::from)
}

/// Open an operator-supplied path for appending, creating it if absent.
///
/// This is the `--log-file` shape, and the reason the leaf `O_NOFOLLOW` matters
/// as much as the walk: a privileged rsync appending through a planted symlink
/// writes attacker-chosen bytes into an attacker-chosen file.
///
/// # Errors
///
/// See `operator_open_with`.
pub fn operator_open_append(path: &Path, mode: u32) -> io::Result<std::fs::File> {
    operator_open_with(
        path,
        OFlags::WRONLY | OFlags::APPEND | OFlags::CREATE,
        // `RawMode` is u16 on macOS and u32 on Linux, so route the cast through
        // it rather than naming either width here.
        Mode::from_bits_truncate(mode as rustix::fs::RawMode),
    )
}

/// Open an operator-supplied path read/write, creating it if absent.
///
/// The daemon `lock file` shape: the file is both read and written in place
/// (upstream locks byte ranges in it, oc's Windows arm rewrites a count map),
/// and the daemon creates it on first use as root, before the privilege drop.
/// That makes the `O_CREAT` the dangerous part - a symlink planted at any
/// component redirects a privileged create-and-write to a file the operator
/// never named, and the leaf does not exist yet for an `O_NOFOLLOW` to reject.
///
/// `mode` applies only when the file is created, as with `open(2)`.
///
/// # Upstream Reference
///
/// - `connection.c:35` `claim_connection()` -
///   `open_no_attacker_symlinks(fname, O_RDWR|O_CREAT, 0600)`.
///
/// # Errors
///
/// See `operator_open_with`.
pub fn operator_open_rw_create(path: &Path, mode: u32) -> io::Result<std::fs::File> {
    operator_open_with(
        path,
        OFlags::RDWR | OFlags::CREATE,
        // `RawMode` is u16 on macOS and u32 on Linux, so route the cast through
        // it rather than naming either width here.
        Mode::from_bits_truncate(mode as rustix::fs::RawMode),
    )
}

/// Open an operator-supplied path for writing, creating or truncating it.
///
/// The batch-file shape: `--write-batch` and its `.sh` companion are named by
/// the operator and created fresh on every run, so the `O_CREAT` is again the
/// dangerous part - the leaf need not exist for a planted symlink at any
/// component to redirect the write.
///
/// `mode` applies only when the file is created, as with `open(2)`. Upstream
/// relies on exactly that: re-running `--write-batch` over an existing batch
/// file truncates it and leaves its mode alone. Forcing the mode afterwards
/// with a `chmod` would both diverge from that and reopen the window this walk
/// closes, so the mode is passed to the create and never re-applied.
///
/// # Upstream Reference
///
/// - `batch.c:264` - the batch file itself:
///   `open_no_attacker_symlinks(batch_name, O_WRONLY|O_CREAT|O_TRUNC|O_BINARY,
///   S_IRUSR|S_IWUSR)` - owner-only, because the batch holds the file data.
/// - `batch.c:255` - the `.sh` companion, the same call with
///   `S_IRUSR|S_IWUSR|S_IXUSR` so the generated script is executable.
///
/// # Errors
///
/// See `operator_open_with`.
pub fn operator_open_write_create(path: &Path, mode: u32) -> io::Result<std::fs::File> {
    operator_open_with(
        path,
        OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC,
        // `RawMode` is u16 on macOS and u32 on Linux, so route the cast through
        // it rather than naming either width here.
        Mode::from_bits_truncate(mode as rustix::fs::RawMode),
    )
}

/// Open an operator-supplied path for writing, creating or truncating it,
/// additionally bound to the session's confinement root.
///
/// The `--backup-dir` shape under `--inplace`. The in-place backup has to
/// duplicate the destination's pre-transfer bytes into the operator-named
/// backup path, and the ownership walk follows a trusted-owned symlink at that
/// path by design. A non-chrooted daemon writes its `--backup-dir` entries as
/// its own uid, so a backup entry is TRUSTED-owned by construction: point one
/// outside the module and the follow carries an in-module file's contents out
/// of the tree. Ownership decides whether to follow; the root decides whether
/// the landing site is acceptable.
///
/// The `Ancillary` twin [`operator_open_write_create`] stays with the opens
/// that may legitimately live outside the tree - the `--write-batch` files.
///
/// # Upstream Reference
///
/// - `backup.c:986-994` `make_backup()` - `operator_path_resolve =
///   1` around the whole backup, naming `--backup-dir` as an operator path.
/// - `generator.c:2763-2768` and `:2805-2811` - the in-place backup
///   bypasses `make_backup()`, so the generator raises the same flag around its
///   own `copy_file()` / `do_open_at()`.
/// - `syscall.c:289-335` `abspath_outside_confinement()`.
///
/// # Errors
///
/// - `ELOOP` when a component is an untrusted-owner symlink, or when the
///   resolved path lands outside the confinement root.
/// - Otherwise see `operator_open_with`.
pub fn operator_open_write_create_confined(path: &Path, mode: u32) -> io::Result<std::fs::File> {
    operator_open_kind(
        path,
        OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC,
        Mode::from_bits_truncate(mode as rustix::fs::RawMode),
        crate::confinement::PathKind::Confined,
    )
}

/// Exclusively create an operator-supplied path through the ownership walk,
/// bound to the session's confinement root.
///
/// The `O_EXCL` twin of [`operator_open_write_create_confined`], for the
/// `--inplace --backup` copy: upstream clears the previous backup with
/// `robust_unlink()` and then creates the new one exclusively, so a name that
/// reappears in between is refused rather than overwritten.
///
/// # Upstream Reference
///
/// - `generator.c:2809-2817` - `robust_unlink(backupptr)`, then
///   `do_open_at(backupptr, O_WRONLY | O_CREAT | O_TRUNC | O_EXCL, 0600)`.
/// - `util1.c:363-474` `unlink_and_reopen()` - the same pair for
///   the whole-file backup made by `copy_file()`.
///
/// # Errors
///
/// - `EEXIST` when the name exists.
/// - Otherwise see [`operator_open_write_create_confined`].
pub fn operator_open_create_new_confined(path: &Path, mode: u32) -> io::Result<std::fs::File> {
    operator_open_kind(
        path,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
        Mode::from_bits_truncate(mode as rustix::fs::RawMode),
        crate::confinement::PathKind::Confined,
    )
}

/// Exclusively create an operator-supplied path through the ownership walk.
///
/// The `O_EXCL` twin of [`operator_open_write_create`], for the receiver's
/// staging temp under an operator-supplied `--temp-dir`.
///
/// `O_EXCL` alone is NOT sufficient here. It refuses a symlink at the *final*
/// component only, so it defeats a planted `.name.XXXXXX` but not a planted
/// `--temp-dir` itself: the path resolves *through* the directory symlink
/// before the leaf is ever considered, and the receiver's scratch file - and
/// with it the transferred data - lands outside the tree.
///
/// # Upstream Reference
///
/// - `receiver.c:460-468` `open_tmpfile()` - for any non-chrooted
///   receiver, `secure_mkstemp(fnametmp, mode, tmpdir != NULL)`. The third
///   argument is the resolver selector, and upstream's own comment states the
///   rule: "An operator-supplied --temp-dir (tmpdir) gets the ownership-walk
///   resolver (it may legitimately point outside the tree); the deep-entry-dir
///   fallback ... gets the strict transfer-path one."
///
/// Name generation stays the caller's: upstream's `mkstemp` is
/// generate-then-`O_EXCL`-retry, which is what the caller's retry loop already
/// implements. This supplies only the walked, exclusive open.
///
/// # Errors
///
/// See `operator_open_with`. `AlreadyExists` is the expected, retryable
/// outcome when the generated name collides.
pub fn operator_open_create_new(path: &Path, mode: u32) -> io::Result<std::fs::File> {
    operator_open_with(
        path,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
        // `RawMode` is u16 on macOS and u32 on Linux, so route the cast through
        // it rather than naming either width here.
        Mode::from_bits_truncate(mode as rustix::fs::RawMode),
    )
}
/// Open an operator-supplied path as a receiver output through the ownership
/// walk.
///
/// The `--partial-dir` staging target of a `one_inplace` update: the receiver
/// writes the file data straight into the operator-named partial directory, so
/// a symlink planted at any component redirects the peer's payload to a file
/// the operator never named.
///
/// `create` and `truncate` carry `O_CREAT` and `O_TRUNC` respectively, matching
/// the flags the caller would pass to `open(2)`; `mode` applies only when the
/// file is created.
///
/// # Upstream Reference
///
/// - `receiver.c:1365-1367` - `secure_recv_open(fnametmp,
///   O_WRONLY|O_CREAT, 0600, one_inplace)`, the primary arm.
/// - `receiver.c:1373-1375` - the same call without `O_CREAT`, the
///   `protected_regular` retry. Upstream threads `one_inplace` through both, so
///   a retry cannot silently drop to the plain resolver.
/// - `receiver.c:222-230` `secure_recv_open()` routes both through
///   `secure_basis_open()`, which never follows the leaf.
///
/// `O_TRUNC` never appears at either upstream site: a staged partial IS the
/// delta basis, and upstream sizes the result with a final `ftruncate`. The
/// parameter exists so the chain's contract stays the caller's to state.
///
/// # Errors
///
/// See `operator_open_with`.
pub fn operator_open_recv(
    path: &Path,
    create: bool,
    truncate: bool,
    mode: u32,
) -> io::Result<std::fs::File> {
    let mut flags = OFlags::WRONLY;
    if create {
        flags |= OFlags::CREATE;
    }
    if truncate {
        flags |= OFlags::TRUNC;
    }
    operator_open_leaf_nofollow(
        path,
        flags,
        // `RawMode` is u16 on macOS and u32 on Linux, so route the cast through
        // it rather than naming either width here.
        Mode::from_bits_truncate(mode as rustix::fs::RawMode),
    )
}

/// Open a `--partial-dir` basis read-only: the parent through the ownership
/// walk, the leaf never followed.
///
/// The read half of [`operator_open_recv`], for the in-place probe that pins
/// the basis inode before its mode is raised.
///
/// # Errors
///
/// See [`operator_open_recv`].
pub fn operator_open_basis_read(path: &Path) -> io::Result<std::fs::File> {
    operator_open_leaf_nofollow(path, OFlags::RDONLY, Mode::empty())
}

/// Open `path` beneath its walked parent without following a symlink at the
/// leaf.
///
/// A trusted-owned symlink is still followed in a PARENT component; at the leaf
/// it is refused with `ELOOP`, so an operator-path leaf symlink cannot be
/// selected as the alternate basis or written through. The path must stay
/// under the confinement root, as upstream sets `operator_path_resolve` around
/// these opens.
///
/// upstream: `receiver.c:141-171` `secure_basis_open()` -
/// `owner_walk_parent()` then `do_open_atfd()`, which adds `O_NOFOLLOW`
/// (`syscall.c:4662`). 3.5.0 used `open_no_attacker_symlinks()`
/// on the whole path, which follows a trusted-owned leaf.
fn operator_open_leaf_nofollow(
    path: &Path,
    flags: OFlags,
    mode: Mode,
) -> io::Result<std::fs::File> {
    let (parent, leaf) = owner_trusted_parent_kind(path, crate::confinement::PathKind::Confined)?;
    walk_openat(
        parent.as_fd(),
        &leaf,
        flags | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        mode,
    )
    .map(std::fs::File::from)
}

/// Read an operator-supplied file to a `String` through the ownership walk.
///
/// The `read_to_string` counterpart to [`operator_open_read`], for the auxiliary
/// files rsync consumes whole as text rather than streaming: the daemon config
/// and `secrets file`, `motd`, `--password-file`, and the filter/`--files-from`
/// lists. Reading these with a plain path-based `std::fs::read_to_string` lets a
/// symlink planted at *any* component redirect a privileged read to a file the
/// operator never named.
///
/// Opening and reading is one operation here on purpose: a caller that resolved
/// the path first and read it second would reintroduce exactly the window the
/// walk exists to close.
///
/// # Upstream Reference
///
/// - `params.c:603` - the daemon config file.
/// - `authenticate.c:212` / `:307` - `secrets file` and
///   `--password-file`.
/// - `clientserver.c:204` - `motd`.
///
///   Each opens with `open_no_attacker_symlinks()` and reads from the returned
///   descriptor; none of them resolves the path independently first.
///
/// # Errors
///
/// See `operator_open_with`. Additionally surfaces any read error, including
/// `InvalidData` when the file is not valid UTF-8.
pub fn operator_read_to_string(path: &Path) -> io::Result<String> {
    use std::io::Read as _;

    let mut file = operator_open_read(path)?;
    let mut contents = String::new();
    file.read_to_string(&mut contents)?;
    Ok(contents)
}

/// Read a filter/merge file through the ownership walk, additionally bound to
/// the session's confinement root.
///
/// The confined counterpart of [`operator_read_to_string`], standing to it as
/// [`operator_open_read_confined`] stands to [`operator_open_read`]. A merge
/// file is named by the PEER - a dir-merge rule travels over the protocol, not
/// in the argv an `rrsync` wrapper validates - and its bytes become filter
/// rules, so reading one from outside the root both reshapes the transfer and
/// discloses the file's contents back to the peer.
///
/// # Upstream Reference
///
/// - `exclude.c:1695-1699` - `parse_filter_file()` sets
///   `operator_path_resolve = 1` around `open_no_attacker_symlinks()`,
///   exempting only the daemon's own config-supplied filter parameters.
///
/// # Errors
///
/// - `ELOOP` when a component is an untrusted-owner symlink, or when the
///   resolved path lands outside the confinement root.
/// - Otherwise as [`operator_read_to_string`], including `InvalidData` when the
///   file is not valid UTF-8.
pub fn operator_read_to_string_confined(path: &Path) -> io::Result<String> {
    use std::io::Read as _;

    let mut file = operator_open_read_confined(path)?;
    let mut contents = String::new();
    file.read_to_string(&mut contents)?;
    Ok(contents)
}

/// Reports whether the permissions of `path` let this process read it.
///
/// Asked after an open that failed with `EACCES`: the kernel answers from the
/// modes and ACLs of the file and the directories to it, without the Landlock
/// rules this process may have put on itself. Only `EACCES` means that they
/// forbid it: any other error, such as the `EPERM` of a seccomp filter, says
/// nothing about the permissions and counts as "not forbidden".
#[must_use]
pub fn may_read_by_mode(path: &Path) -> bool {
    not_forbidden_by_mode(rustix::fs::accessat(
        rustix::fs::CWD,
        path,
        rustix::fs::Access::READ_OK,
        rustix::fs::AtFlags::EACCESS,
    ))
}

fn not_forbidden_by_mode(answer: rustix::io::Result<()>) -> bool {
    answer != Err(Errno::ACCESS)
}

/// Reads the text of a file found under a fixed name in a scanned directory,
/// opened as by [`operator_open_read_confined`].
///
/// `None` means that a FIFO stands there. The inner error is that of a file that
/// opened and could not be read, which callers must tell from one that did not
/// open.
///
/// Whoever can write to the directory chooses what stands under the name, so
/// the open does not wait for the other end of a FIFO. The type is taken from
/// the opened descriptor: a file swapped in after a check cannot block the
/// caller, and a symlink is judged by what it leads to. A path the operator
/// names may be a pipe and is read with [`operator_read_to_string_confined`].
///
/// A socket has no text. A directory opens, and reading it fails.
///
/// upstream: exclude.c:1698 and :1783 parse_filter_file() - a directory opens,
/// and its first getc() fails; a socket does not open.
///
/// # Errors
///
/// As [`operator_open_read_confined`]. `WouldBlock` means that another
/// process holds a lease on the file and `/proc` is not mounted, so that the
/// file cannot be waited for.
pub fn operator_read_scanned_file_confined(path: &Path) -> io::Result<Option<io::Result<String>>> {
    let file = match operator_open_kind(
        path,
        OFlags::RDONLY | OFlags::NONBLOCK,
        Mode::empty(),
        crate::confinement::PathKind::Confined,
    ) {
        // A socket: ENXIO on Linux, EOPNOTSUPP on macOS and the BSDs.
        Err(error)
            if [Errno::NXIO, Errno::OPNOTSUPP]
                .iter()
                .any(|errno| error.raw_os_error() == Some(errno.raw_os_error())) =>
        {
            return Ok(Some(Ok(String::new())));
        }
        #[cfg(target_os = "linux")]
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            open_leased_file_confined(path, error)?
        }
        opened => opened?,
    };
    Ok(read_unless_fifo(file).transpose())
}

/// Reads the text of `file`, which was opened with `O_NONBLOCK`. `None` means
/// that it is a FIFO.
fn read_unless_fifo(file: std::fs::File) -> io::Result<Option<String>> {
    use std::io::Read as _;
    use std::os::unix::fs::FileTypeExt as _;

    let metadata = file.metadata()?;
    let mut contents = String::new();
    if metadata.is_file() {
        contents.try_reserve_exact(usize::try_from(metadata.len()).unwrap_or(usize::MAX))?;
    } else if metadata.file_type().is_fifo() {
        return Ok(None);
    } else {
        // A device or a directory is read as by a plain open.
        rustix::fs::fcntl_setfl(&file, OFlags::empty())?;
    }
    // `take` keeps `File::read_to_string()` from asking for the size again.
    file.take(u64::MAX).read_to_string(&mut contents)?;
    Ok(Some(contents))
}

/// Opens the file at `path` that another process holds a lease on, waiting for
/// the lease to end as a plain open does. `refused` is the error of the open
/// that did not wait.
///
/// The name may lead to a FIFO by now, so it is opened as a location first,
/// which waits for nothing, and only a regular file is then opened through that
/// descriptor. Only a regular file can have a lease (`fcntl(2)`), and the
/// kernel ends it after `/proc/sys/fs/lease-break-time` seconds.
#[cfg(target_os = "linux")]
fn open_leased_file_confined(path: &Path, refused: io::Error) -> io::Result<std::fs::File> {
    use std::os::fd::AsRawFd as _;

    let location = operator_open_kind(
        path,
        OFlags::PATH,
        Mode::empty(),
        crate::confinement::PathKind::Confined,
    )?;
    let file_type = location.metadata()?.file_type();
    if std::os::unix::fs::FileTypeExt::is_fifo(&file_type) {
        // The caller tells a FIFO by the descriptor's type and reads nothing.
        return Ok(location);
    }
    if !file_type.is_file() {
        return Err(refused);
    }
    match std::fs::File::open(format!("/proc/self/fd/{}", location.as_raw_fd())) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(refused),
        opened => opened,
    }
}

/// `lstat`s an operator-supplied path with its parent resolved by the ownership
/// walk, so a foreign-owned symlink among the parent components cannot redirect
/// the stat.
///
/// Only the parent is walked. The leaf is `fstatat`'d with
/// `AT_SYMLINK_NOFOLLOW`, never opened and never resolved: a symlink sitting at
/// the leaf must report *as a symlink* so a caller's file-type filter can drop
/// it, even when the link is trusted-owned. Opening the leaf instead would both
/// follow that symlink and demand read permission the caller may not need.
///
/// The returned [`std::fs::Metadata`] comes from a second, path-based stat, so
/// callers keep the `std` type their comparisons are written against. It is
/// accepted only when it names the same `(dev, ino)` the confined stat saw: a
/// parent flipped between the two calls lands on a different inode and is
/// refused, which is what makes the path stat safe to use as the carrier.
///
/// Callers are expected to treat any error as "nothing here" - upstream's
/// `basis_link_stat()` returns `-1` on a refused walk, and every one of its call
/// sites turns that into a `continue`, so a redirected basis simply looks absent
/// and the file transfers normally.
///
/// # Upstream Reference
///
/// - `generator.c:1094` `basis_link_stat()` - `owner_walk_parent()`
///   for the parent components, then `link_stat_at()` on the leaf through the
///   returned descriptor.
/// - `generator.c:1312` / `:1432` / `:1541` / `:1569` - the call
///   sites, each treating a failure as "no candidate in this basis dir".
///
/// # Errors
///
/// Surfaces the walk's `ELOOP` when a parent component is a symlink owned by
/// neither uid 0 nor our euid, any other error the walk reports (see
/// [`owner_trusted_parent`]), the `fstatat` error for a missing or unreadable
/// leaf, and `io::ErrorKind::NotFound` when the path-based stat disagrees with
/// the confined one about which inode the leaf names.
pub fn operator_symlink_metadata(path: &Path) -> io::Result<std::fs::Metadata> {
    operator_symlink_metadata_kind(path, crate::confinement::PathKind::Ancillary)
}

/// [`operator_symlink_metadata`] with the leaf additionally judged against the
/// session's confinement root.
///
/// The ownership rule alone answers *who planted this symlink*; it does not
/// answer *where following it lands*. A daemon's own module tree is owned by
/// the daemon uid, so an in-module symlink pointing OUTSIDE the module is
/// trusted-owned and the plain walk follows it. Confining the leaf is what
/// turns that into a refusal, and it is the whole of upstream's second
/// `basis_link_stat()` arm.
///
/// # Upstream Reference
///
/// - `generator.c:1144-1158` `basis_link_stat()` arm 2 - it sets
///   `operator_path_resolve = 1` around `owner_walk_parent()` and then
///   `do_lstat_atfd()`s the leaf through the returned descriptor, so the walk
///   applies the module-root boundary that the unflagged arm 1 does not.
///
/// # Errors
///
/// As [`operator_symlink_metadata`], plus the `ELOOP` that
/// [`owner_trusted_parent_kind`] reports when the resolved leaf lands outside
/// the confinement root.
pub fn operator_symlink_metadata_confined(path: &Path) -> io::Result<std::fs::Metadata> {
    operator_symlink_metadata_kind(path, crate::confinement::PathKind::Confined)
}

/// The shared body of the two `operator_symlink_metadata*` spellings: one
/// implementation, with the confinement decision handed in rather than
/// duplicated.
fn operator_symlink_metadata_kind(
    path: &Path,
    kind: crate::confinement::PathKind,
) -> io::Result<std::fs::Metadata> {
    walked_symlink_metadata(path, kind).map(|(_, _, meta)| meta)
}

/// Walk `path`'s parent and `lstat` the leaf through it, returning the walked
/// parent with the result.
fn walked_symlink_metadata(
    path: &Path,
    kind: crate::confinement::PathKind,
) -> io::Result<(OwnedFd, OsString, std::fs::Metadata)> {
    use std::os::unix::fs::MetadataExt as _;

    let (parent, leaf) = owner_trusted_parent_kind(path, kind)?;
    let confined = crate::fstatat_nofollow(parent.as_fd(), &leaf)?;
    let meta = std::fs::symlink_metadata(path)?;
    if meta.dev() == confined.dev() && meta.ino() == confined.ino() {
        Ok((parent, leaf, meta))
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "operator path changed inode between the confined and path stat",
        ))
    }
}

/// An alternate-basis entry `lstat`ed through the ownership walk, holding the
/// walked parent directory so the file can be opened beneath that same
/// directory later.
///
/// The open does not walk the path again: a parent component swapped after
/// the check cannot redirect it, and the leaf is still opened with
/// `O_NOFOLLOW`. Dropping the entry closes the parent.
#[derive(Debug)]
pub struct OperatorBasisEntry {
    parent: OwnedFd,
    leaf: OsString,
    metadata: std::fs::Metadata,
}

impl OperatorBasisEntry {
    /// The `lstat` result the walk took for the leaf.
    #[must_use]
    pub fn metadata(&self) -> &std::fs::Metadata {
        &self.metadata
    }

    /// Open the leaf read-only beneath the walked parent, refusing a symlink
    /// with `ELOOP`.
    ///
    /// upstream: `util1.c:500-514` `copy_file()` -
    /// `openat(dfd, leaf, O_RDONLY | O_NOFOLLOW)` on the walked parent.
    ///
    /// # Errors
    ///
    /// The `openat(2)` error: `ELOOP` for a symlink at the leaf, `ENOENT` when
    /// the name is gone, `EACCES` when the file cannot be read.
    pub fn open_read(&self) -> io::Result<std::fs::File> {
        walk_openat(
            self.parent.as_fd(),
            &self.leaf,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map(std::fs::File::from)
    }
}

/// `lstat` an alternate-basis candidate the way [`operator_symlink_metadata`]
/// does and keep the walked parent for a later [`OperatorBasisEntry::open_read`].
///
/// upstream: `generator.c:1094` `basis_link_stat()` -
/// `owner_walk_parent()` then `link_stat_at()` on the leaf.
///
/// # Errors
///
/// See [`operator_symlink_metadata`].
pub fn operator_basis_entry(path: &Path) -> io::Result<OperatorBasisEntry> {
    let (parent, leaf, metadata) =
        walked_symlink_metadata(path, crate::confinement::PathKind::Ancillary)?;
    Ok(OperatorBasisEntry {
        parent,
        leaf,
        metadata,
    })
}

#[cfg(test)]
mod tests {
    use super::AbsPathTracker;
    use super::{
        operator_open_append, operator_open_basis_read, operator_open_read,
        operator_read_to_string, symlink_owner_is_trusted, trusted_uid,
    };
    use crate::confinement::PathKind;
    use rustix::io::Errno;
    use std::ffi::OsStr;

    /// A filter file is passed over when the modes forbid reading it. An error
    /// that does not say so must end the run, or a sandbox that also refuses
    /// the question would make every filter file it denies look unreadable.
    #[test]
    fn only_eacces_means_that_the_modes_forbid_reading() {
        assert!(!super::not_forbidden_by_mode(Err(Errno::ACCESS)));
        assert!(super::not_forbidden_by_mode(Ok(())));
        for error in [Errno::PERM, Errno::NOSYS, Errno::LOOP, Errno::NOENT] {
            assert!(super::not_forbidden_by_mode(Err(error)), "{error:?}");
        }
    }

    /// upstream: `syscall.c:655-664` - only the exact entry links of an fd pin,
    /// reached by an anchored walk, skip the ownership test.
    #[test]
    fn only_the_fd_pin_entry_links_of_an_anchored_walk_are_exempt() {
        let exempt = |path: &str, name: &str| {
            let path = std::path::Path::new(path);
            let mut tracker =
                AbsPathTracker::start(path, PathKind::Ancillary, None).expect("start");
            for component in super::walk_components(path) {
                tracker.step(&component);
            }
            super::is_namespace_pin(tracker.anchored(), OsStr::new(name))
        };
        assert!(exempt("/proc", "self"));
        for name in ["fd", "stdin", "stdout", "stderr"] {
            assert!(exempt("/dev", name), "{name}");
        }
        assert!(!exempt("/proc", "fd"));
        assert!(!exempt("/proc/self", "fd"));
        assert!(!exempt("/dev", "shm"));
        assert!(!exempt("/tmp/proc", "self"));
        assert!(
            !exempt("proc", "self"),
            "an unanchored walk is never exempt"
        );
    }

    /// The whole point of the helper: content comes back, and it comes back
    /// through the walk rather than a path-based read.
    #[test]
    fn operator_read_to_string_returns_the_file_contents() {
        let temp = test_support::create_tempdir();
        let path = temp.path().join("rsyncd.conf");
        std::fs::write(&path, "[mod]\n    path = /srv\n").expect("write");

        assert_eq!(
            operator_read_to_string(&path).expect("read the operator file"),
            "[mod]\n    path = /srv\n"
        );
    }

    /// A symlink the caller itself owns is the operator's own layout
    /// (`/etc/rsyncd.conf -> /srv/conf/rsyncd.conf`) and must still be
    /// followed - refusing every leaf symlink would break the ordinary
    /// administrative arrangement this resolver exists to preserve.
    ///
    /// The refusing half needs a foreign-owned symlink and therefore root, so
    /// it is pinned at the predicate by
    /// `refuses_an_owner_that_is_neither_root_nor_the_euid`; this cell pins the
    /// half a careless "confine it" change would silently break.
    #[test]
    fn operator_read_to_string_follows_a_self_owned_symlink() {
        let temp = test_support::create_tempdir();
        let target = temp.path().join("real.conf");
        std::fs::write(&target, "motd line\n").expect("write");

        let link = temp.path().join("link.conf");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");

        assert_eq!(
            operator_read_to_string(&link).expect("follow a euid-owned symlink"),
            "motd line\n"
        );
    }
    use super::{operator_symlink_metadata, operator_symlink_metadata_confined};
    use std::io::{Read, Write};
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    /// The basis lookup must see a LEAF symlink *as a symlink*, so a caller's
    /// `is_file()` filter drops it - even though the same link would be followed
    /// were it a parent component. That asymmetry is deliberate: upstream reaches
    /// the leaf through `link_stat_at(.., 0)` after walking only the parent
    /// (`generator.c:1111-1130`), which is what stops a symlinked `--link-dest`
    /// entry from being hard-linked or read.
    #[test]
    fn operator_symlink_metadata_does_not_follow_a_leaf_symlink() {
        let temp = test_support::create_tempdir();
        let target = temp.path().join("real");
        std::fs::write(&target, b"basis payload").expect("write");

        let link = temp.path().join("basis");
        symlink(&target, &link).expect("symlink");

        let meta = operator_symlink_metadata(&link).expect("stat the leaf symlink");
        assert!(
            meta.file_type().is_symlink(),
            "a leaf symlink must report as a symlink so the is_file() filter drops it"
        );
    }

    /// A PARENT component the operator owns is their own layout
    /// (`--link-dest=/var/backups` where `/var/backups -> /data/backups`) and
    /// must still be followed. Refusing it would make every such basis look
    /// absent and silently re-transfer files upstream hard-links.
    ///
    /// The refusing half needs a symlink owned by neither uid 0 nor our euid and
    /// therefore root, so it is pinned at the predicate by
    /// `refuses_an_owner_that_is_neither_root_nor_the_euid`. This cell pins the
    /// half that a careless "refuse every symlink" change would break.
    #[test]
    fn operator_symlink_metadata_follows_a_self_owned_parent_symlink() {
        let temp = test_support::create_tempdir();
        let outside = temp.path().join("outside");
        std::fs::create_dir(&outside).expect("mkdir");
        std::fs::write(outside.join("basis"), b"basis payload").expect("write");

        let link = temp.path().join("via");
        symlink(&outside, &link).expect("symlink");

        let meta = operator_symlink_metadata(&link.join("basis"))
            .expect("follow a euid-owned parent symlink");
        assert!(meta.file_type().is_file());
        assert_eq!(meta.len(), b"basis payload".len() as u64);
    }

    /// A missing leaf is an error, not a zero-sized success - callers read any
    /// error as "no basis in this directory", and a silent empty result there
    /// would make an absent basis look like a matching one.
    #[test]
    fn operator_symlink_metadata_reports_a_missing_leaf_as_an_error() {
        let temp = test_support::create_tempdir();
        assert!(operator_symlink_metadata(&temp.path().join("absent")).is_err());
    }

    /// The confined spelling refuses a parent symlink that leaves the session
    /// root, and the unconfined one - on the SAME fixture, in the SAME session -
    /// still follows it.
    ///
    /// The pair is the point. The link is owned by this euid, so the ownership
    /// rule trusts it; only the module-root judgement on the resolved leaf
    /// refuses it. A `operator_symlink_metadata_confined` that merely delegated
    /// to the ancillary walk would pass every "does it work" test and close
    /// nothing.
    ///
    /// upstream: `generator.c:1144-1158` `basis_link_stat()` arm 2 -
    /// the `operator_path_resolve = 1` that the ancillary arm 1 leaves clear.
    #[test]
    fn the_confined_stat_refuses_a_parent_that_leaves_the_module() {
        use crate::confinement::{
            LocalInsecureLinks, ModuleInsecureLinks, ModuleState, install_daemon_session,
            install_local_session,
        };

        let temp = test_support::create_tempdir();
        // The session root is stored PHYSICAL, and the walk resolves
        // physically, so build the fixture from the canonical path.
        let base = temp.path().canonicalize().expect("canonicalise tempdir");

        let outside = base.join("outside");
        std::fs::create_dir(&outside).expect("mkdir outside");
        std::fs::write(outside.join("tgtfile"), b"secret").expect("write");

        let module = base.join("module");
        std::fs::create_dir(&module).expect("mkdir module");
        symlink("../outside", module.join("evil")).expect("symlink");

        install_daemon_session(ModuleState {
            root: Some(module.clone()),
            chrooted: false,
            selected: true,
            insecure_links: ModuleInsecureLinks::from_module_config(false),
        });

        let basis = module.join("evil/tgtfile");
        let confined = operator_symlink_metadata_confined(&basis);
        let ancillary = operator_symlink_metadata(&basis);

        install_local_session(LocalInsecureLinks::from_local_flag(false), None);

        assert!(
            confined.is_err(),
            "a leaf resolving outside the module root must be refused"
        );
        assert!(
            ancillary.is_ok(),
            "the ownership walk alone trusts this self-owned link, which is \
             why the confined spelling has to exist"
        );
    }

    /// Non-vacuity companion: inside the same module, the confined stat still
    /// answers. Without it, "refuse everything" would satisfy the test above.
    #[test]
    fn the_confined_stat_still_answers_inside_the_module() {
        use crate::confinement::{
            LocalInsecureLinks, ModuleInsecureLinks, ModuleState, install_daemon_session,
            install_local_session,
        };

        let temp = test_support::create_tempdir();
        let base = temp.path().canonicalize().expect("canonicalise tempdir");
        let module = base.join("module");
        std::fs::create_dir(&module).expect("mkdir module");
        std::fs::write(module.join("tgtfile"), b"payload").expect("write");

        install_daemon_session(ModuleState {
            root: Some(module.clone()),
            chrooted: false,
            selected: true,
            insecure_links: ModuleInsecureLinks::from_module_config(false),
        });

        let meta = operator_symlink_metadata_confined(&module.join("tgtfile"));

        install_local_session(LocalInsecureLinks::from_local_flag(false), None);

        assert_eq!(
            meta.expect("an in-module basis must still stat").len(),
            b"payload".len() as u64
        );
    }

    /// A plain path with no symlink anywhere resolves and opens normally - the
    /// walk must not break the ordinary case it guards.
    #[test]
    fn reads_a_plain_path_through_a_real_directory() {
        let temp = test_support::create_tempdir();
        let dir = temp.path().join("logs");
        std::fs::create_dir(&dir).expect("mkdir");
        std::fs::write(dir.join("f"), b"payload").expect("write");

        let mut opened = operator_open_read(&dir.join("f")).expect("open");
        let mut body = String::new();
        opened.read_to_string(&mut body).expect("read");
        assert_eq!(body, "payload");
    }

    /// A symlink AT the named path is FOLLOWED when the operator owns it.
    ///
    /// This is the `/var/log -> /data/log` layout, and upstream tests it as
    /// `operator-path-log-file` (the "SAME-UID abs leaf safe" cell). The leaf
    /// takes the same ownership rule as every parent - `syscall.c:477-479`:
    /// "refusing to traverse any symlink (parent or leaf) not owned by uid 0 or
    /// our euid. A trusted-owned symlink [...] is still followed".
    ///
    /// ⚠ This test previously asserted the OPPOSITE - that a self-owned leaf
    /// symlink is refused - reading `syscall.c:780`'s `flags | O_NOFOLLOW` as
    /// the leaf policy. That line sits inside the `/* Non-symlink. */ if
    /// (is_last)` arm and is only reached once the walk has established the
    /// component is not a symlink; it is a race backstop, not a policy. The old
    /// assertion encoded the bug, which is why the suite stayed green while
    /// upstream's cell failed.
    #[test]
    fn follows_a_self_owned_symlink_at_the_leaf() {
        let temp = test_support::create_tempdir();
        let target = temp.path().join("real.log");
        std::fs::write(&target, b"SENTINEL").expect("write target");
        let named = temp.path().join("log");
        symlink(&target, &named).expect("symlink");

        let mut opened = operator_open_read(&named).expect("a self-owned leaf symlink is followed");
        let mut body = String::new();
        opened.read_to_string(&mut body).expect("read");
        assert_eq!(
            body, "SENTINEL",
            "the walk did not resolve through the operator's own leaf symlink"
        );
    }

    /// A self-owned symlink in a PARENT component is followed.
    ///
    /// This is the `/backup -> /mnt/disk` admin layout: ownership, not location,
    /// is the trust signal, so the walk must not refuse the operator's own
    /// indirection. Pairs with the leaf cell above - together they show the two
    /// halves are genuinely different policies rather than one blanket rule.
    #[test]
    fn follows_a_self_owned_parent_symlink() {
        let temp = test_support::create_tempdir();
        let real = temp.path().join("real");
        std::fs::create_dir(&real).expect("mkdir");
        let via = temp.path().join("via");
        symlink(&real, &via).expect("symlink");

        let mut created =
            operator_open_append(&via.join("rsync.log"), 0o600).expect("append through parent");
        created.write_all(b"line\n").expect("write");

        assert_eq!(
            std::fs::read(real.join("rsync.log")).expect("log"),
            b"line\n",
            "the log did not land in the directory the trusted parent pointed at"
        );
    }

    /// Append creates the file when absent and does not truncate it when present.
    #[test]
    fn append_creates_then_appends() {
        let temp = test_support::create_tempdir();
        let log = temp.path().join("rsync.log");

        operator_open_append(&log, 0o600)
            .expect("create")
            .write_all(b"one\n")
            .expect("write");
        operator_open_append(&log, 0o600)
            .expect("reopen")
            .write_all(b"two\n")
            .expect("write");

        assert_eq!(std::fs::read(&log).expect("log"), b"one\ntwo\n");
    }

    use super::{
        MAX_SYMLINK_HOPS, operator_open_read_confined, operator_open_write_create,
        traversal_dir_flags, traversal_is_by_location,
    };
    use crate::confinement::{Activation, DaemonState, LocalInsecureLinks, Role, install_session};
    use rustix::fs::OFlags;
    use std::path::{Path, PathBuf};

    /// Install a confinement root for the duration of one test.
    ///
    /// The session root is process-global, exactly as upstream's
    /// `confinement_root()` reads process globals. Every test that installs one
    /// therefore relies on nextest's process-per-test model, which the
    /// repository mandates.
    fn confine_to(root: &Path) {
        install_session(&Activation {
            role: Role::Receiver,
            daemon: DaemonState::NotDaemon,
            insecure_links: LocalInsecureLinks::default(),
            confine_root: Some(root.to_path_buf()),
        });
    }

    /// A temp tree with a confinement root, an in-root payload and an
    /// out-of-root one.
    fn confined_fixture() -> (TempDir, PathBuf, PathBuf, PathBuf) {
        let temp = test_support::create_tempdir();
        let root = temp.path().join("module");
        std::fs::create_dir(&root).expect("mkdir module");
        let inside = root.join("payload");
        std::fs::write(&inside, b"INSIDE").expect("write inside");
        let outside_dir = temp.path().join("outside");
        std::fs::create_dir(&outside_dir).expect("mkdir outside");
        let outside = outside_dir.join("secret");
        std::fs::write(&outside, b"OUTSIDE").expect("write outside");
        (temp, root, inside, outside)
    }

    /// Constraint 1, as an assertion rather than an argument: EVERY CHECK the
    /// walk makes is byte-identical, and only the intermediate open MODE
    /// changes.
    ///
    /// The gate this replaces asserted the weaker "no confinement root =>
    /// traversal flags unchanged". That was conservatism, not security: it
    /// scoped the change by WHO installed a session instead of by WHAT the
    /// change can affect. `O_PATH` governs one thing - how a dirfd the walk
    /// only steps through is opened - and every decision the walk makes is
    /// taken from `statat`/`readlinkat` against that dirfd, none of which
    /// consult it.
    ///
    /// So the invariant is pinned here with NO root installed, where the
    /// tracker judges nothing and the confinement check is inert: each of the
    /// remaining checks must still fire, from the same place, for the same
    /// reason.
    #[test]
    fn every_check_survives_the_o_path_traversal() {
        let temp = test_support::create_tempdir();
        let dir = temp.path().join("d");
        std::fs::create_dir(&dir).expect("mkdir");

        // The leaf takes the CALLER's flags, not the traversal flags - an
        // `O_PATH` leaf could not be read at all, so a correct read is the
        // whole assertion.
        let plain = dir.join("plain");
        std::fs::write(&plain, b"PLAIN").expect("write");
        assert_eq!(
            operator_read_to_string(&plain).expect("a plain absolute path still resolves"),
            "PLAIN",
            "the leaf must still be opened with the caller's flags"
        );

        // syscall.c:790 - an interior component that is not a directory.
        assert_eq!(
            operator_read_to_string(&plain.join("below"))
                .expect_err("an interior regular file is not traversable")
                .raw_os_error(),
            Some(libc::ENOTDIR),
            "the interior-non-directory check must still fire"
        );

        // syscall.c:665 and the hop budget. Every link here is self-owned, so
        // the owner test passes them and only the budget can refuse.
        let mut chain = dir.join("hop0");
        std::os::unix::fs::symlink(&plain, &chain).expect("symlink base");
        for hop in 1..=MAX_SYMLINK_HOPS {
            let next = dir.join(format!("hop{hop}"));
            std::os::unix::fs::symlink(&chain, &next).expect("symlink hop");
            chain = next;
        }
        assert_eq!(
            operator_read_to_string(&chain)
                .expect_err("a chain longer than the budget is refused")
                .raw_os_error(),
            Some(libc::ELOOP),
            "the symlink hop budget must still fire"
        );

        // syscall.c:750 - following an ABSOLUTE target restarts the walk at
        // `/`. This is the arm the per-arm mutation identified as the
        // discriminating one, so it is pinned explicitly rather than left to
        // the general case.
        let via_absolute = dir.join("via_absolute");
        std::os::unix::fs::symlink(&plain, &via_absolute).expect("symlink absolute");
        assert!(
            std::fs::read_link(&via_absolute)
                .expect("readlink")
                .is_absolute(),
            "the fixture must exercise the absolute-restart arm"
        );
        assert_eq!(
            operator_read_to_string(&via_absolute).expect("the restart arm still resolves"),
            "PLAIN"
        );

        // syscall.c:612-639 - a missing leaf under O_CREAT is still created.
        let created = dir.join("created");
        operator_open_write_create(&created, 0o600)
            .expect("O_CREAT leaf")
            .write_all(b"NEW")
            .expect("write");
        assert_eq!(std::fs::read(&created).expect("read"), b"NEW");
    }

    /// An intermediate dirfd is opened by location (`O_PATH`) on Linux.
    ///
    /// Unconditional - there is no gate to assert around. Landlock does not
    /// relocate `/` the way upstream's chroot does, so a walk from `/` must
    /// step through components no ruleset grants; `O_PATH` needs no access
    /// right, `O_RDONLY|O_DIRECTORY` needs `READ_DIR`.
    ///
    /// upstream: `syscall.c:102-111` `directory_traverse_flags()`,
    /// used for the walk at `syscall.c:807`.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_intermediate_dirfd_is_opened_by_location_on_linux() {
        let flags = traversal_dir_flags();
        assert!(
            flags.contains(OFlags::PATH),
            "Landlock governs READ_DIR, so a step must not request read access"
        );
        // `O_RDONLY` is 0 on Linux, so `contains(RDONLY)` is vacuously true
        // and cannot express "does not request read access". Compare the raw
        // bits instead - this is the assertion that a mutation back to
        // upstream's flags has to fail.
        assert_eq!(
            flags,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            "the traversal flags are exactly O_PATH|O_DIRECTORY|O_CLOEXEC"
        );
        assert!(
            flags.contains(OFlags::DIRECTORY) && flags.contains(OFlags::CLOEXEC),
            "the traversal is still directory-only and close-on-exec"
        );
        assert!(
            traversal_is_by_location(),
            "an O_PATH anchor is a location and must be reopened before it is returned"
        );
    }

    /// The mirror half: off Linux the walk uses upstream's non-`O_PATH`
    /// fallback flags and there is no anchor to reopen.
    ///
    /// upstream: `syscall.c:102-111` `directory_traverse_flags()`.
    #[cfg(not(target_os = "linux"))]
    #[test]
    fn an_intermediate_dirfd_keeps_upstreams_flags_off_linux() {
        assert_eq!(
            traversal_dir_flags(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            "platforms without Landlock keep upstream's own flags"
        );
        assert!(!traversal_is_by_location());
    }

    /// Constraint 2: a leaf outside the confinement root is refused as a
    /// CONFINEMENT decision - `ELOOP` - and never as an incidental `EACCES`.
    ///
    /// This is what makes the traversal change safe to make: the walk now
    /// reaches the leaf, so the refusal has to come from the root check rather
    /// than from a sandbox that happened to stop the walk earlier. An `EACCES`
    /// here would mean the refusal is still accidental.
    ///
    /// upstream: `syscall.c:775-777` - `abspath_outside_confinement()` fails
    /// the open with `ELOOP`.
    #[test]
    fn a_leaf_outside_the_root_is_refused_with_eloop_not_eacces() {
        let (_temp, root, _inside, outside) = confined_fixture();
        confine_to(&root);

        let error = operator_open_read_confined(&outside)
            .expect_err("a leaf outside the confinement root must be refused");
        assert_eq!(
            error.raw_os_error(),
            Some(libc::ELOOP),
            "the refusal must be the confinement decision, not a traversal failure"
        );
    }

    /// Constraint 3: a `..` in the remainder is spent as movement against the
    /// directory the walk actually reached, so a path that climbs back out of
    /// the root is still refused.
    ///
    /// The companion to the cell above: that one escapes by naming an outside
    /// path directly, this one escapes by walking. Both must land on the same
    /// refusal, which is what shows the tracker judges where the open would
    /// REALLY land rather than how the path was spelled.
    #[test]
    fn a_dot_dot_that_climbs_out_of_the_root_is_still_refused() {
        let (_temp, root, _inside, _outside) = confined_fixture();
        confine_to(&root);

        let escape = root.join("..").join("outside").join("secret");
        let error =
            operator_open_read_confined(&escape).expect_err("`..` above the root must be refused");
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
    }

    /// The in-root control for both refusal cells: a leaf plainly inside the
    /// root still resolves.
    ///
    /// Without it the two cells above would also pass if the walk refused
    /// everything, which is the failure mode this whole change exists to
    /// remove.
    #[test]
    fn a_leaf_inside_the_root_still_resolves() {
        let (_temp, root, inside, _outside) = confined_fixture();
        confine_to(&root);

        let mut opened = operator_open_read_confined(&inside).expect("an in-root leaf resolves");
        let mut body = String::new();
        opened.read_to_string(&mut body).expect("read");
        assert_eq!(body, "INSIDE");
    }

    /// A daemon's merge-file name starts at the module root, not the cwd: the
    /// in-root control for the `_at` cells below, so they cannot pass by
    /// refusing everything.
    #[test]
    fn at_a_relative_name_resolves_beneath_the_given_root() {
        let (_temp, root, _inside, _outside) = confined_fixture();
        confine_to(&root);
        let mut opened = super::operator_open_read_confined_at(&root, Path::new("payload"))
            .expect("an in-root name resolves from the root");
        let mut body = String::new();
        opened.read_to_string(&mut body).expect("read");
        assert_eq!(body, "INSIDE");
    }

    /// upstream: a 3.5.2 daemon refuses `-M--filter='. ..'` with "Too many
    /// levels of symbolic links (40)": the walk climbs above the module and
    /// `abspath_outside_confinement()` fails it with `ELOOP`
    /// (syscall.c:795-801). The transfer-path front door said `EINVAL`.
    #[test]
    fn at_a_dot_dot_climbing_above_the_root_is_refused_with_eloop() {
        let (_temp, root, _inside, _outside) = confined_fixture();
        confine_to(&root);
        for name in ["..", "../outside/secret"] {
            let error = super::operator_open_read_confined_at(&root, Path::new(name))
                .expect_err("a climb above the root must be refused");
            assert_eq!(error.raw_os_error(), Some(libc::ELOOP), "{name}");
        }
    }

    /// An absolute name walks from `/` and is judged like any other: outside
    /// the root it is refused, never read.
    #[test]
    fn at_an_absolute_name_outside_the_root_is_refused() {
        let (_temp, root, _inside, outside) = confined_fixture();
        confine_to(&root);
        let error = super::operator_open_read_confined_at(&root, &outside)
            .expect_err("an absolute name outside the root must be refused");
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
    }

    /// A symlink in the module that points out of it - absolute or climbing -
    /// is refused, as 3.5.2 refuses `-M--filter='. outlink'` with ELOOP (40).
    #[test]
    fn at_a_symlink_pointing_out_of_the_root_is_refused() {
        let (_temp, root, _inside, outside) = confined_fixture();
        confine_to(&root);
        std::os::unix::fs::symlink(&outside, root.join("abs")).expect("symlink");
        std::os::unix::fs::symlink("../outside/secret", root.join("rel")).expect("symlink");
        for name in ["abs", "rel"] {
            let error = super::operator_open_read_confined_at(&root, Path::new(name))
                .expect_err("a symlink out of the root must be refused");
            assert_eq!(error.raw_os_error(), Some(libc::ELOOP), "{name}");
        }
    }

    /// A trusted symlink that stays in the module is followed, as 3.5.2
    /// follows `-M--filter='. inlink'` (MEASURED: rc 0, its rules applied).
    #[test]
    fn at_a_symlink_staying_inside_the_root_is_followed() {
        let (_temp, root, _inside, _outside) = confined_fixture();
        confine_to(&root);
        std::os::unix::fs::symlink("payload", root.join("inlink")).expect("symlink");
        let mut opened = super::operator_open_read_confined_at(&root, Path::new("inlink"))
            .expect("an in-root symlink is followed");
        let mut body = String::new();
        opened.read_to_string(&mut body).expect("read");
        assert_eq!(body, "INSIDE");
    }

    /// With no confinement root there is nothing to judge the walk against,
    /// so the open is refused rather than run unconfined.
    #[test]
    fn at_without_a_session_root_is_refused() {
        let (_temp, root, _inside, _outside) = confined_fixture();
        install_session(&Activation {
            role: Role::Receiver,
            daemon: DaemonState::NotDaemon,
            insecure_links: LocalInsecureLinks::default(),
            confine_root: None,
        });
        let error = super::operator_open_read_confined_at(&root, Path::new("payload"))
            .expect_err("an unjudged walk must not run");
        assert_eq!(error.raw_os_error(), Some(libc::EPERM));
    }

    /// Constraint 4, the ancestor pin: an ancestor of the confinement root is
    /// allowed only while the walk is DESCENDING through it.
    ///
    /// An absolute walk passes through `/`, `/tmp`, `/tmp/xxx`, ... on its way
    /// down to the root, and those interior components are not-yet-arrived
    /// rather than diverged - [`a_leaf_inside_the_root_still_resolves`] walks
    /// through exactly those. A walk that ENDS on an ancestor has resolved to a
    /// directory above the root, which names the whole tree the root was meant
    /// to fence off, so upstream 3.5.1 refuses it as the completed target.
    ///
    /// upstream: `syscall.c:331-334` `abspath_outside_confinement()`
    /// - `return enforce && final ? 1 : 0;` for an ancestor of the root.
    #[test]
    fn an_ancestor_of_the_confinement_root_is_refused_as_the_final_target() {
        let temp = test_support::create_tempdir();
        let parent = temp.path().join("parent");
        let root = parent.join("module");
        std::fs::create_dir_all(&root).expect("mkdir root");
        confine_to(&root);

        let error = operator_open_read_confined(&parent)
            .expect_err("an ancestor of the root is outside once the walk ends there");
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
    }

    /// The non-vacuity companion to [`follows_a_self_owned_symlink_at_the_leaf`].
    ///
    /// That test proves a *trusted* symlink is followed. On its own it would
    /// also pass if the walk simply followed everything, which is the whole
    /// vulnerability. This pins the other half of the same rule: an owner that
    /// is neither uid 0 nor our euid is refused.
    ///
    /// The predicate is exercised directly because the behavioural cell needs a
    /// symlink owned by a *different* uid, and only root can create one -
    /// upstream's own `operator-path-insecure-links-daemon` cell is skipped for
    /// exactly that reason ("requires root to plant a symlink owned by a
    /// non-self uid"). A runtime-skipped test would report a pass having
    /// checked nothing; this checks the rule on every run.
    ///
    /// upstream: `syscall.c:665` `if (lst.st_uid != 0 && lst.st_uid != trusted_uid)`.
    #[test]
    fn refuses_an_owner_that_is_neither_root_nor_the_euid() {
        assert!(symlink_owner_is_trusted(0), "uid 0 is the operator");
        assert!(
            symlink_owner_is_trusted(trusted_uid()),
            "our own euid is the operator"
        );

        // Search a small range for a uid that is provably neither 0 nor the
        // euid, rather than hardcoding one that could collide with whatever uid
        // the suite happens to run as.
        let foreign = (1..=8u32)
            .find(|candidate| *candidate != trusted_uid())
            .expect("at least one of uids 1..=8 differs from the euid");
        assert!(
            !symlink_owner_is_trusted(foreign),
            "uid {foreign} is neither root nor the euid and must be refused"
        );
    }

    /// The alt-basis opener refuses a PARENT symlink owned by another uid and
    /// follows the same symlink when it is the operator's own. This is the
    /// interior swap a `--copy-dest` copy must not follow (util1.c:500-514
    /// `copy_file()`: `owner_walk_parent()` then `openat(O_NOFOLLOW)`).
    /// Planting a link owned by another uid needs root, so the walk is told
    /// which owner to see for the planted component instead.
    #[test]
    fn basis_read_refuses_a_parent_symlink_owned_by_another_uid() {
        use std::io::Read;

        let temp = tempfile::tempdir().expect("tempdir");
        let real = temp.path().join("real");
        std::fs::create_dir(&real).expect("real dir");
        std::fs::write(real.join("f"), b"OUTDATA\n").expect("write");
        std::os::unix::fs::symlink(&real, temp.path().join("alt")).expect("symlink");
        let through_link = temp.path().join("alt").join("f");

        let mut followed = String::new();
        operator_open_basis_read(&through_link)
            .expect("an operator-owned parent symlink is followed")
            .read_to_string(&mut followed)
            .expect("read");
        assert_eq!(followed, "OUTDATA\n");

        let foreign = (1..=8u32)
            .find(|candidate| *candidate != trusted_uid())
            .expect("at least one of uids 1..=8 differs from the euid");
        let refused = {
            let _owner = crate::test_seams::judge_symlink_owner("alt", foreign);
            operator_open_basis_read(&through_link)
        };

        let error = refused.expect_err("a foreign-owned parent symlink must be refused");
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
    }

    /// An entry opens the file it checked: once the parent is walked, renaming
    /// that directory away and planting a symlink at its name does not
    /// redirect the open, and a symlink planted at the leaf is refused.
    #[test]
    fn basis_entry_opens_beneath_the_checked_parent() {
        use std::io::Read;

        let temp = tempfile::tempdir().expect("tempdir");
        let alt = temp.path().join("alt");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&alt).expect("alt");
        std::fs::create_dir(&outside).expect("outside");
        std::fs::write(alt.join("f"), b"ALTDATA\n").expect("alt file");
        std::fs::write(outside.join("f"), b"OUTDATA\n").expect("outside file");
        std::fs::write(alt.join("g"), b"ALTDATA\n").expect("second alt file");

        let entry = super::operator_basis_entry(&alt.join("f")).expect("check");
        let leaf_entry = super::operator_basis_entry(&alt.join("g")).expect("check");
        assert!(entry.metadata().is_file());

        std::fs::rename(&alt, temp.path().join("checked")).expect("move alt away");
        std::os::unix::fs::symlink(&outside, &alt).expect("plant dir symlink");
        let mut read = String::new();
        entry
            .open_read()
            .expect("the checked file is still reachable")
            .read_to_string(&mut read)
            .expect("read");
        assert_eq!(
            read, "ALTDATA\n",
            "the open must not follow the swapped directory"
        );

        let checked = temp.path().join("checked");
        std::fs::remove_file(checked.join("g")).expect("remove leaf");
        std::os::unix::fs::symlink(outside.join("f"), checked.join("g")).expect("plant leaf");
        let error = leaf_entry
            .open_read()
            .expect_err("a planted leaf symlink is refused");
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
    }

    /// CLASS coverage: every confined operator-path family reaches the ONE
    /// shared ownership walk, and the walk's confinement-root refusal fires for
    /// each of them.
    ///
    /// The individual cells above pin the walk's INTERNALS - the owner test, the
    /// hop budget, the `ENOTDIR`, the leaf/ancestor split - through one or two
    /// entry points. This pins the WIRING: that each `operator_*_confined`
    /// spelling actually routes its operator path through that walk, rather than
    /// through a plain path-based syscall that would silently skip the root
    /// check. A table keeps the cells honest - adding a confined operator without
    /// a row here leaves a hole, adding a row without wiring the operator leaves
    /// a red cell.
    ///
    /// # Non-vacuity
    ///
    /// Every cell is a triple. The ESCAPE names an operator path that resolves
    /// OUT of the root through a euid-owned (therefore trusted, therefore
    /// FOLLOWED) directory symlink, so only the root check can stop it; it must
    /// be refused with `ELOOP` - the confinement decision (`syscall.c:775`), not
    /// an incidental `EACCES`/`ENOTDIR`. The CONTAINED check proves the escape
    /// produced no out-of-root side effect (or, for the read/stat cells, that the
    /// out-of-root victim really was disclosable, so the refusal is meaningful
    /// rather than an unrelated failure). The CONTROL runs the SAME operation on
    /// an in-root path and must SUCCEED, so a walk that simply refused everything
    /// is caught rather than mistaken for a fix.
    ///
    /// Reverting the root check to always-allow (`path_outside_root` -> `false`)
    /// turns every ESCAPE cell red; the CONTROLs stay green. That is the mutation
    /// this table exists to kill.
    ///
    /// # Deliberately skipped: the `Ancillary` operators
    ///
    /// The `PathKind::Ancillary` spellings - `operator_open_read`,
    /// `operator_read_to_string`, `operator_open_append` (`--log-file`),
    /// `operator_open_write_create`/`operator_open_create_new` (`--write-batch`
    /// and its `.sh`), `operator_open_rw_create` (daemon `lock file`),
    /// `operator_open_recv` (`--partial-dir`/`--temp-dir` receiver open),
    /// `operator_open_dir`, `operator_mkdir`, `operator_rename`, `operator_link_confined`
    /// and `operator_symlink_metadata`, plus the config/`secrets file`/`motd`/
    /// `--password-file`/`--*clude-from`/`--files-from` reads - reach the SAME
    /// walk but carry no confinement root (they may legitimately point outside
    /// the tree). Their only refusal is an untrusted-owner symlink, which needs a
    /// second uid to plant and therefore root; that half is pinned at the
    /// predicate by `refuses_an_owner_that_is_neither_root_nor_the_euid`, and its
    /// behavioural, cross-implementation form is upstream's own
    /// `operator-path-insecure-links-daemon` cell (separate task). A runtime
    /// `--confine-root` local session would still leave those spellings inert, so
    /// asserting a refusal on them here would be vacuous; they are named here and
    /// left to that predicate rather than faked.
    #[test]
    fn every_confined_operator_reaches_the_ownership_walk() {
        // The confinement root is compared against the walk's PHYSICAL resolved
        // path, so anchor the fixture on the canonical tempdir (macOS resolves
        // `/var` -> `/private/var`, and a logical root would read every in-root
        // control as an escape).
        let temp = test_support::create_tempdir();
        let base = temp.path().canonicalize().expect("canonicalise tempdir");
        let root = base.join("module");
        std::fs::create_dir(&root).expect("mkdir module");
        let outside = base.join("outside");
        std::fs::create_dir(&outside).expect("mkdir outside");
        // A euid-owned directory symlink INSIDE the root: the walk trusts and
        // FOLLOWS it (ownership, not location, is the signal), so the escape
        // reaches the leaf and only the root check can refuse it.
        symlink("../outside", root.join("esc")).expect("symlink esc");

        // Out-of-root victims the escape cells would disclose or destroy.
        std::fs::write(outside.join("secret"), b"OUTSIDE").expect("write secret");
        std::fs::write(outside.join("rm_victim"), b"VICTIM").expect("write rm_victim");

        // In-root control sources.
        std::fs::write(root.join("merge"), b"RULES\n").expect("write merge");
        std::fs::write(root.join("rename_ctl"), b"CTL").expect("write rename_ctl");
        std::fs::write(root.join("link_ctl"), b"LCTL").expect("write link_ctl");
        std::fs::write(root.join("rm_ctl"), b"RMCTL").expect("write rm_ctl");
        std::fs::write(root.join("rename_src"), b"SRC").expect("write rename_src");
        std::fs::write(root.join("link_src"), b"LSRC").expect("write link_src");

        confine_to(&root);

        struct Cell<'a> {
            /// The confined operator function under test.
            op: &'static str,
            /// The operator-path option family that routes it in production.
            option_family: &'static str,
            /// The operation on an operator path resolving OUT of the root.
            escape: Box<dyn Fn() -> std::io::Result<()> + 'a>,
            /// Whether the escape produced no out-of-root effect (or, for reads,
            /// that the victim was genuinely disclosable).
            contained: Box<dyn Fn() -> bool + 'a>,
            /// The SAME operation on an in-root operator path.
            control: Box<dyn Fn() -> std::io::Result<()> + 'a>,
        }

        let esc = |name: &str| root.join("esc").join(name);
        let cells: Vec<Cell> = vec![
            Cell {
                op: "operator_open_read_confined",
                option_family: "--filter dir-merge / peer-named merge file",
                escape: Box::new(|| super::operator_open_read_confined(&esc("secret")).map(|_| ())),
                contained: Box::new(|| {
                    std::fs::read(outside.join("secret")).is_ok_and(|b| b == b"OUTSIDE")
                }),
                control: Box::new(|| {
                    super::operator_open_read_confined(&root.join("merge")).map(|_| ())
                }),
            },
            Cell {
                op: "operator_read_to_string_confined",
                option_family: "--filter merge file (peer-named)",
                escape: Box::new(|| {
                    super::operator_read_to_string_confined(&esc("secret")).map(|_| ())
                }),
                contained: Box::new(|| {
                    std::fs::read(outside.join("secret")).is_ok_and(|b| b == b"OUTSIDE")
                }),
                control: Box::new(|| {
                    super::operator_read_to_string_confined(&root.join("merge")).map(|_| ())
                }),
            },
            Cell {
                op: "operator_read_scanned_file_confined",
                option_family: "--filter dir-merge (per-directory file)",
                escape: Box::new(|| {
                    super::operator_read_scanned_file_confined(&esc("secret")).map(|_| ())
                }),
                contained: Box::new(|| {
                    std::fs::read(outside.join("secret")).is_ok_and(|b| b == b"OUTSIDE")
                }),
                control: Box::new(|| {
                    super::operator_read_scanned_file_confined(&root.join("merge")).map(|_| ())
                }),
            },
            Cell {
                op: "operator_open_write_create_confined",
                option_family: "--backup-dir (in-place backup file)",
                escape: Box::new(|| {
                    super::operator_open_write_create_confined(&esc("wrote"), 0o600).map(|_| ())
                }),
                contained: Box::new(|| !outside.join("wrote").exists()),
                control: Box::new(|| {
                    super::operator_open_write_create_confined(&root.join("wrote_ok"), 0o600)
                        .map(|_| ())
                }),
            },
            Cell {
                op: "operator_create_dir_all_confined",
                option_family: "--backup-dir (parent chain)",
                escape: Box::new(|| {
                    super::operator_create_dir_all_confined(&esc("mkdir_esc"), 0o700)
                }),
                contained: Box::new(|| !outside.join("mkdir_esc").exists()),
                control: Box::new(|| {
                    super::operator_create_dir_all_confined(
                        &root.join("newtree").join("sub"),
                        0o700,
                    )
                }),
            },
            Cell {
                op: "operator_rename_confined",
                option_family: "--temp-dir commit / --backup-dir rename",
                escape: Box::new(|| {
                    super::operator_rename_confined(&root.join("rename_src"), &esc("moved"), true)
                }),
                contained: Box::new(|| {
                    !outside.join("moved").exists() && root.join("rename_src").exists()
                }),
                control: Box::new(|| {
                    super::operator_rename_confined(
                        &root.join("rename_ctl"),
                        &root.join("rename_dst"),
                        true,
                    )
                }),
            },
            Cell {
                op: "operator_link_confined",
                option_family: "--link-dest / --copy-dest hardlink",
                escape: Box::new(|| {
                    super::operator_link_confined(&root.join("link_src"), &esc("linked"))
                }),
                contained: Box::new(|| !outside.join("linked").exists()),
                control: Box::new(|| {
                    super::operator_link_confined(&root.join("link_ctl"), &root.join("link_dst"))
                }),
            },
            Cell {
                op: "operator_symlink_confined",
                option_family: "--backup-dir symlink recreation",
                escape: Box::new(|| {
                    super::operator_symlink_confined(Path::new("payload"), &esc("symed"))
                }),
                contained: Box::new(|| outside.join("symed").symlink_metadata().is_err()),
                control: Box::new(|| {
                    super::operator_symlink_confined(Path::new("payload"), &root.join("symed_ok"))
                }),
            },
            Cell {
                op: "operator_remove_file_confined",
                option_family: "--backup-dir obstruction clear",
                escape: Box::new(|| super::operator_remove_file_confined(&esc("rm_victim"))),
                contained: Box::new(|| outside.join("rm_victim").exists()),
                control: Box::new(|| super::operator_remove_file_confined(&root.join("rm_ctl"))),
            },
            Cell {
                op: "operator_mknod_confined",
                option_family: "--backup-dir device/FIFO tier",
                // 0o010000 is S_IFIFO, spelled as a literal rather than
                // `libc::S_IFIFO as u32`: the libc const is u16 on macOS (a real
                // widening cast) but u32 on Linux (a no-op clippy flags as
                // `unnecessary_cast`), so only a cast-free literal is clean on
                // both. A FIFO needs no privilege, so the in-root control creates.
                escape: Box::new(|| {
                    super::operator_mknod_confined(&esc("fifo"), 0o010000 | 0o600, 0, false)
                }),
                contained: Box::new(|| !outside.join("fifo").exists()),
                control: Box::new(|| {
                    super::operator_mknod_confined(
                        &root.join("fifo_ok"),
                        0o010000 | 0o600,
                        0,
                        false,
                    )
                }),
            },
            Cell {
                op: "operator_symlink_metadata_confined",
                option_family: "--link-dest basis stat (basis_link_stat)",
                escape: Box::new(|| {
                    super::operator_symlink_metadata_confined(&esc("secret")).map(|_| ())
                }),
                contained: Box::new(|| {
                    std::fs::read(outside.join("secret")).is_ok_and(|b| b == b"OUTSIDE")
                }),
                control: Box::new(|| {
                    super::operator_symlink_metadata_confined(&root.join("merge")).map(|_| ())
                }),
            },
        ];

        // Accumulate every mismatch so a mutation reports the WHOLE kill count in
        // one message rather than stopping at the first cell.
        let mut failures: Vec<String> = Vec::new();
        for cell in &cells {
            match (cell.escape)() {
                Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {}
                Err(error) => failures.push(format!(
                    "{} ({}): escape refused with {:?}, expected ELOOP",
                    cell.op,
                    cell.option_family,
                    error.raw_os_error()
                )),
                Ok(()) => failures.push(format!(
                    "{} ({}): escape SUCCEEDED - the ownership walk was not reached",
                    cell.op, cell.option_family
                )),
            }
            if !(cell.contained)() {
                failures.push(format!(
                    "{} ({}): the escape left an out-of-root effect",
                    cell.op, cell.option_family
                ));
            }
            if let Err(error) = (cell.control)() {
                failures.push(format!(
                    "{} ({}): the in-root control failed with {error}",
                    cell.op, cell.option_family
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "{} of {} confined-operator cells failed:\n{}",
            failures.len(),
            cells.len(),
            failures.join("\n")
        );
    }
}

/// Kernel pseudo-paths: `/dev/fd/N` naming a pipe, as shell process
/// substitution produces.
#[cfg(test)]
mod pseudo_path_tests {
    use super::fd_pin_tail;
    use std::path::Path;
    #[cfg(target_os = "linux")]
    use {
        super::{operator_open_append, operator_open_read},
        crate::confinement::{LocalInsecureLinks, install_local_session},
        std::io::{Read as _, Write as _},
        std::path::PathBuf,
    };

    /// The recognised pin spellings, and the look-alikes that are not pins.
    ///
    /// upstream: `syscall.c:196-263` `fd_pin_tail()`.
    #[test]
    fn fd_pin_tail_recognises_exactly_the_pin_namespaces() {
        let cases: [(&str, Option<&[u8]>); 12] = [
            ("/dev/fd", Some(b"")),
            ("/dev/fd/63", Some(b"/63")),
            ("/dev/stdin", Some(b"/0")),
            ("/dev/stdout", Some(b"/1")),
            ("/dev/stderr", Some(b"/2")),
            ("/proc/self/fd", Some(b"")),
            ("/proc/self/fd/7", Some(b"/7")),
            ("/proc/1234/fd/7", Some(b"/7")),
            ("/dev/fdx", None),
            ("/dev/stdinx", None),
            ("/proc/abc/fd/7", None),
            ("dev/fd/99", None),
        ];
        for (path, tail) in cases {
            assert_eq!(fd_pin_tail(Path::new(path)), tail, "{path}");
        }
    }

    #[cfg(target_os = "linux")]
    fn fd_path(fd: &impl std::os::fd::AsRawFd) -> PathBuf {
        PathBuf::from(format!("/dev/fd/{}", fd.as_raw_fd()))
    }

    /// `--files-from=<(...)` / `--read-batch=<(...)`: `/dev/fd/N` names the
    /// read end of a pipe, and the walk reads from the pipe instead of
    /// splicing `pipe:[ino]` in as a path component (which reads ENOENT).
    ///
    /// upstream: `syscall.c:685-717`.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_dev_fd_pipe_is_opened_as_the_pipe() {
        let (reader, mut writer) = std::io::pipe().expect("pipe");
        writer.write_all(b"from the pipe\n").expect("write");
        drop(writer);

        let mut opened = operator_open_read(&fd_path(&reader)).expect("open the pipe pin");
        let mut body = String::new();
        opened.read_to_string(&mut body).expect("read");
        assert_eq!(body, "from the pipe\n");
    }

    /// `--log-file=>(...)`: the write end, opened for append.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_dev_fd_pipe_is_opened_for_append() {
        let (mut reader, writer) = std::io::pipe().expect("pipe");
        let mut log = operator_open_append(&fd_path(&writer), 0o644).expect("open the log pin");
        drop(writer);
        log.write_all(b"logged\n").expect("write");
        drop(log);

        let mut body = String::new();
        reader.read_to_string(&mut body).expect("read");
        assert_eq!(body, "logged\n");
    }

    /// A component past the kernel object is not a path: `/dev/fd/N/x` is
    /// `ENOTDIR`, never descriptor `N`.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_component_past_a_pipe_is_not_a_directory() {
        let (reader, _writer) = std::io::pipe().expect("pipe");
        let error = operator_open_read(&fd_path(&reader).join("trailing"))
            .expect_err("a trailing component must not open the pipe");
        assert_eq!(error.raw_os_error(), Some(libc::ENOTDIR));
    }

    /// Under `--confine-root` an anonymous kernel object cannot be shown to
    /// live beneath the root, so it is refused as absent.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_confined_session_refuses_a_pipe_pin() {
        let temp = test_support::create_tempdir();
        install_local_session(
            LocalInsecureLinks::default(),
            Some(temp.path().to_path_buf()),
        );
        let (reader, _writer) = std::io::pipe().expect("pipe");
        let error = operator_open_read(&fd_path(&reader)).expect_err("refused under a root");
        assert_eq!(error.raw_os_error(), Some(libc::ENOENT));
    }
}

/// The refusal of an untrusted-owner symlink carries upstream's actionable
/// diagnostic on the error channel.
#[cfg(test)]
mod untrusted_symlink_diagnostic_tests {
    use super::{UNTRUSTED_SYMLINK_REFUSAL, operator_open_read};

    /// upstream: `syscall.c:665-670`. Planting a symlink owned by
    /// another uid needs root; as any other user the cell reports the skip.
    #[test]
    fn an_untrusted_symlink_refusal_reports_the_diagnostic() {
        if !rustix::process::geteuid().is_root() {
            eprintln!("skipped: planting a symlink owned by another uid needs root");
            return;
        }
        let temp = test_support::create_tempdir();
        let target = temp.path().join("target");
        std::fs::write(&target, b"x").expect("write");
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        std::os::unix::fs::lchown(&link, Some(65534), Some(65534)).expect("lchown");
        logging::drain_events();

        let error = operator_open_read(&link).expect_err("an untrusted symlink is refused");
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
        let reported = logging::drain_events()
            .into_iter()
            .any(|event| match event {
                logging::DiagnosticEvent::Info { code, message, .. } => {
                    code == logging::LogCode::Error && message == UNTRUSTED_SYMLINK_REFUSAL
                }
                _ => false,
            });
        assert!(reported, "the refusal must carry the actionable diagnostic");
    }
}

/// The `--partial-dir` staging and basis opens refuse a leaf symlink, even a
/// trusted-owned one, while still following a trusted parent symlink.
#[cfg(test)]
mod partial_leaf_nofollow_tests {
    use super::{operator_open_basis_read, operator_open_recv};
    use std::os::unix::fs::symlink;

    /// upstream: `receiver.c:141-171` - the leaf is opened with
    /// `do_open_atfd()`, i.e. `O_NOFOLLOW`. rsync 3.5.0 followed a
    /// trusted-owned leaf here, so this cell separates the two releases.
    #[test]
    fn a_trusted_leaf_symlink_is_not_written_or_read_through() {
        let temp = test_support::create_tempdir();
        let target = temp.path().join("elsewhere");
        std::fs::write(&target, b"basis").expect("write");
        let leaf = temp.path().join("partial");
        symlink(&target, &leaf).expect("symlink");

        let error = operator_open_recv(&leaf, false, false, 0o600)
            .expect_err("the staging open must not follow a leaf symlink");
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
        let error = operator_open_basis_read(&leaf)
            .expect_err("the basis open must not follow a leaf symlink");
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
        assert_eq!(std::fs::read(&target).expect("read"), b"basis");
    }

    /// CONTROL. A trusted-owned PARENT symlink - the operator's own
    /// `partial -> /mnt/scratch` layout - is still followed.
    #[test]
    fn a_trusted_parent_symlink_is_followed() {
        let temp = test_support::create_tempdir();
        let real = temp.path().join("real");
        std::fs::create_dir(&real).expect("mkdir");
        std::fs::write(real.join("file"), b"basis").expect("write");
        symlink(&real, temp.path().join("pdir")).expect("symlink");

        let path = temp.path().join("pdir").join("file");
        operator_open_basis_read(&path).expect("a trusted parent symlink is followed");
        operator_open_recv(&path, false, false, 0o600).expect("the staging open resolves");
    }
}

#[cfg(test)]
mod scanned_file_tests {
    use super::operator_read_scanned_file_confined;
    use std::os::unix::fs::symlink;

    /// A FIFO is told apart whether or not it has a writer: the answer may not
    /// depend on timing. Everything else is read, or has no text. A directory
    /// opens and cannot be read; taken for an empty file, or for one that does
    /// not open, it would hide that its rules are not known.
    #[test]
    fn a_fifo_is_told_apart_without_waiting() {
        let temp = test_support::create_tempdir();
        let at = |name: &str| temp.path().join(name);
        std::fs::write(at("file"), "- secret\n").expect("write");
        std::fs::create_dir(at("dir")).expect("mkdir");
        for name in ["idle", "written"] {
            crate::mkfifo(&at(name), 0o600_u32).expect("mkfifo");
        }
        let _socket = std::os::unix::net::UnixListener::bind(at("socket")).expect("bind");
        let _writer = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(at("written"))
            .expect("open both ends");
        symlink("/dev/null", at("device")).expect("symlink");

        for (name, expected) in [
            ("file", Some(Ok("- secret\n"))),
            ("dir", Some(Err(Some(libc::EISDIR)))),
            ("socket", Some(Ok(""))),
            ("device", Some(Ok(""))),
            ("idle", None),
            ("written", None),
        ] {
            let link = at(&format!("to-{name}"));
            symlink(name, &link).expect("symlink");
            for path in [at(name), link] {
                let read = operator_read_scanned_file_confined(&path).expect("opens");
                let read = read.as_ref().map(|read| match read {
                    Ok(text) => Ok(text.as_str()),
                    Err(error) => Err(error.raw_os_error()),
                });
                assert_eq!(read, expected, "{}", path.display());
            }
        }
        let error = operator_read_scanned_file_confined(&at("absent")).expect_err("absent");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    /// A file that another process has a lease on is read once the lease ends,
    /// as by rsync 3.5.2, whose open waits for that.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_leased_file_is_waited_for() {
        use std::os::fd::AsRawFd as _;

        let temp = test_support::create_tempdir();
        let path = temp.path().join("file");
        std::fs::write(&path, "- secret\n").expect("write");
        let holder = std::fs::File::open(&path).expect("open");
        // SAFETY: `holder` is open for each call, and SIGIO, which tells the
        // holder about the other open, is only set to be ignored.
        let lease = |command, argument: libc::c_int| unsafe {
            libc::signal(libc::SIGIO, libc::SIG_IGN);
            libc::fcntl(holder.as_raw_fd(), command, argument)
        };
        assert_eq!(
            lease(libc::F_SETLEASE, libc::F_WRLCK),
            0,
            "{}",
            std::io::Error::last_os_error()
        );
        let text = std::thread::scope(|scope| {
            let reader = scope.spawn(|| operator_read_scanned_file_confined(&path));
            // The kernel names the lease the holder has to go down to as soon
            // as the reader's first open has met it.
            while lease(libc::F_GETLEASE, 0) == libc::F_WRLCK && !reader.is_finished() {
                std::thread::yield_now();
            }
            assert_eq!(lease(libc::F_SETLEASE, libc::F_UNLCK), 0);
            reader.join().expect("reader")
        });
        let text = text.expect("opens").expect("no FIFO").expect("read");
        assert_eq!(text, "- secret\n");
    }
}
