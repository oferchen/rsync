//! Post-sort hardlink leader/follower reconciliation.
//!
//! After the receiver sorts a file-list segment to match the sender's wire
//! order, the readdir-time `XMIT_HLINK_FIRST` flag set by the sender can no
//! longer be trusted - sorting may have moved a different entry to the
//! front of each hardlink group. These helpers re-derive the per-group
//! leader from sorted positions and, for legacy protocol < 30 streams,
//! synthesise group indices from raw `(dev, ino)` pairs so the rest of the
//! receiver can treat both wire variants uniformly.

use std::collections::HashMap;
use std::io;

use protocol::flist::FileEntry;

/// Reassigns hardlink leader/follower flags based on sorted order.
///
/// The sender sets `XMIT_HLINK_FIRST` during `send_file_entry()` based on readdir
/// (scan) order - the first file encountered with a given (dev, ino) pair gets the
/// flag. After sorting, the first file in sorted order may differ from the readdir
/// leader, especially when `--relative` introduces deep path components that change
/// the sort order.
///
/// This function mirrors upstream `hlink.c:match_gnums()`: it groups entries by
/// `hardlink_idx` (gnum) and assigns `XMIT_HLINK_FIRST` to the first entry in each
/// group in sorted (positional) order, clearing it on all others.
///
/// The `prior_hlinks` map persists across INC_RECURSE segments so that a follower
/// whose leader was received in a previous segment is correctly identified as a
/// follower rather than being promoted to leader (which would happen if only the
/// current segment's entries were considered). Its value says whether the group
/// has a leader yet: a group whose only members so far are inactive has none.
///
/// Must be called after `sort_file_list()` and before any code that inspects
/// `hlink_first()` to decide leader vs follower (transfer, quick-check, hardlink
/// creation).
///
/// `inc_recurse_ndx_start` is the segment's NDX start under INC_RECURSE and
/// `None` otherwise. A gnum first seen in this segment that lies below it has
/// no leader in any list, so the call fails with a `RERR_PROTOCOL` error.
///
/// # Upstream Reference
///
/// - `hlink.c:113 match_gnums()` - post-sort leader/follower assignment with
///   `prior_hlinks` hashtable for cross-segment state
/// - `hlink.c:128-141` - the gnum-before-`ndx_start` `RERR_PROTOCOL` abort
/// - `hlink.c:67 idev_find()` - two-level (dev, ino) hashtable lookup
pub(in crate::receiver) fn match_hard_links(
    entries: &mut [FileEntry],
    prior_hlinks: &mut HashMap<u32, bool>,
    inc_recurse_ndx_start: Option<i32>,
) -> io::Result<()> {
    // Collect the first sorted position for each hardlink group within this segment.
    // Key: hardlink_idx (gnum), Value: index into entries slice. An inactive
    // member is never created, so it cannot lead the group.
    let mut first_in_group: HashMap<u32, usize> = HashMap::new();

    for (i, entry) in entries.iter().enumerate() {
        if let Some(idx) = entry.hardlink_idx().filter(|_| entry.is_active()) {
            first_in_group.entry(idx).or_insert(i);
        }
    }

    // Reassign flags: the leader is the first entry in sorted order, but only
    // if this gnum was not already seen in a prior INC_RECURSE segment.
    // upstream: hlink.c:match_gnums() - `node->data == data_when_new` check
    for (i, entry) in entries.iter_mut().enumerate() {
        if let Some(gnum) = entry.hardlink_idx() {
            let is_first_in_segment = first_in_group.get(&gnum) == Some(&i);
            let prior = prior_hlinks.get(&gnum).copied();

            if is_first_in_segment && prior != Some(true) {
                // upstream: hlink.c:128-141 match_gnums() - an unrecorded gnum
                // before this sub-list's start was never declared a leader.
                if let Some(ndx_start) = inc_recurse_ndx_start
                    && prior.is_none()
                    && i64::from(gnum) < i64::from(ndx_start)
                {
                    // upstream: hlink.c:138-140 - the bare line, no role.
                    return Err(protocol::protocol_violation(format!(
                        "hard-link gnum {gnum} precedes flist start {ndx_start}"
                    )));
                }
                // First occurrence of this gnum across all segments - this is the leader.
                entry.set_hlink_first(true);
                prior_hlinks.insert(gnum, true);
            } else {
                // Not first in segment, led by a prior segment, or inactive.
                entry.set_hlink_first(false);
                // An inactive member still declares its gnum, so a later
                // segment may refer back to it; the next active member leads.
                prior_hlinks.entry(gnum).or_insert(false);
            }
        }
    }
    Ok(())
}

