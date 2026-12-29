//! ACL wire protocol receiving functions.
//!
//! Implements the receive side of the ACL wire protocol, mirroring
//! upstream rsync's `acls.c` receive functions.

use std::io::{self, Read};

use crate::varint::read_varint;

use super::super::constants::{
    MAX_WIRE_ACL_ENTRIES, NAME_IS_USER, NO_ENTRY, XMIT_GROUP_OBJ, XMIT_MASK_OBJ, XMIT_NAME_LIST,
    XMIT_OTHER_OBJ, XMIT_USER_OBJ,
};
use super::super::entry::{AclCache, IdAccess, IdaEntries, RsyncAcl};
use super::encoding::decode_access;
use super::types::{AclType, RecvAclResult};

/// Receives the ida_entries list from the wire.
///
/// # Returns
///
/// The decoded entries and the computed mask bits (OR of all access values).
///
/// # Upstream Reference
///
/// Mirrors `recv_ida_entries()` in `acls.c` lines 929-961.
///
/// Deviation from upstream: ids are returned as sent, together with any name
/// bytes; upstream maps them through `recv_user_name()` / `match_uid()` /
/// `match_gid()` inside this function.
pub fn recv_ida_entries<R: Read + ?Sized>(reader: &mut R) -> io::Result<(IdaEntries, u8)> {
    // upstream: acls.c:932 recv_ida_entries() reads the count via
    // read_varint_bounded(f, 0, MAX_WIRE_ACL_COUNT, "ACL count") (io.c:2247-2256),
    // which aborts with exit_cleanup(RERR_PROTOCOL) (exit 2) on an over-range
    // value. Tag it so the core exit-code mapper yields RERR_PROTOCOL, not the
    // RERR_STREAMIO (12) that a bare InvalidData maps to.
    let raw = read_varint(reader)?;
    let Some(count) = usize::try_from(raw)
        .ok()
        .filter(|count| *count <= MAX_WIRE_ACL_ENTRIES)
    else {
        return Err(crate::protocol_violation::protocol_violation(format!(
            "wire value ACL count out of range: {raw} not in [0,{MAX_WIRE_ACL_ENTRIES}]"
        )));
    };
    let mut entries = IdaEntries::with_capacity(count);
    let mut computed_mask: u8 = 0;

    for _ in 0..count {
        let id = read_varint(reader)? as u32;
        let encoded = read_varint(reader)? as u32;

        let (access, name_follows) = decode_access(encoded, true)?;

        // upstream: acls.c recv_ida_entries() reads name bytes after access
        let name = if name_follows {
            let mut len_buf = [0u8; 1];
            reader.read_exact(&mut len_buf)?;
            let name_len = len_buf[0] as usize;
            let mut name_buf = vec![0u8; name_len];
            reader.read_exact(&mut name_buf)?;
            Some(name_buf)
        } else {
            None
        };

        entries.push(IdAccess { id, access, name });
        computed_mask |= (access & !NAME_IS_USER) as u8;
    }

    Ok((entries, computed_mask & !NO_ENTRY))
}

/// Reads and validates a single object-entry access value from the wire.
///
/// Object entries (`user_obj`, `group_obj`, `mask_obj`, `other_obj`) carry a
/// raw permission mask that must fall within the valid range; an out-of-range
/// peer value surfaces `RERR_STREAMIO` (exit 12) rather than being silently
/// truncated to `u8`.
///
/// # Upstream Reference
///
/// Mirrors the `recv_acl_access(f, NULL)` calls in `acls.c` lines 985-992.
fn recv_obj_access<R: Read + ?Sized>(reader: &mut R) -> io::Result<u8> {
    let encoded = read_varint(reader)? as u32;
    let (access, _) = decode_access(encoded, false)?;
    Ok(access as u8)
}

