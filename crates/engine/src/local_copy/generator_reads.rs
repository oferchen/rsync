//! The generator's clock of a streamed batch under `-H`: which released
//! lists it has read, and the file count its read-ahead floor tests.
//!
//! rsync 3.5.2's sender releases sub-lists on its own lookahead, but the
//! generator matches a list's hard-linked members only when it reads that
//! list. A local walk releases lists on the sender's clock, so this keeps the
//! generator's clock beside it: a list released is queued, and its members
//! join the groups when the generator would read it.
//!
//! # Upstream Reference
//!
//! - `generator.c:2860-2862` - under `-H` with `INC_RECURSE`, each list starts
//!   with `while (!flist_eof && file_total < MIN_FILECNT_LOOKAHEAD/2)
//!   wait_for_receiver()`
//! - `generator.c:2922-2927` - a list ends waiting until the next one is read
//! - `generator.c:2735-2756` - `check_for_finished_files()` frees the first
//!   list once it is not the current one and has nothing in progress or to
//!   redo; `flist.c:3555` - `flist_free()` lowers `file_total`
//! - `io.c:1995-1996` - `wait_for_receiver()` matches each list it reads

use protocol::flist::{HardLinkGroups, MIN_FILECNT_LOOKAHEAD};

/// One released list as the generator sees it.
#[derive(Debug, Default)]
struct ReadList {
    /// NDX of the list's first entry.
    ndx_start: i32,
    /// Entries in the list (`flist->used`).
    used: usize,
    /// Hard-linked regular files as `(group, ndx)`, until the list is read.
    members: Vec<(i32, i32)>,
    /// `flist->in_progress`: transfers whose completion is unread, and
    /// members parked until their group's data is in place.
    in_progress: u32,
    /// `flist->to_redo`: transfers that failed verification.
    to_redo: u32,
}

/// What the generator does next on its way to a list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GeneratorNext {
    /// It waits for the receiver: [`GeneratorReads::wait`].
    Wait,
    /// It is in the list.
    Arrived,
}

/// The generator's read position over the released lists.
#[derive(Debug, Default)]
pub(crate) struct GeneratorReads {
    lists: Vec<ReadList>,
    /// Lists read, a prefix of `lists`.
    read: usize,
    /// Lists freed, a prefix of the lists read: `first_flist` is `freed`.
    freed: usize,
    /// `cur_flist`, once the generator has started.
    cur: Option<usize>,
    /// Whether the read-ahead floor of `cur` is still to be met.
    at_start: bool,
    /// `file_total`: entries over the lists read and not freed.
    file_total: usize,
    /// Whether the sender has released its last list.
    complete: bool,
    /// The list of each transfer whose completion is unread.
    unread: Vec<usize>,
}

impl GeneratorReads {
    /// Queues a list the sender released, starting at `ndx_start` with
    /// `used` entries and `members` hard-linked regular files.
    pub(crate) fn release(&mut self, ndx_start: i32, used: usize, members: Vec<(i32, i32)>) {
        self.lists.push(ReadList {
            ndx_start,
            used,
            members,
            ..ReadList::default()
        });
    }

    /// Notes that the sender has released its last list: reading it sets
    /// `flist_eof` (`NDX_FLIST_EOF` follows it, flist.c:2729-2730).
    pub(crate) fn complete(&mut self) {
        self.complete = true;
    }

    fn eof(&self) -> bool {
        self.complete && self.read == self.lists.len()
    }

    /// What the generator does next on its way to list `target`.
    pub(crate) fn next(&mut self, target: usize) -> GeneratorNext {
        loop {
            let Some(cur) = self.cur else {
                // upstream: main.c do_recv() - the initial list is read
                // before the generator starts.
                if self.read == 0 {
                    return GeneratorNext::Wait;
                }
                self.cur = Some(0);
                self.at_start = true;
                continue;
            };
            if self.at_start {
                if !self.eof() && self.file_total < MIN_FILECNT_LOOKAHEAD / 2 {
                    return GeneratorNext::Wait;
                }
                self.at_start = false;
            }
            if cur >= target {
                return GeneratorNext::Arrived;
            }
            self.free_finished();
            if !self.eof() && self.read <= cur + 1 {
                return GeneratorNext::Wait;
            }
            self.cur = Some(cur + 1);
            self.at_start = true;
        }
    }

    /// One `wait_for_receiver()`: the completions so far are read, then the
    /// next released list, whose members join `groups`. Returns `false` when
    /// no released list was left to read.
    pub(crate) fn wait(&mut self, groups: &mut HardLinkGroups) -> bool {
        for list in self.unread.drain(..) {
            self.lists[list].in_progress -= 1;
        }
        let Some(list) = self.lists.get_mut(self.read) else {
            return false;
        };
        self.file_total += list.used;
        let members = std::mem::take(&mut list.members);
        if !members.is_empty() {
            groups.add_list(members);
        }
        self.read += 1;
        true
    }

