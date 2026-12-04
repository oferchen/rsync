//! Xattr name prefix translation for cross-platform compatibility.
//!
//! Different operating systems have different xattr namespace conventions:
//!
//! - **Linux**: Supports multiple namespaces (`user.`, `system.`, `security.`, `trusted.`)
//! - **macOS/BSD**: Only supports `user.` namespace (others are system-internal)
//!
//! # Wire Format
//!
//! Upstream rsync transmits xattr names **byte-for-byte** as they appear in
//! the platform's `listxattr(2)` output (on Linux that includes the
//! `user.` namespace prefix). The receiver consults `am_root` to decide
//! what to do with a non-user-namespace name: `am_root > 0` keeps it
//! verbatim, `am_root < 0` (`--fake-super`) disguises it as
//! `user.rsync.<name>`, and `am_root == 0` drops it (it has no namespace
//! it could store it in).
//!
//! Reserved internal attributes (`user.rsync.%suffix` on Linux,
//! `rsync.%suffix` elsewhere) are never sent on the wire by the sender:
//! they belong to rsync's own metadata channel.
//!
//! # Upstream Reference
//!
//! - `xattrs.c` lines 266-270: `rsync_xal_get()` non-root namespace filter
//! - `xattrs.c` lines 523-571: `send_xattr()` writes names verbatim except
//!   in fake-super (`am_root < 0`), where the `user.rsync.` prefix is
//!   stripped from disguised entries
//! - `xattrs.c` lines 874-907: `receive_xattr()` name handling - Linux
//!   keeps `user.*` verbatim and keeps, disguises or drops a non-user name
//!   by the sign of `am_root`; non-Linux strips `user.`, disguises the rest
//!   under `rsync.` when `am_root != 0`, and drops it otherwise

#[cfg(target_os = "linux")]
use super::USER_PREFIX;
use super::{RSYNC_PREFIX, SYSTEM_PREFIX};
use crate::AmRoot;

/// Translates an xattr name from local format to wire format.
///
/// On every platform the local name is emitted verbatim. This matches the
/// upstream sender (`xattrs.c:send_xattr()`), which writes the bytes returned
/// by `listxattr(2)` directly into the protocol stream. Upstream's only
/// transformation is the fake-super (`am_root < 0`) prefix strip; we do
/// not model that here because the sender currently runs with
/// `am_root = false` (see `transfer/generator/file_list/entry.rs`).
///
/// This function performs namespace and prefix translation only. The
/// `rsync.%FOO` internal-attribute gate is *not* applied here: upstream
/// evaluates it per attribute with the `-X` level, the role, and the
/// fake-super state in hand (`xattrs.c:272-280`), so it belongs to the
/// collection loop in `metadata::xattr::read_xattrs_for_wire`.
///
/// Namespace filtering for non-root senders is performed earlier in
/// `metadata::xattr::list_attributes` via `is_xattr_permitted`; this
/// function additionally drops `system.*` for non-root callers as a
/// defensive belt-and-braces check so direct callers cannot leak a
/// namespace they could never set.
///
/// # Arguments
///
/// * `name` - Local xattr name
/// * `allow_system_namespace` - Whether `system.*` may reach the wire. True for
///   a root caller, and also when an `x`-modifier filter is present, because
///   upstream's namespace test is the `else` branch of the filter test and is
///   therefore not evaluated at all when a filter governs the selection
///   (`xattrs.c:262-270`).
///
/// # Returns
///
/// The wire-format name, or `None` if this xattr should be skipped.
pub fn local_to_wire(name: &[u8], allow_system_namespace: bool) -> Option<Vec<u8>> {
    let name_str = match std::str::from_utf8(name) {
        Ok(s) => s,
        // Non-UTF8 names cannot carry an ASCII namespace prefix, so pass them
        // through verbatim.
        Err(_) => return Some(name.to_vec()),
    };

    // upstream: xattrs.c:268 - non-root never exposes the system namespace.
    if name_str.starts_with(SYSTEM_PREFIX) && !allow_system_namespace {
        return None;
    }

    // upstream: xattrs.c:533-555 - on Linux the name is written verbatim;
    // on non-Linux the user. prefix is added by send_xattr before the
    // bytes hit the wire. Mirror that here so peers see identical bytes.
    #[cfg(target_os = "linux")]
    {
        Some(name.to_vec())
    }

    #[cfg(not(target_os = "linux"))]
    {
        // upstream: xattrs.c:536-552 - non-Linux senders strip RSYNC_PREFIX
        // from a disguised non-`%` name and add USER_PREFIX to every other
        // name. Deviation from upstream: an `rsync.*` name is passed verbatim
        // here instead of being stripped (or, for `rsync.%*`, prefixed).
        if name_str.starts_with(RSYNC_PREFIX) {
            Some(name.to_vec())
        } else {
            let mut wire_name = Vec::with_capacity(USER_PREFIX_NON_LINUX.len() + name.len());
            wire_name.extend_from_slice(USER_PREFIX_NON_LINUX.as_bytes());
            wire_name.extend_from_slice(name);
            Some(wire_name)
        }
    }
}