/// Normalizes protocol 28-29 hardlink entries to use `hardlink_idx` and
/// `hlink_first` flags, matching the protocol 30+ representation.
///
/// For protocol < 30, the sender transmits raw (dev, ino) pairs instead of
/// hardlink group indices. This function groups entries by (dev, ino),
/// assigns a synthetic `hardlink_idx` to each group member, and sets
/// `hlink_first` on the first entry in sorted order. An entry whose other links
/// are not in the list, or are inactive, loses the hard-link flags the wire
/// decoder set: it has no leader to wait for and is transferred like any file.
///
/// After this normalization, `is_hardlink_follower()` and `create_hardlinks()`
/// work identically for both protocol versions.
///
/// # Upstream Reference
///
/// - `hlink.c:59 init_hard_links()` and `flist.c:1574-1586` - (dev, ino) pairs
///   mapped to a gnum through `idev_find()`
/// - `hlink.c:200 match_hard_links()` - assigns leader/follower after sorting
/// - `hlink.c:176-182 match_gnums()` - a group of one is not hard-linked
pub(in crate::receiver) fn normalize_pre30_hardlinks(entries: &mut [FileEntry]) {
    // Group entries by (dev, ino) pairs. Key: (dev, ino), Value: list of indices.
    let mut groups: HashMap<(i64, i64), Vec<usize>> = HashMap::new();

    // upstream: flist.c:1564-1590 - every XMIT_HLINKED entry gets a gnum,
    // whatever its type; the sender flags any non-directory with st_nlink > 1
    // (flist.c:1853-1856), so FIFOs, devices and symlinks group too.
    for (i, entry) in entries.iter().enumerate() {
        if !entry.is_active() {
            continue;
        }
        let dev = match entry.hardlink_dev() {
            Some(d) => d,
            None => continue,
        };
        let ino = match entry.hardlink_ino() {
            Some(n) => n,
            None => continue,
        };
        groups.entry((dev, ino)).or_default().push(i);
    }

    // Assign synthetic hardlink_idx and hlink_first flags.
    // Use the first entry's position as the group key to avoid collisions
    // with protocol 30+ gnum values.
    for indices in groups.values() {
        // upstream: hlink.c:176-182 - a group of one loses both flags.
        if let [lone] = indices[..] {
            entries[lone].set_hlinked(false);
            entries[lone].set_hlink_first(false);
            continue;
        }
        // Use the first entry's sorted position as the group's gnum.
        let gnum = indices[0] as u32;
        for (pos, &idx) in indices.iter().enumerate() {
            entries[idx].set_hardlink_idx(gnum);
            entries[idx].set_hlinked(true);
            entries[idx].set_hlink_first(pos == 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::receiver::quick_check::is_hardlink_follower;
    use protocol::flist::FileEntry;

    /// Verifies that `match_hard_links` correctly assigns leader/follower flags
    /// when directory entries are interspersed among hardlinked files, as happens
    /// with `--relative` implied directories.
    ///
    /// After sorting, the first entry in each hardlink group (by sorted position)
    /// must get `hlink_first = true`. Directory entries that are not part of any
    /// hardlink group must be unaffected.
    #[test]
    fn match_hard_links_with_interspersed_directories() {
        // Simulate a sorted file list with implied directories from --relative:
        //   [0] dir  "a/"           (no hardlink)
        //   [1] file "a/orig.txt"   (group 7 - should become leader)
        //   [2] dir  "b/"           (no hardlink)
        //   [3] file "b/link.txt"   (group 7 - should become follower)
        let dir_a = FileEntry::new_directory("a".into(), 0o755);

        let mut leader = FileEntry::new_file("a/orig.txt".into(), 256, 0o644);
        leader.set_hardlink_idx(7);

        let dir_b = FileEntry::new_directory("b".into(), 0o755);

        let mut follower = FileEntry::new_file("b/link.txt".into(), 256, 0o644);
        follower.set_hardlink_idx(7);

        let mut entries = vec![dir_a, leader, dir_b, follower];
        let mut prior_hlinks = HashMap::new();
        match_hard_links(&mut entries, &mut prior_hlinks, None).unwrap();

        // Directory entries remain unaffected
        assert!(!entries[0].hlink_first());
        assert!(!entries[2].hlink_first());

        // First file in group 7 (sorted position 1) becomes leader
        assert!(entries[1].hlink_first());
        // Second file in group 7 (sorted position 3) becomes follower
        assert!(!entries[3].hlink_first());
    }

    /// Verifies `match_hard_links` handles multiple hardlink groups interspersed
    /// with directories. Each group independently assigns its own leader.
    #[test]
    fn match_hard_links_multiple_groups_with_directories() {
        //   [0] dir  "d/"             (no hardlink)
        //   [1] file "d/a.txt"        (group 1 - leader)
        //   [2] file "d/a_link.txt"   (group 1 - follower)
        //   [3] dir  "e/"             (no hardlink)
        //   [4] file "e/b.txt"        (group 4 - leader)
        //   [5] file "e/b_link.txt"   (group 4 - follower)
        let dir_d = FileEntry::new_directory("d".into(), 0o755);

        let mut la = FileEntry::new_file("d/a.txt".into(), 100, 0o644);
        la.set_hardlink_idx(1);

        let mut fa = FileEntry::new_file("d/a_link.txt".into(), 100, 0o644);
        fa.set_hardlink_idx(1);

        let dir_e = FileEntry::new_directory("e".into(), 0o755);

        let mut lb = FileEntry::new_file("e/b.txt".into(), 200, 0o644);
        lb.set_hardlink_idx(4);

        let mut fb = FileEntry::new_file("e/b_link.txt".into(), 200, 0o644);
        fb.set_hardlink_idx(4);

        let mut entries = vec![dir_d, la, fa, dir_e, lb, fb];
        let mut prior_hlinks = HashMap::new();
        match_hard_links(&mut entries, &mut prior_hlinks, None).unwrap();

        // Group 1: position 1 is leader, position 2 is follower
        assert!(entries[1].hlink_first());
        assert!(!entries[2].hlink_first());

        // Group 4: position 4 is leader, position 5 is follower
        assert!(entries[4].hlink_first());
        assert!(!entries[5].hlink_first());
    }

    fn hlinked_file(name: &str, gnum: u32) -> FileEntry {
        let mut entry = FileEntry::new_file(name.into(), 64, 0o644);
        entry.set_hardlink_idx(gnum);
        entry
    }
    fn is_protocol_violation(err: &io::Error) -> bool {
        err.get_ref().is_some_and(
            <dyn std::error::Error + std::marker::Send + std::marker::Sync + 'static>::is::<
                protocol::ProtocolViolation,
            >,
        )
    }
    /// A sub-list follower whose gnum points before the segment start, with no
    /// leader recorded by an earlier segment, references an entry the sender
    /// never declared `XMIT_HLINK_FIRST`.
    ///
    /// WHY: upstream `hlink.c:128-141 match_gnums()` aborts with
    /// `RERR_PROTOCOL`; promoting the entry to leader instead would make the
    /// receiver trust a hostile back-reference and link against nothing.
    #[test]
    fn inc_recurse_gnum_before_segment_start_without_leader_is_refused() {
        let mut entries = vec![hlinked_file("d/b.txt", 2)];
        let mut prior_hlinks = HashMap::new();
        let err = match_hard_links(&mut entries, &mut prior_hlinks, Some(5))
            .expect_err("unrecorded back-reference must abort");
        assert!(
            is_protocol_violation(&err),
            "must map to RERR_PROTOCOL: {err:?}"
        );
        assert_eq!(err.to_string(), "hard-link gnum 2 precedes flist start 5");
    }
    /// The same back-reference is legitimate once an earlier segment recorded
    /// the leader: the entry stays a follower.
    #[test]
    fn inc_recurse_gnum_before_segment_start_with_prior_leader_is_accepted() {
        let mut prior_hlinks = HashMap::new();
        let mut first = vec![hlinked_file("a.txt", 0)];
        match_hard_links(&mut first, &mut prior_hlinks, Some(0)).unwrap();
        assert!(first[0].hlink_first());
        let mut second = vec![hlinked_file("d/b.txt", 0)];
        match_hard_links(&mut second, &mut prior_hlinks, Some(3)).unwrap();
        assert!(!second[0].hlink_first());
    }
    /// A leader whose gnum is inside the current segment is never refused.
    #[test]
    fn inc_recurse_gnum_within_segment_becomes_leader() {
        let mut entries = vec![hlinked_file("d/a.txt", 5), hlinked_file("d/b.txt", 5)];
        let mut prior_hlinks = HashMap::new();
        match_hard_links(&mut entries, &mut prior_hlinks, Some(5)).unwrap();
        assert!(entries[0].hlink_first());
        assert!(!entries[1].hlink_first());
    }

    /// A member whose name was emptied is never created, so leading the group
    /// with it would leave every other member without a link source.
    #[test]
    fn an_inactive_member_never_leads_its_group() {
        let mut entries = vec![
            hlinked_file("", 0),
            hlinked_file("b", 0),
            hlinked_file("c", 0),
        ];
        let mut prior_hlinks = HashMap::new();
        match_hard_links(&mut entries, &mut prior_hlinks, Some(0)).unwrap();
        let leads: Vec<bool> = entries.iter().map(FileEntry::hlink_first).collect();
        assert_eq!(leads, [false, true, false]);
    }

    /// The inactive member still declared the gnum: a later sub-list may refer
    /// back to it, and its first active member leads.
    #[test]
    fn a_gnum_declared_by_an_inactive_member_is_led_by_a_later_segment() {
        let mut prior_hlinks = HashMap::new();
        match_hard_links(&mut [hlinked_file("", 0)], &mut prior_hlinks, Some(0)).unwrap();

        let mut second = vec![hlinked_file("a/h1", 0), hlinked_file("a/h2", 0)];
        match_hard_links(&mut second, &mut prior_hlinks, Some(3)).unwrap();
        assert!(second[0].hlink_first());
        assert!(!second[1].hlink_first());

        let mut third = vec![hlinked_file("b/h3", 0)];
        match_hard_links(&mut third, &mut prior_hlinks, Some(6)).unwrap();
        assert!(!third[0].hlink_first());
    }

    /// Below protocol 30 the group is formed from `(dev, ino)`, and one active
    /// member left on its own is an ordinary file.
    #[test]
    fn normalize_pre30_leaves_inactive_members_out() {
        let member = |name: &str| {
            let mut entry = FileEntry::new_file(name.into(), 64, 0o644);
            entry.set_hardlink_dev(1);
            entry.set_hardlink_ino(42);
            // The wire decoder flags every XMIT_HLINKED entry.
            entry.set_hlinked(true);
            entry
        };
        let mut pair = vec![member(""), member("b")];
        normalize_pre30_hardlinks(&mut pair);
        assert_eq!(pair[1].hardlink_idx(), None);
        assert!(!is_hardlink_follower(&pair[1]));

        let mut trio = vec![member(""), member("b"), member("c")];
        normalize_pre30_hardlinks(&mut trio);
        assert!(trio[1].hlink_first());
        assert!(!trio[2].hlink_first());
        assert_eq!(trio[1].hardlink_idx(), trio[2].hardlink_idx());
    }

    /// Upstream only runs the check under `inc_recurse`; a single flat list has
    /// no earlier segment to refer back to.
    #[test]
    fn gnum_start_check_is_inert_without_inc_recurse() {
        let mut entries = vec![hlinked_file("b.txt", 2)];
        let mut prior_hlinks = HashMap::new();
        match_hard_links(&mut entries, &mut prior_hlinks, None).unwrap();
        assert!(entries[0].hlink_first());
    }
    /// Verifies `normalize_pre30_hardlinks` assigns synthetic hardlink_idx and
    /// hlink_first from (dev, ino) pairs for a simple two-file group.
    #[test]
    fn normalize_pre30_two_file_group() {
        let mut a = FileEntry::new_file("a.txt".into(), 100, 0o644);
        a.set_hardlink_dev(1);
        a.set_hardlink_ino(42);

        let mut b = FileEntry::new_file("b.txt".into(), 100, 0o644);
        b.set_hardlink_dev(1);
        b.set_hardlink_ino(42);

        let mut entries = vec![a, b];
        normalize_pre30_hardlinks(&mut entries);

        // Both entries get the same hardlink_idx
        assert_eq!(entries[0].hardlink_idx(), entries[1].hardlink_idx());
        // First entry is leader
        assert!(entries[0].hlinked());
        assert!(entries[0].hlink_first());
        // Second entry is follower
        assert!(entries[1].hlinked());
        assert!(!entries[1].hlink_first());
    }

    /// A file whose other links are outside the transfer arrives flagged as
    /// hard-linked. Left so, it is a follower without a leader, and no driver
    /// ever requests it.
    #[test]
    fn normalize_pre30_single_entry_not_grouped() {
        let mut a = FileEntry::new_file("only.txt".into(), 50, 0o644);
        a.set_hardlink_dev(99);
        a.set_hardlink_ino(1);
        a.set_hlinked(true);

        let mut entries = vec![a];
        normalize_pre30_hardlinks(&mut entries);

        assert!(entries[0].hardlink_idx().is_none());
        assert!(!entries[0].hlinked());
        assert!(!entries[0].hlink_first());
        assert!(!is_hardlink_follower(&entries[0]));
    }

    /// Verifies `normalize_pre30_hardlinks` handles multiple independent groups.
    #[test]
    fn normalize_pre30_multiple_groups() {
        let mut a1 = FileEntry::new_file("a1.txt".into(), 100, 0o644);
        a1.set_hardlink_dev(1);
        a1.set_hardlink_ino(10);

        let mut a2 = FileEntry::new_file("a2.txt".into(), 100, 0o644);
        a2.set_hardlink_dev(1);
        a2.set_hardlink_ino(10);

        let mut b1 = FileEntry::new_file("b1.txt".into(), 200, 0o644);
        b1.set_hardlink_dev(2);
        b1.set_hardlink_ino(20);

        let mut b2 = FileEntry::new_file("b2.txt".into(), 200, 0o644);
        b2.set_hardlink_dev(2);
        b2.set_hardlink_ino(20);

        let mut entries = vec![a1, a2, b1, b2];
        normalize_pre30_hardlinks(&mut entries);

        // Group A: entries 0, 1
        let idx_a = entries[0].hardlink_idx().unwrap();
        assert_eq!(entries[1].hardlink_idx().unwrap(), idx_a);
        assert!(entries[0].hlink_first());
        assert!(!entries[1].hlink_first());

        // Group B: entries 2, 3
        let idx_b = entries[2].hardlink_idx().unwrap();
        assert_eq!(entries[3].hardlink_idx().unwrap(), idx_b);
        assert!(entries[2].hlink_first());
        assert!(!entries[3].hlink_first());

        // Different groups have different indices
        assert_ne!(idx_a, idx_b);
    }

    /// Verifies `normalize_pre30_hardlinks` skips directories (they carry no dev/ino).
    #[test]
    fn normalize_pre30_skips_directories() {
        let dir = FileEntry::new_directory("dir".into(), 0o755);

        let mut f1 = FileEntry::new_file("f1.txt".into(), 100, 0o644);
        f1.set_hardlink_dev(1);
        f1.set_hardlink_ino(5);

        let mut f2 = FileEntry::new_file("f2.txt".into(), 100, 0o644);
        f2.set_hardlink_dev(1);
        f2.set_hardlink_ino(5);

        let mut entries = vec![dir, f1, f2];
        normalize_pre30_hardlinks(&mut entries);

        // Directory is untouched
        assert!(entries[0].hardlink_idx().is_none());
        // Files are grouped
        assert_eq!(entries[1].hardlink_idx(), entries[2].hardlink_idx());
        assert!(entries[1].hlink_first());
        assert!(!entries[2].hlink_first());
    }

    /// upstream: flist.c:1857-1860 - at protocol 28-29 the sender sends a
    /// (dev, ino) pair for every non-directory with `st_nlink > 1`, and
    /// flist.c:1560-1586 gives each one a gnum whatever its type.
    ///
    /// Why it matters: a hard-linked FIFO, device, or symlink group left
    /// ungrouped is materialised as independent nodes, so an `-aH` pull at
    /// `--protocol=29` splits a set of hard-linked FIFOs that upstream keeps
    /// as one inode.
    #[test]
    fn normalize_pre30_groups_non_regular_entries() {
        let fifo = |name: &str| {
            let mut entry = FileEntry::new_fifo(name.into(), 0o644);
            entry.set_hardlink_dev(3);
            entry.set_hardlink_ino(77);
            entry
        };
        let link = |name: &str| {
            let mut entry = FileEntry::new_symlink(name.into(), 0o777, "target".into());
            entry.set_hardlink_dev(3);
            entry.set_hardlink_ino(88);
            entry
        };

        let mut entries = vec![fifo("fifo"), fifo("fifo-hl"), link("l1"), link("l2")];
        normalize_pre30_hardlinks(&mut entries);

        for (leader, follower) in [(0, 1), (2, 3)] {
            let name = entries[leader].name().to_owned();
            assert!(
                entries[leader].hardlink_idx().is_some(),
                "{name} must be grouped"
            );
            assert_eq!(
                entries[leader].hardlink_idx(),
                entries[follower].hardlink_idx(),
                "{name} and its link must share one group"
            );
            assert!(entries[leader].hlink_first(), "{name} leads its group");
            assert!(entries[follower].hlinked());
            assert!(!entries[follower].hlink_first());
        }
        assert_ne!(entries[0].hardlink_idx(), entries[2].hardlink_idx());
    }

    /// Verifies `normalize_pre30_hardlinks` skips entries without dev/ino.
    #[test]
    fn normalize_pre30_skips_entries_without_dev_ino() {
        let plain = FileEntry::new_file("plain.txt".into(), 100, 0o644);

        let mut linked = FileEntry::new_file("linked.txt".into(), 100, 0o644);
        linked.set_hardlink_dev(1);
        linked.set_hardlink_ino(5);

        let mut entries = vec![plain, linked];
        normalize_pre30_hardlinks(&mut entries);

        // Neither entry forms a group of 2+, so no normalization
        assert!(entries[0].hardlink_idx().is_none());
        assert!(entries[1].hardlink_idx().is_none());
    }

    /// Verifies that `match_hard_links` reassigns the leader when the readdir-order
    /// leader appears after a follower in sorted order. This happens when --relative
    /// paths cause the sender's first-seen file to sort after another file in the
    /// same hardlink group.
    #[test]
    fn match_hard_links_reassigns_leader_after_sort() {
        // Sender saw "z/file.txt" first (readdir order), but after sort
        // "a/file.txt" comes first. Both share hardlink group 5.
        let mut entry_a = FileEntry::new_file("a/file.txt".into(), 300, 0o644);
        entry_a.set_hardlink_idx(5);
        // Sender marked this as follower (not first in readdir order)
        entry_a.set_hlink_first(false);

        let mut entry_z = FileEntry::new_file("z/file.txt".into(), 300, 0o644);
        entry_z.set_hardlink_idx(5);
        // Sender marked this as leader (first in readdir order)
        entry_z.set_hlink_first(true);

        let mut entries = vec![entry_a, entry_z];
        let mut prior_hlinks = HashMap::new();
        match_hard_links(&mut entries, &mut prior_hlinks, None).unwrap();

        // After match_hard_links, sorted position 0 becomes the new leader
        assert!(
            entries[0].hlink_first(),
            "first in sorted order must be leader"
        );
        assert!(
            !entries[1].hlink_first(),
            "second in sorted order must be follower"
        );
    }

    /// Verifies that cross-segment hardlink followers are not promoted to leaders.
    ///
    /// When INC_RECURSE delivers entries in multiple segments, a follower whose
    /// leader was in a previous segment must remain a follower. Before the fix,
    /// `match_hard_links` only saw the current segment and would incorrectly
    /// promote such followers to leaders.
    ///
    /// upstream: hlink.c:match_gnums() - `prior_hlinks` hashtable persists across
    /// segments so cross-segment followers are correctly identified.
    #[test]
    fn cross_segment_follower_not_promoted_to_leader() {
        // Segment 1: contains the leader for gnum 42
        let mut leader = FileEntry::new_file("a/original.txt".into(), 512, 0o644);
        leader.set_hardlink_idx(42);

        let mut seg1 = vec![leader];
        let mut prior_hlinks = HashMap::new();
        match_hard_links(&mut seg1, &mut prior_hlinks, Some(42)).unwrap();

        // Leader in segment 1 should be marked as leader
        assert!(
            seg1[0].hlink_first(),
            "first occurrence of gnum 42 must be leader"
        );
        // prior_hlinks should now contain gnum 42
        assert!(prior_hlinks.contains_key(&42));

        // Segment 2: contains a follower for gnum 42 (cross-directory hardlink)
        let mut follower = FileEntry::new_file("b/link.txt".into(), 512, 0o644);
        follower.set_hardlink_idx(42);

        let mut seg2 = vec![follower];
        match_hard_links(&mut seg2, &mut prior_hlinks, Some(44)).unwrap();

        // Follower in segment 2 must NOT be promoted to leader - its leader is
        // in segment 1.
        assert!(
            !seg2[0].hlink_first(),
            "cross-segment follower must not be promoted to leader"
        );
    }

    /// Verifies that multiple segments with mixed gnums correctly identify
    /// leaders and followers across segment boundaries.
    #[test]
    fn cross_segment_mixed_groups() {
        let mut prior_hlinks = HashMap::new();

        // Segment 1: leader for gnum 10, follower for gnum 10, leader for gnum 20
        let mut a = FileEntry::new_file("a/file1.txt".into(), 100, 0o644);
        a.set_hardlink_idx(10);
        let mut b = FileEntry::new_file("a/file2.txt".into(), 100, 0o644);
        b.set_hardlink_idx(10);
        let mut c = FileEntry::new_file("a/file3.txt".into(), 200, 0o644);
        c.set_hardlink_idx(20);

        let mut seg1 = vec![a, b, c];
        match_hard_links(&mut seg1, &mut prior_hlinks, Some(10)).unwrap();

        assert!(seg1[0].hlink_first(), "gnum 10 leader in seg1");
        assert!(!seg1[1].hlink_first(), "gnum 10 follower in seg1");
        assert!(seg1[2].hlink_first(), "gnum 20 leader in seg1");

        // Segment 2: follower for gnum 10, follower for gnum 20, leader for gnum 30
        let mut d = FileEntry::new_file("b/link1.txt".into(), 100, 0o644);
        d.set_hardlink_idx(10);
        let mut e = FileEntry::new_file("b/link3.txt".into(), 200, 0o644);
        e.set_hardlink_idx(20);
        let mut f = FileEntry::new_file("b/new.txt".into(), 300, 0o644);
        f.set_hardlink_idx(30);

        let mut seg2 = vec![d, e, f];
        match_hard_links(&mut seg2, &mut prior_hlinks, Some(25)).unwrap();

        assert!(!seg2[0].hlink_first(), "gnum 10 cross-segment follower");
        assert!(!seg2[1].hlink_first(), "gnum 20 cross-segment follower");
        assert!(seg2[2].hlink_first(), "gnum 30 new leader in seg2");
    }
}