/// Receives an rsync ACL from the wire.
///
/// # Returns
///
/// Either a cache index (if the sender referenced a cached ACL) or
/// the literal ACL data.
///
/// # Upstream Reference
///
/// Mirrors the wire-reading part of `recv_rsync_acl()` in `acls.c`
/// lines 961-1014. `cached` is the number of ACLs of this type received so far
/// (upstream `racl_list->count`); unlike upstream the literal ACL is not
/// stored here, `receive_acl_cached` does that.
///
/// # Errors
///
/// A wire index that is negative or above `cached` is refused with upstream's
/// `recv_acl_index` message as `InvalidData`, which maps to `RERR_STREAMIO`
/// (12) like upstream's `exit_cleanup(RERR_STREAMIO)`.
pub fn recv_rsync_acl<R: Read + ?Sized>(
    reader: &mut R,
    acl_type: AclType,
    cached: usize,
) -> io::Result<RecvAclResult> {
    // upstream: acls.c:968-974 - `ndx` is the cache index + 1, 0 for a literal
    // ACL; a negative or too-large value ends the transfer.
    let ndx = read_varint(reader)?;
    if !usize::try_from(ndx).is_ok_and(|ndx| ndx <= cached) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "recv_acl_index: {} ACL index {ndx} > {cached}",
                match acl_type {
                    AclType::Access => "ACL_TYPE_ACCESS",
                    AclType::Default => "ACL_TYPE_DEFAULT",
                },
            ),
        ));
    }
    if ndx != 0 {
        return Ok(RecvAclResult::CacheHit(ndx.unsigned_abs() - 1));
    }

    let mut flags_buf = [0u8; 1];
    reader.read_exact(&mut flags_buf)?;
    let flags = flags_buf[0];

    let mut acl = RsyncAcl::new();

    if flags & XMIT_USER_OBJ != 0 {
        acl.user_obj = recv_obj_access(reader)?;
    }
    if flags & XMIT_GROUP_OBJ != 0 {
        acl.group_obj = recv_obj_access(reader)?;
    }
    if flags & XMIT_MASK_OBJ != 0 {
        acl.mask_obj = recv_obj_access(reader)?;
    }
    if flags & XMIT_OTHER_OBJ != 0 {
        acl.other_obj = recv_obj_access(reader)?;
    }
    if flags & XMIT_NAME_LIST != 0 {
        let (entries, computed_mask) = recv_ida_entries(reader)?;
        acl.names = entries;

        // upstream: acls.c:1001-1010 recv_rsync_acl(). When named entries are
        // present but no explicit mask was transmitted, the mask must be
        // reconstructed - a POSIX ACL with named entries requires one.
        //
        // For an ACCESS ACL upstream derives the mask from the file mode group
        // bits, `(mode >> 3) & 7`: the sender's rsync_acl_strip_perms()
        // (acls.c:156-157) drops the mask *only* when it equals those bits, so the
        // mode is the authoritative source. That reconstruction is deferred to
        // reconstruct_acl() at apply time, which has the mode, so the ACCESS
        // mask is left as NO_ENTRY here; folding in the OR of the named-entry
        // access bits would narrow the mask whenever the true mask exceeded them.
        //
        // For a DEFAULT ACL no mode is available (upstream passes mode 0), so
        // upstream folds the group object into the OR of the named-entry access
        // bits: `computed_mask_bits |= group_obj & ~NO_ENTRY`.
        if acl_type == AclType::Default && !acl.names.is_empty() && acl.mask_obj == NO_ENTRY {
            acl.mask_obj = computed_mask | (acl.group_obj & !NO_ENTRY);
        }
    }

    Ok(RecvAclResult::Literal(acl))
}

/// Receives ACL data for a file entry.
///
/// Receives the access ACL, and for directories also receives the default ACL.
///
/// # Returns
///
/// Tuple of (access_result, optional_default_result).
///
/// # Upstream Reference
///
/// Mirrors the wire reads of `receive_acl()` in `acls.c` lines 1018-1024.
pub fn recv_acl<R: Read + ?Sized>(
    reader: &mut R,
    is_directory: bool,
    cache: &AclCache,
) -> io::Result<(RecvAclResult, Option<RecvAclResult>)> {
    let access_result = recv_rsync_acl(reader, AclType::Access, cache.access_count())?;

    let default_result = if is_directory {
        Some(recv_rsync_acl(
            reader,
            AclType::Default,
            cache.default_count(),
        )?)
    } else {
        None
    };

    Ok((access_result, default_result))
}

/// Receives a single rsync ACL from the wire and stores it in the cache.
///
/// Returns the cache index for the received ACL. If the sender referenced
/// a previously cached ACL, validates the index and returns it. If literal
/// ACL data was sent, stores it in the cache and returns the new index.
///
/// # Errors
///
/// Returns an error if the cache index is out of range (sender sent an
/// index beyond what has been cached so far).
///
/// # Upstream Reference
///
/// Mirrors `recv_rsync_acl()` in `acls.c` lines 963-1016, which both
/// reads from wire and appends to `racl_list`, returning the index.
fn recv_rsync_acl_cached<R: Read + ?Sized>(
    reader: &mut R,
    acl_type: AclType,
    cache: &mut AclCache,
) -> io::Result<u32> {
    let cached = match acl_type {
        AclType::Access => cache.access_count(),
        AclType::Default => cache.default_count(),
    };
    match recv_rsync_acl(reader, acl_type, cached)? {
        RecvAclResult::CacheHit(ndx) => Ok(ndx),
        RecvAclResult::Literal(acl) => {
            let ndx = match acl_type {
                AclType::Access => cache.store_access(acl),
                AclType::Default => cache.store_default(acl),
            };
            Ok(ndx)
        }
    }
}