/// Maps a name from a list this process built for itself to the name the
/// local receiver stores, or `None` when it stores nothing.
///
/// A local copy's halves are upstream's sender and receiver, so on Linux this
/// is [`wire_to_local`]: names cross verbatim and the receiver keeps,
/// disguises or drops a non-`user.` name by the sign of `am_root`
/// (`xattrs.c:876-884`).
///
/// Elsewhere it undoes [`local_to_wire`] instead. Applying [`wire_to_local`]
/// there would disguise twice (`rsync.rsync.<name>`), because
/// [`local_to_wire`] keeps an `rsync.` name verbatim where upstream's sender
/// strips it (`xattrs.c:537-544`); the `user.` prefix it added is removed and
/// an `rsync.` name it kept is kept, whatever `am_root` is.
#[must_use]
pub fn local_from_own_wire(wire_name: &[u8], am_root: AmRoot) -> Option<Vec<u8>> {
    #[cfg(target_os = "linux")]
    {
        wire_to_local(wire_name, am_root)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = am_root;
        // A non-UTF-8 name crossed verbatim.
        if std::str::from_utf8(wire_name).is_ok()
            && let Some(stripped) = wire_name.strip_prefix(USER_PREFIX_NON_LINUX.as_bytes())
        {
            return Some(stripped.to_vec());
        }
        Some(wire_name.to_vec())
    }
}

/// User namespace prefix added by the non-Linux sender path.
///
/// Non-Linux platforms (macOS, BSD) only expose a single namespace, so
/// the wire convention adds `user.` to every name that is not already
/// disguised under [`RSYNC_PREFIX`]. Mirrors upstream
/// `xattrs.c:542-552`.
#[cfg(not(target_os = "linux"))]
const USER_PREFIX_NON_LINUX: &str = "user.";

/// Translates an xattr name from wire format to local format.
///
/// Mirrors upstream `xattrs.c:receive_xattr()` (lines 874-901):
///
/// # Linux Behavior
///
/// - `user.foo` -> `user.foo` (already in user namespace; keep verbatim)
/// - a non-user name with `am_root > 0` -> kept verbatim, the receiver can
///   store it in its own namespace
/// - a non-user name with `am_root < 0` (`--fake-super`) -> disguised as
///   `user.rsync.<name>`
/// - a non-user name with `am_root == 0` -> dropped (`None`)
///
/// # Non-Linux Behavior
///
/// - `user.foo` -> `foo` (strip the user namespace prefix since the OS
///   has a flat namespace)
/// - anything else with `am_root != 0` -> `rsync.<name>`
/// - anything else with `am_root == 0` -> dropped (`None`)
///
/// Deviation from upstream: an active `x`-modifier filter
/// (`saw_xattr_filter`) also selects the Linux disguise upstream; it is not
/// plumbed to this layer, so an unprivileged receiver with such a filter
/// still drops the name.
///
/// # Returns
///
/// The local-format name, or `None` if this xattr cannot be stored
/// locally (matches upstream's `free(ptr); continue` skip).
pub fn wire_to_local(wire_name: &[u8], am_root: AmRoot) -> Option<Vec<u8>> {
    #[cfg(target_os = "linux")]
    {
        // upstream: xattrs.c:876 - `if (am_root <= 0 && !HAS_PREFIX(name,
        // USER_PREFIX))`; anything else is stored under its own name.
        if wire_name.starts_with(USER_PREFIX.as_bytes()) || am_root.is_privileged() {
            return Some(wire_name.to_vec());
        }
        // upstream: xattrs.c:877-880 - `if (!am_root && !saw_xattr_filter)`
        // drops the entry; otherwise xattrs.c:881-884 disguise it.
        if !am_root.is_set() {
            return None;
        }
        Some(disguise(wire_name))
    }

    #[cfg(not(target_os = "linux"))]
    {
        let wire_str = match std::str::from_utf8(wire_name) {
            Ok(s) => s,
            Err(_) => return Some(wire_name.to_vec()),
        };

        // upstream: xattrs.c:890-892 - strip the user. prefix that the
        // sender added on the wire so the name slots back into the flat
        // namespace this OS exposes.
        if let Some(stripped) = wire_str.strip_prefix("user.") {
            return Some(stripped.as_bytes().to_vec());
        }

        // upstream: xattrs.c:893-900 - `else if (am_root)` disguises the
        // name under rsync.; otherwise the entry is dropped.
        am_root.is_set().then(|| disguise(wire_name))
    }
}