    /// Frees each finished list ahead of the current one.
    ///
    /// upstream: generator.c:2735-2756 check_for_finished_files()
    pub(crate) fn free_finished(&mut self) {
        let Some(cur) = self.cur else {
            return;
        };
        while self.freed < cur {
            let first = &self.lists[self.freed];
            if first.in_progress > 0 || first.to_redo > 0 {
                break;
            }
            self.file_total -= first.used;
            self.freed += 1;
        }
    }

    fn list_of(&self, ndx: i32) -> Option<usize> {
        self.lists[..self.read]
            .partition_point(|list| list.ndx_start <= ndx)
            .checked_sub(1)
    }

    /// Notes a transfer of `ndx` requested: its list is in progress until
    /// the generator reads the completion.
    ///
    /// upstream: generator.c:2413-2414
    pub(crate) fn requested(&mut self, ndx: i32) {
        if let Some(list) = self.list_of(ndx) {
            self.lists[list].in_progress += 1;
            self.unread.push(list);
        }
    }

    /// Notes member `ndx` parked until its group's data is in place.
    ///
    /// upstream: generator.c:2255-2257
    pub(crate) fn parked(&mut self, ndx: i32) {
        if let Some(list) = self.list_of(ndx) {
            self.lists[list].in_progress += 1;
        }
    }

    /// Notes parked member `ndx` linked.
    ///
    /// upstream: hlink.c:561-564 finish_hard_link()
    pub(crate) fn linked(&mut self, ndx: i32) {
        if let Some(list) = self.list_of(ndx) {
            self.lists[list].in_progress -= 1;
        }
    }

    /// Notes that the transfer of `ndx` failed verification and is redone.
    ///
    /// upstream: io.c:1270-1278 got_flist_entry_status() FES_REDO
    pub(crate) fn redo(&mut self, ndx: i32) {
        if let Some(list) = self.list_of(ndx) {
            self.lists[list].to_redo += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Releases lists of `sizes` entries each, with no members.
    fn released(sizes: &[usize]) -> GeneratorReads {
        let mut reads = GeneratorReads::default();
        let mut start = 0;
        for &used in sizes {
            reads.release(start, used, Vec::new());
            start += used as i32 + 1;
        }
        reads
    }

    /// Drives the generator to `target`, returning how many lists it read.
    fn walk_to(reads: &mut GeneratorReads, target: usize) -> usize {
        let mut groups = HardLinkGroups::new(true);
        while reads.next(target) == GeneratorNext::Wait {
            assert!(reads.wait(&mut groups), "a wait with nothing to read");
        }
        reads.read
    }

    /// The floor stops reading once 500 entries are listed: a list that
    /// brings the count to exactly 500 is the last one read.
    #[test]
    fn the_floor_reads_until_half_the_lookahead_is_listed() {
        let mut reads = released(&[4, 1, 495, 1]);
        reads.complete();
        assert_eq!(walk_to(&mut reads, 0), 3);

        let mut reads = released(&[4, 1, 490, 1]);
        reads.complete();
        assert_eq!(walk_to(&mut reads, 0), 4);
    }

    /// Reading stops at `flist_eof` even below the floor.
    #[test]
    fn the_floor_stops_at_the_last_list() {
        let mut reads = released(&[4, 1]);
        reads.complete();
        assert_eq!(walk_to(&mut reads, 0), 2);
        assert_eq!(reads.next(1), GeneratorNext::Arrived);
    }

    /// A finished list ahead of the current one is freed, so the next list
    /// start reads again; a list in progress is not.
    #[test]
    fn freeing_a_finished_list_lowers_the_count() {
        let mut reads = released(&[4, 1, 495, 1]);
        reads.complete();
        assert_eq!(walk_to(&mut reads, 1), 3);
        reads.requested(5);
        reads.free_finished();
        assert_eq!(reads.file_total, 496);
        // List 1 holds a transfer whose completion is unread at the end of
        // the list, so the wait at list 2's start reads it and list 3.
        assert_eq!(walk_to(&mut reads, 2), 4);
        assert_eq!(reads.lists[1].in_progress, 0);
        reads.free_finished();
        assert_eq!(reads.file_total, 496);
    }

    /// A list with a redo stays: its entries still count.
    #[test]
    fn a_list_to_redo_is_not_freed() {
        let mut reads = released(&[4, 1, 1]);
        reads.complete();
        walk_to(&mut reads, 1);
        reads.redo(0);
        walk_to(&mut reads, 2);
        reads.free_finished();
        assert_eq!(reads.freed, 0);
    }

    /// A parked member holds its list until it is linked.
    #[test]
    fn a_parked_member_holds_its_list() {
        let mut reads = released(&[2, 1, 1]);
        reads.complete();
        walk_to(&mut reads, 1);
        reads.parked(3);
        walk_to(&mut reads, 2);
        reads.free_finished();
        assert_eq!(reads.freed, 1);
        reads.linked(3);
        reads.free_finished();
        assert_eq!(reads.freed, 2);
    }
}
