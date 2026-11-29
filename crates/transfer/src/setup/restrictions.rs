//! Protocol version compatibility restrictions.
//!
//! Implements the feature-version checks from upstream `compat.c:665-721`.
//! After protocol setup completes, certain features require a minimum protocol
//! version. This module validates those constraints and returns appropriate
//! errors when features are incompatible with the negotiated protocol.
//!
//! # Upstream Reference
//!
//! - `compat.c:664-682` - Protocol < 30 restrictions (ACLs, xattrs)
//! - `compat.c:690-720` - Protocol < 29 restrictions (fuzzy, inplace+basis, multi-basis, prune)

use std::io;

use protocol::ProtocolVersion;

use crate::config::ReferenceDirectory;

/// Transfer flags relevant to protocol compatibility checks.
///
/// Groups the feature flags that `refuse_unsupported_options` needs
/// to validate against the negotiated protocol version.
#[derive(Debug, Clone, Default)]
pub struct ProtocolRestrictionFlags<'a> {
    /// `--acls` / `-A` preservation.
    pub preserve_acls: bool,
    /// `--xattrs` / `-X` preservation.
    pub preserve_xattrs: bool,
    /// `--fuzzy` / `-y` fuzzy matching.
    pub fuzzy_basis: bool,
    /// The `--compare-dest` / `--copy-dest` / `--link-dest` directories. Their
    /// kind names the option in a refusal, as upstream's `alt_dest_opt(0)` does.
    pub basis_dirs: &'a [ReferenceDirectory],
    /// `--inplace` writing.
    pub inplace: bool,
    /// `--prune-empty-dirs` / `-m`.
    pub prune_empty_dirs: bool,
    /// `--delay-symlinks`.
    pub delay_symlinks: bool,
    /// Whether this is a local server (no remote connection).
    pub local_server: bool,
}