/// Prefixes `name` with [`RSYNC_PREFIX`], upstream's disguise for a name the
/// receiver cannot store under its own namespace.
///
/// upstream: xattrs.c:881-883 / 894-896 - `memcpy(name, RSYNC_PREFIX,
/// RPRE_LEN)` in front of the received name.
fn disguise(name: &[u8]) -> Vec<u8> {
    let mut local = Vec::with_capacity(RSYNC_PREFIX.len() + name.len());
    local.extend_from_slice(RSYNC_PREFIX.as_bytes());
    local.extend_from_slice(name);
    local
}

/// Removes the [`RSYNC_PREFIX`] disguise from a name a fake-super sender is
/// about to transmit, so the peer sees the name the file had before it was
/// disguised.
///
/// upstream: xattrs.c:537-545 `send_xattr()` - on Linux the strip applies
/// only when `am_root < 0`, and never to an `rsync.%FOO` internal name.
/// Deviation from upstream: non-Linux senders strip regardless of `am_root`
/// upstream; that half is not modelled here.
#[must_use]
pub fn strip_send_disguise(name: &[u8], am_root: AmRoot) -> &[u8] {
    if !cfg!(target_os = "linux") || !am_root.is_fake() {
        return name;
    }
    match name.strip_prefix(RSYNC_PREFIX.as_bytes()) {
        Some(rest) if !rest.is_empty() && rest[0] != b'%' => rest,
        _ => name,
    }
}

/// Returns the text following the `rsync.%` internal-attribute marker, or
/// `None` when `name` is not an rsync internal attribute.
///
/// Both the Linux (`user.rsync.%`) and the non-Linux / wire (`rsync.%`)
/// spellings are recognised. The returned suffix is what upstream compares
/// against `XSTAT_SUFFIX` / `XACC_ACL_SUFFIX` / `XDEF_ACL_SUFFIX` to identify
/// the three fake-super store attributes.
///
/// # Upstream Reference
///
/// `xattrs.c:273` - `name[RPRE_LEN] == '%' && HAS_PREFIX(name, RSYNC_PREFIX)`,
/// then `xattrs.c:276-278` compares `name + RPRE_LEN + 1`.
pub fn rsync_internal_suffix(name: &str) -> Option<&str> {
    name.strip_prefix("user.rsync.%")
        .or_else(|| name.strip_prefix("rsync.%"))
}

/// Reports whether `name` is one of the three fake-super store attributes.
///
/// Upstream drops `rsync.%stat`, `rsync.%aacl`, and `rsync.%dacl` whenever
/// `--fake-super` is active (`am_root < 0`), regardless of role or `-X` level,
/// because they describe the local fake-super store rather than the file's own
/// metadata.
///
/// # Upstream Reference
///
/// `xattrs.c:275-278` - `am_root < 0 && (strcmp(..., XSTAT_SUFFIX) == 0 || ...)`
pub fn is_fake_super_store_attr(name: &str) -> bool {
    matches!(rsync_internal_suffix(name), Some("stat" | "aacl" | "dacl"))
}