/// Receives ACL data for a file entry, storing results in the cache.
///
/// Reads the access ACL from the wire, and for directories also reads
/// the default ACL. Literal ACL data is stored in the cache. Returns
/// the cache indices for the received ACLs.
///
/// This is the main entry point for ACL reception during flist reading.
/// Symlinks are excluded from ACL processing, matching upstream behavior.
///
/// # Arguments
///
/// * `reader` - Input stream
/// * `is_directory` - Whether this entry is a directory (controls default ACL)
/// * `cache` - ACL cache for storing received ACL definitions
///
/// # Returns
///
/// Tuple of (access_acl_index, optional_default_acl_index).
///
/// # Upstream Reference
///
/// Mirrors `receive_acl()` in `acls.c` lines 1018-1024.
pub fn receive_acl_cached<R: Read + ?Sized>(
    reader: &mut R,
    is_directory: bool,
    cache: &mut AclCache,
) -> io::Result<(u32, Option<u32>)> {
    let access_ndx = recv_rsync_acl_cached(reader, AclType::Access, cache)?;

    let default_ndx = if is_directory {
        Some(recv_rsync_acl_cached(reader, AclType::Default, cache)?)
    } else {
        None
    };

    Ok((access_ndx, default_ndx))
}

#[cfg(test)]
mod edg_panic_tests {
    use super::AclType;
    use super::recv_rsync_acl;
    use std::io;

    /// A malicious peer must not crash the parser by sending a cache index that
    /// underflows the `wire_value - 1` remap. upstream: acls.c:968-974 reads the
    /// index and rejects out-of-range values; the varint i32::MIN must return a
    /// clean InvalidData error rather than panicking under overflow-checks.
    #[test]
    fn recv_rsync_acl_rejects_underflowing_cache_index() {
        // Varint of i32::MIN: leading tag 0xF0 (4 extra bytes) + LE 0x8000_0000.
        let wire = [0xF0u8, 0x00, 0x00, 0x00, 0x80];
        let err = recv_rsync_acl(&mut &wire[..], AclType::Access, 0).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    /// WHY: rsync 3.5.2 ends the transfer on a negative ACL index
    /// (acls.c:968-972, `ndx < 0`). Reading -1 as "literal ACL follows" would
    /// consume the next bytes as ACL data and desynchronise the stream, so the
    /// varint -1 (wire bytes FF FF FF FF FF) must be refused with upstream's
    /// message, without reading past the index.
    #[test]
    fn recv_rsync_acl_refuses_a_negative_index_like_upstream() {
        let wire = [0xF0u8, 0xFF, 0xFF, 0xFF, 0xFF, 0x01];
        let mut reader = &wire[..];
        let err = recv_rsync_acl(&mut reader, AclType::Access, 3).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            err.to_string(),
            "recv_acl_index: ACL_TYPE_ACCESS ACL index -1 > 3"
        );
        assert_eq!(
            reader,
            [0x01],
            "the literal-ACL flags byte must stay unread"
        );
        let err = recv_rsync_acl(&mut &wire[..], AclType::Default, 0).unwrap_err();
        assert_eq!(
            err.to_string(),
            "recv_acl_index: ACL_TYPE_DEFAULT ACL index -1 > 0"
        );
    }

    /// WHY: upstream prints the wire index (cache index + 1) against the
    /// cache length (acls.c:970-971) and accepts an index equal to it.
    #[test]
    fn recv_rsync_acl_checks_the_wire_index_against_the_cache_length() {
        assert!(matches!(
            recv_rsync_acl(&mut &[0x02u8][..], AclType::Access, 2).unwrap(),
            super::RecvAclResult::CacheHit(1)
        ));
        let err = recv_rsync_acl(&mut &[0x03u8][..], AclType::Access, 2).unwrap_err();
        assert_eq!(
            err.to_string(),
            "recv_acl_index: ACL_TYPE_ACCESS ACL index 3 > 2"
        );
    }
}