/// Refuses options the negotiated protocol cannot carry.
///
/// Every peer runs these checks in `setup_protocol()` before any further
/// exchange, so each side refuses on its own instead of failing mid-transfer.
///
/// # Errors
///
/// A [`protocol::ProtocolViolation`]-tagged error carrying upstream's exact
/// text, so the exit-code mapper yields `RERR_PROTOCOL` (2).
///
/// # Upstream Reference
///
/// - `compat.c:667-680` - `--acls` / `--xattrs` require protocol 30
///   unless `local_server`
/// - `compat.c:690-730` - `--fuzzy`, a basis dir with `--inplace`, several
///   basis dirs, `--prune-empty-dirs` and `--delay-symlinks` require
///   protocol 29
/// - `options.c:1468` `alt_dest_opt()` - a basis dir refusal names the
///   alt-dest option that was given
pub fn refuse_unsupported_options(
    protocol: ProtocolVersion,
    flags: &ProtocolRestrictionFlags<'_>,
) -> io::Result<()> {
    let version: u32 = protocol.into();
    let remote = !flags.local_server;
    let basis_dir_count = flags.basis_dirs.len();
    let alt_dest = flags
        .basis_dirs
        .first()
        .map_or("", |dir| dir.kind().option_name());
    // Upstream's checks in source order: the protocol each needs, whether the
    // option is in use, and the words before, naming and after the option.
    let refusals: [(u32, bool, [&str; 3]); 7] = [
        (30, flags.preserve_acls && remote, ["", "--acls", ""]),
        (30, flags.preserve_xattrs && remote, ["", "--xattrs", ""]),
        (29, flags.fuzzy_basis, ["", "--fuzzy", ""]),
        (
            29,
            basis_dir_count > 0 && flags.inplace,
            ["", alt_dest, " with --inplace"],
        ),
        (
            29,
            basis_dir_count > 1,
            ["Using more than one ", alt_dest, " option"],
        ),
        (29, flags.prune_empty_dirs, ["", "--prune-empty-dirs", ""]),
        (29, flags.delay_symlinks, ["", "--delay-symlinks", ""]),
    ];
    for (required, in_use, [before, option, after]) in refusals {
        if version < required && in_use {
            return Err(protocol::protocol_violation(format!(
                "{before}{option}{after} requires protocol {required} or higher \
                 (negotiated {version})."
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ReferenceDirectoryKind;

    fn proto(version: u8) -> ProtocolVersion {
        ProtocolVersion::try_from(version).unwrap()
    }

    fn basis_dirs(kind: ReferenceDirectoryKind, count: usize) -> Vec<ReferenceDirectory> {
        (0..count)
            .map(|index| ReferenceDirectory::new(kind, format!("basis{index}")))
            .collect()
    }

    /// Upstream tests the options in source order, so the first one in use
    /// decides the line: with two `--link-dest` dirs and `--inplace` it is the
    /// `--inplace` refusal (compat.c:700), not the count one (compat.c:708).
    #[test]
    fn first_upstream_check_in_use_wins() {
        let link = basis_dirs(ReferenceDirectoryKind::Link, 2);
        let flags = ProtocolRestrictionFlags {
            basis_dirs: &link,
            inplace: true,
            prune_empty_dirs: true,
            ..Default::default()
        };
        let err = refuse_unsupported_options(proto(28), &flags).unwrap_err();
        assert_eq!(
            err.to_string(),
            "--link-dest with --inplace requires protocol 29 or higher (negotiated 28)."
        );
    }

    #[test]
    fn protocol_32_no_restrictions() {
        let flags = ProtocolRestrictionFlags {
            preserve_acls: true,
            preserve_xattrs: true,
            fuzzy_basis: true,
            basis_dirs: &basis_dirs(ReferenceDirectoryKind::Link, 3),
            inplace: true,
            prune_empty_dirs: true,
            ..Default::default()
        };
        let result = refuse_unsupported_options(proto(32), &flags);
        assert!(result.is_ok());
    }

    #[test]
    fn protocol_30_allows_acls_and_xattrs() {
        let flags = ProtocolRestrictionFlags {
            preserve_acls: true,
            preserve_xattrs: true,
            ..Default::default()
        };
        assert!(refuse_unsupported_options(proto(30), &flags).is_ok());
    }

    #[test]
    fn protocol_29_rejects_acls() {
        let flags = ProtocolRestrictionFlags {
            preserve_acls: true,
            ..Default::default()
        };
        let err = refuse_unsupported_options(proto(29), &flags).unwrap_err();
        assert!(err.to_string().contains("--acls requires protocol 30"));
    }

    #[test]
    fn protocol_29_rejects_xattrs() {
        let flags = ProtocolRestrictionFlags {
            preserve_xattrs: true,
            ..Default::default()
        };
        let err = refuse_unsupported_options(proto(29), &flags).unwrap_err();
        assert!(err.to_string().contains("--xattrs requires protocol 30"));
    }

    #[test]
    fn protocol_29_allows_acls_for_local_server() {
        let flags = ProtocolRestrictionFlags {
            preserve_acls: true,
            local_server: true,
            ..Default::default()
        };
        assert!(refuse_unsupported_options(proto(29), &flags).is_ok());
    }

    #[test]
    fn protocol_28_rejects_fuzzy() {
        let flags = ProtocolRestrictionFlags {
            fuzzy_basis: true,
            ..Default::default()
        };
        let err = refuse_unsupported_options(proto(28), &flags).unwrap_err();
        assert!(err.to_string().contains("--fuzzy requires protocol 29"));
    }

    #[test]
    fn protocol_28_rejects_basis_dir_with_inplace() {
        let flags = ProtocolRestrictionFlags {
            basis_dirs: &basis_dirs(ReferenceDirectoryKind::Link, 1),
            inplace: true,
            ..Default::default()
        };
        let err = refuse_unsupported_options(proto(28), &flags).unwrap_err();
        assert!(err.to_string().contains("--inplace requires protocol 29"));
    }

    #[test]
    fn protocol_28_rejects_multiple_basis_dirs() {
        let flags = ProtocolRestrictionFlags {
            basis_dirs: &basis_dirs(ReferenceDirectoryKind::Link, 2),
            ..Default::default()
        };
        let err = refuse_unsupported_options(proto(28), &flags).unwrap_err();
        assert!(err.to_string().contains("more than one"));
    }

    #[test]
    fn protocol_28_rejects_prune_empty_dirs() {
        let flags = ProtocolRestrictionFlags {
            prune_empty_dirs: true,
            ..Default::default()
        };
        let err = refuse_unsupported_options(proto(28), &flags).unwrap_err();
        assert!(
            err.to_string()
                .contains("--prune-empty-dirs requires protocol 29")
        );
    }

    #[test]
    fn protocol_29_allows_fuzzy_and_prune() {
        let flags = ProtocolRestrictionFlags {
            fuzzy_basis: true,
            prune_empty_dirs: true,
            basis_dirs: &basis_dirs(ReferenceDirectoryKind::Link, 3),
            inplace: true,
            ..Default::default()
        };
        assert!(refuse_unsupported_options(proto(29), &flags).is_ok());
    }

    #[test]
    fn protocol_28_single_basis_dir_without_inplace_ok() {
        let flags = ProtocolRestrictionFlags {
            basis_dirs: &basis_dirs(ReferenceDirectoryKind::Link, 1),
            ..Default::default()
        };
        assert!(refuse_unsupported_options(proto(28), &flags).is_ok());
    }
}