/// Checks if an xattr name is an rsync internal attribute.
///
/// Rsync internal attributes use the pattern `rsync.%suffix` or `user.rsync.%suffix`.
/// These are used for storing metadata like stat info and ACLs (the fake-super
/// `%stat`/`%aacl`/`%dacl` channel). A sender transfers them only under `-XX`
/// (`xattrs.c:273-280`, `am_sender && preserve_xattrs < 2`), and a local copy
/// excludes them from both the copy and the delete pass.
pub fn is_rsync_internal(name: &str) -> bool {
    rsync_internal_suffix(name).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A privileged local copy round-trips names through oc's own mapping, so
    /// the inverse must return every local name unchanged; on a non-Linux
    /// host `wire_to_local` would disguise `rsync.nonuser` as
    /// `rsync.rsync.nonuser`.
    #[test]
    fn local_from_own_wire_inverts_local_to_wire() {
        let names: [&[u8]; 6] = [
            b"user.plain",
            b"plain",
            b"rsync.nonuser.equal",
            b"rsync.%stat",
            b"user.user.nested",
            b"user.\xff\xfe",
        ];
        for name in names {
            let wire = local_to_wire(name, true).expect("representable");
            assert_eq!(
                local_from_own_wire(&wire, AmRoot::Privileged).as_deref(),
                Some(name),
                "{name:?} via {wire:?}"
            );
        }
    }

    /// On Linux a local copy's receiver half is upstream's `receive_xattr()`:
    /// with `am_root == 0` a non-user name is dropped, under `--fake-super` it
    /// is stored disguised (`xattrs.c:876-884`).
    #[cfg(target_os = "linux")]
    #[test]
    fn local_from_own_wire_follows_the_receiver_sign_on_linux() {
        assert_eq!(
            local_from_own_wire(b"trusted.t", AmRoot::Unprivileged),
            None
        );
        assert_eq!(
            local_from_own_wire(b"trusted.t", AmRoot::FakeSuper).as_deref(),
            Some(&b"user.rsync.trusted.t"[..])
        );
        assert_eq!(
            local_from_own_wire(b"user.u", AmRoot::Unprivileged).as_deref(),
            Some(&b"user.u"[..])
        );
    }

    #[test]
    fn rsync_internal_detection() {
        assert!(is_rsync_internal("user.rsync.%stat"));
        assert!(is_rsync_internal("user.rsync.%aacl"));
        assert!(is_rsync_internal("rsync.%stat"));
        assert!(!is_rsync_internal("user.rsync.normal"));
        assert!(!is_rsync_internal("rsync.normal"));
        assert!(!is_rsync_internal("user.foo"));
    }

    /// The suffix drives the `--fake-super` gate at `xattrs.c:276-278`, which
    /// compares `name + RPRE_LEN + 1` against `stat`/`aacl`/`dacl`. Returning
    /// the wrong slice would either leak the fake-super store under
    /// `--fake-super` or drop an unrelated `rsync.%` name.
    #[test]
    fn rsync_internal_suffix_strips_both_spellings() {
        assert_eq!(rsync_internal_suffix("user.rsync.%stat"), Some("stat"));
        assert_eq!(rsync_internal_suffix("rsync.%dacl"), Some("dacl"));
        assert_eq!(rsync_internal_suffix("user.rsync.normal"), None);
        assert_eq!(rsync_internal_suffix("user.foo"), None);
    }

    /// Only the three store attributes are suppressed by `--fake-super`; any
    /// other `rsync.%` name is governed by the `-X` level alone
    /// (`xattrs.c:275-278`).
    #[test]
    fn fake_super_store_attrs_are_exactly_stat_aacl_dacl() {
        assert!(is_fake_super_store_attr("user.rsync.%stat"));
        assert!(is_fake_super_store_attr("user.rsync.%aacl"));
        assert!(is_fake_super_store_attr("rsync.%dacl"));
        assert!(!is_fake_super_store_attr("user.rsync.%other"));
        assert!(!is_fake_super_store_attr("user.foo"));
    }

    #[test]
    fn wire_to_local_drops_non_user_for_non_root_on_every_platform() {
        // A plain non-root receiver has no namespace it could store a
        // non-user-namespace xattr in, so upstream DROPS the entry on every
        // platform rather than materializing a disguised copy:
        //   - Linux: xattrs.c:876-880 `if (!am_root && !saw_xattr_filter) {
        //     free(ptr); continue; }`.
        //   - non-Linux: xattrs.c:897-900 falls through to `free(ptr);
        //     continue;` when the name is neither user.* nor (root) disguised.
        // The `user.rsync.*` / `rsync.*` disguise is reserved for a non-zero
        // am_root (fake-super) or an active xattr filter. Disguising instead
        // of dropping surfaced bogus `user.rsync.system.*` xattrs upstream
        // never keeps.
        assert_eq!(
            wire_to_local(b"security.selinux", AmRoot::Unprivileged),
            None
        );
        assert_eq!(
            wire_to_local(b"system.posix_acl_access", AmRoot::Unprivileged),
            None
        );
        assert_eq!(wire_to_local(b"trusted.foo", AmRoot::Unprivileged), None);
    }

    /// upstream: xattrs.c:876-884 - a fake-super receiver (`am_root <= 0`, not 0)
    /// cannot write a non-user namespace either, but instead of dropping the
    /// entry it stores it under the rsync disguise so a later fake-super
    /// sender can restore it. Dropping it (oc before this) lost every
    /// `trusted.*` / `security.*` name on a `--fake-super` backup.
    #[test]
    fn wire_to_local_disguises_non_user_for_fake_super() {
        let expected = [RSYNC_PREFIX.as_bytes(), b"trusted.t"].concat();
        assert_eq!(
            wire_to_local(b"trusted.t", AmRoot::FakeSuper),
            Some(expected)
        );
    }

    /// upstream: xattrs.c:537-545 - a Linux fake-super sender strips the
    /// disguise so the peer receives the original name, leaves an
    /// `rsync.%FOO` internal name alone, and a sender with any other am_root
    /// leaves every name alone.
    #[test]
    fn strip_send_disguise_follows_the_sign_of_am_root() {
        let disguised = [RSYNC_PREFIX.as_bytes(), b"trusted.t"].concat();
        let internal = [RSYNC_PREFIX.as_bytes(), b"%stat"].concat();
        let stripped: &[u8] = if cfg!(target_os = "linux") {
            b"trusted.t"
        } else {
            &disguised
        };
        assert_eq!(strip_send_disguise(&disguised, AmRoot::FakeSuper), stripped);
        assert_eq!(
            strip_send_disguise(&internal, AmRoot::FakeSuper),
            internal.as_slice()
        );
        assert_eq!(
            strip_send_disguise(&disguised, AmRoot::Privileged),
            disguised.as_slice()
        );
        assert_eq!(
            strip_send_disguise(&disguised, AmRoot::Unprivileged),
            disguised.as_slice()
        );
    }

    #[cfg(target_os = "linux")]
    mod linux_tests {
        use super::*;

        #[test]
        fn local_to_wire_keeps_user_prefix_verbatim() {
            // upstream: xattrs.c:533-555 - Linux sender writes the local
            // name byte-for-byte. Stripping `user.` here would diverge
            // from upstream and cause receivers to land the entry in the
            // wrong namespace.
            let result = local_to_wire(b"user.foo", false);
            assert_eq!(result, Some(b"user.foo".to_vec()));
        }

        #[test]
        fn local_to_wire_keeps_rsync_disguise_verbatim() {
            // Non-internal user.rsync.* names are passed verbatim. The
            // fake-super (`am_root < 0`) strip is not modelled here
            // because the live sender always runs with am_root == false.
            let result = local_to_wire(b"user.rsync.system.foo", false);
            assert_eq!(result, Some(b"user.rsync.system.foo".to_vec()));
        }

        /// `local_to_wire` does namespace translation only. Whether an
        /// `rsync.%FOO` name reaches the wire depends on the `-X` level, the
        /// role, and `--fake-super` (`xattrs.c:272-280`), none of which this
        /// function can see, so it must NOT drop the name on its own -
        /// otherwise `-XX` can never transmit the fake-super store.
        #[test]
        fn local_to_wire_leaves_the_internal_gate_to_the_caller() {
            assert_eq!(
                local_to_wire(b"user.rsync.%stat", false),
                Some(b"user.rsync.%stat".to_vec()),
            );
        }

        #[test]
        fn local_to_wire_system_needs_root() {
            assert_eq!(local_to_wire(b"system.foo", false), None);
            assert_eq!(
                local_to_wire(b"system.foo", true),
                Some(b"system.foo".to_vec()),
            );
        }

        #[test]
        fn local_to_wire_other_namespaces_pass_through_for_root() {
            assert_eq!(
                local_to_wire(b"security.selinux", true),
                Some(b"security.selinux".to_vec()),
            );
            assert_eq!(
                local_to_wire(b"trusted.foo", true),
                Some(b"trusted.foo".to_vec()),
            );
        }

        #[test]
        fn wire_to_local_keeps_user_prefix_verbatim() {
            // upstream: xattrs.c:874-876 - names already inside the user
            // namespace are kept byte-for-byte; prepending another `user.`
            // would produce `user.user.foo`.
            let result = wire_to_local(b"user.foo", AmRoot::Unprivileged);
            assert_eq!(result, Some(b"user.foo".to_vec()));
        }

        #[test]
        fn wire_to_local_keeps_user_rsync_internal_verbatim() {
            let result = wire_to_local(b"user.rsync.%stat", AmRoot::Unprivileged);
            assert_eq!(result, Some(b"user.rsync.%stat".to_vec()));
        }

        #[test]
        fn wire_to_local_drops_non_user_for_non_root() {
            // upstream: xattrs.c:876-880 - a plain non-root receiver cannot
            // store a non-user namespace, so `receive_xattr` does
            // `if (!am_root && !saw_xattr_filter) { free(ptr); continue; }`
            // and DROPS the entry. It must NOT be disguised under
            // `user.rsync.<name>`: that path is reserved for fake-super
            // (am_root < 0) or an active xattr filter, neither of which oc
            // models here. Disguising instead of dropping materialised
            // bogus `user.rsync.system.*` xattrs upstream never keeps.
            assert_eq!(wire_to_local(b"system.foo", AmRoot::Unprivileged), None);
            assert_eq!(
                wire_to_local(b"security.selinux", AmRoot::Unprivileged),
                None
            );
            assert_eq!(wire_to_local(b"trusted.foo", AmRoot::Unprivileged), None);
        }

        #[test]
        fn wire_to_local_keeps_non_user_verbatim_for_root() {
            // upstream: xattrs.c:874-885 - root receivers store
            // non-user-namespace names directly into their original
            // namespace.
            assert_eq!(
                wire_to_local(b"system.foo", AmRoot::Privileged),
                Some(b"system.foo".to_vec()),
            );
            assert_eq!(
                wire_to_local(b"security.selinux", AmRoot::Privileged),
                Some(b"security.selinux".to_vec()),
            );
        }
    }

    #[cfg(not(target_os = "linux"))]
    mod non_linux_tests {
        use super::*;

        #[test]
        fn local_to_wire_adds_user_prefix() {
            // upstream: xattrs.c:542-552 - non-Linux senders insert
            // USER_PREFIX so the wire bytes match what a Linux peer
            // would produce.
            let result = local_to_wire(b"foo", false);
            assert_eq!(result, Some(b"user.foo".to_vec()));
        }

        #[test]
        fn local_to_wire_keeps_disguised_rsync_namespace() {
            let result = local_to_wire(b"rsync.system.foo", true);
            assert_eq!(result, Some(b"rsync.system.foo".to_vec()));
        }

        #[test]
        fn wire_to_local_strips_user_prefix() {
            // upstream: xattrs.c:890-892 - non-Linux receivers strip the
            // user. prefix sent over the wire to obtain a flat-namespace
            // local name.
            let result = wire_to_local(b"user.foo", AmRoot::Unprivileged);
            assert_eq!(result, Some(b"foo".to_vec()));
        }
    }
}
