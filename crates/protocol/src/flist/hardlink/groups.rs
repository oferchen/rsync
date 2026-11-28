//! The generator's per-member hard-link state, without any I/O.
//!
//! A receiver decides, member by member, which member of a hard-link group
//! carries the data and when the others are linked to it. [`HardLinkGroups`]
//! keeps exactly the state rsync 3.5.2's generator keeps for that - each
//! member's `F_HL_PREV` link and its `FIRST`, `LAST`, `SENT`, `WAIT`, `DONE`
//! and `SKIP` bits, plus one entry per group for the member that finished
//! first - and answers the questions its generator asks. The caller owns all
//! file-system work and decides when a transfer counts as done.
//!
//! # Upstream Reference
//!
//! - `hlink.c:116-200` match_gnums() - links each list's members to the one
//!   before, flags the group's first and last members
//! - `hlink.c:260-303` check_prior() - finds the live member before this one
//! - `hlink.c:307-366` hard_link_check() - joins a transfer in progress or
//!   links to a finished member
//! - `generator.c:2253-2259` - a missing member that is not the last waits
//! - `hlink.c:510-570` finish_hard_link() - walks the chain once the carrier
//!   is done
//! - `hlink.c:601-620` skip_hard_link() - a skipped last member hands the
//!   group to the member before it

use rustc_hash::FxHashMap;

const FIRST: u8 = 1 << 0;
const LAST: u8 = 1 << 1;
const SENT: u8 = 1 << 2;
const WAIT: u8 = 1 << 3;
const DONE: u8 = 1 << 4;
const SKIP: u8 = 1 << 5;

#[derive(Clone, Copy, Debug)]
struct Member {
    group: i32,
    /// `F_HL_PREV`: the member before this one, or the next one in the chain
    /// of a transfer in progress.
    prev: Option<i32>,
    flags: u8,
}

#[derive(Clone, Copy, Debug, Default)]
struct Group {
    /// The last member listed so far (`prior_hlinks` before the group is done).
    last: Option<i32>,
    /// The member that finished first (`prior_hlinks` once it holds a name).
    done: Option<i32>,
}

/// What the generator does with a member it reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HardLinkStep {
    /// Process the member as a file of its own: transfer it, or update it in
    /// place when it is up to date.
    Process,
    /// Leave the member until a later member carries the group's data
    /// (`FLAG_HLINK_WAIT`, generator.c:2255-2257).
    Park,
    /// Wait for the transfer in progress; the member is linked when that
    /// transfer is done (hlink.c:336-353).
    Join,
    /// Link the member to `to`, which is already finished (hlink.c:366).
    Link {
        /// The finished member to link to.
        to: i32,
    },
}

/// Hard-link group state for one receiving generator.
#[derive(Debug, Default)]
pub struct HardLinkGroups {
    inc_recurse: bool,
    members: FxHashMap<i32, Member>,
    groups: FxHashMap<i32, Group>,
}

impl HardLinkGroups {
    /// State for a transfer with or without `CF_INC_RECURSE`.
    #[must_use]
    pub fn new(inc_recurse: bool) -> Self {
        Self {
            inc_recurse,
            ..Self::default()
        }
    }

    /// Adds one received file list's hard-linked members as `(group, ndx)`
    /// pairs, in any order.
    ///
    /// upstream: hlink.c:116-200 match_gnums()
    pub fn add_list(&mut self, members: impl IntoIterator<Item = (i32, i32)>) {
        let mut listed: Vec<(i32, i32)> = members.into_iter().collect();
        listed.sort_unstable();
        let mut start = 0;
        while start < listed.len() {
            let group = listed[start].0;
            let end = start + listed[start..].iter().take_while(|m| m.0 == group).count();
            self.link_run(group, &listed[start..end]);
            start = end;
        }
    }

    fn link_run(&mut self, group: i32, run: &[(i32, i32)]) {
        let state = self.groups.entry(group).or_default();
        let (mut prev, mut first) = (None, true);
        if self.inc_recurse {
            match (state.done, state.last) {
                (Some(_), _) => first = false,
                (None, Some(last)) => {
                    prev = Some(last);
                    first = false;
                    if let Some(member) = self.members.get_mut(&last) {
                        member.flags &= !LAST;
                    }
                }
                (None, None) => {}
            }
        }
        if run.len() == 1 && first && !self.inc_recurse {
            // A lone member of a flat list is not linked to anything
            // (hlink.c:186-191).
            return;
        }
        for (pos, &(_, ndx)) in run.iter().enumerate() {
            let mut flags = 0;
            if pos == 0 && first {
                flags |= FIRST;
            }
            if pos + 1 == run.len() {
                flags |= LAST;
            }
            self.members.insert(ndx, Member { group, prev, flags });
            prev = Some(ndx);
        }
        let state = self.groups.entry(group).or_default();
        if state.done.is_none() {
            state.last = prev;
        }
    }

    /// Whether `ndx` belongs to a hard-link group.
    #[must_use]
    pub fn is_linked(&self, ndx: i32) -> bool {
        self.members.contains_key(&ndx)
    }

    /// Reaches member `ndx`; `exists` says whether its destination name is
    /// present (`statret == 0`).
    ///
    /// upstream: generator.c:1980-1982, hlink.c:307-366, generator.c:2253-2259
    pub fn reach(&mut self, ndx: i32, exists: bool) -> HardLinkStep {
        let Some(member) = self.members.get(&ndx).copied() else {
            return HardLinkStep::Process;
        };
        if member.flags & FIRST == 0
            && let Some(step) = self.check(ndx, member)
        {
            return step;
        }
        let member = self.members.get_mut(&ndx).expect("member exists");
        if !exists && member.flags & LAST == 0 {
            member.flags |= WAIT;
            return HardLinkStep::Park;
        }
        HardLinkStep::Process
    }

    /// hard_link_check() for a member that is not its group's first.
    fn check(&mut self, ndx: i32, member: Member) -> Option<HardLinkStep> {
        let Some(prior) = self.prior(ndx) else {
            // The group finished in an earlier list, or every prior member
            // was skipped (a "virtual first").
            return self.groups[&member.group]
                .done
                .map(|to| HardLinkStep::Link { to });
        };
        let prior_member = self.members[&prior];
        if prior_member.flags & DONE == 0 {
            if prior_member.flags & SENT == 0 {
                return None;
            }
            // hlink.c:342-353 - splice into the chain of the transfer in
            // progress.
            let next = prior_member.prev.filter(|p| self.members.contains_key(p));
            let me = self.members.get_mut(&ndx).expect("member exists");
            me.prev = next;
            me.flags |= SENT | WAIT;
            self.members.get_mut(&prior).expect("prior exists").prev = Some(ndx);
            return Some(HardLinkStep::Join);
        }
        // hlink.c:366-372 - the previous previous is FIRST when prev is not.
        let to = if prior_member.flags & FIRST != 0 {
            prior
        } else {
            self.prior(prior).unwrap_or(prior)
        };
        self.members.get_mut(&ndx).expect("member exists").prev = Some(to);
        Some(HardLinkStep::Link { to })
    }

    /// check_prior(): the live member before `ndx`, skipping skipped ones.
    fn prior(&mut self, ndx: i32) -> Option<i32> {
        let mut prev = self.members[&ndx].prev;
        while let Some(p) = prev {
            let Some(member) = self.members.get(&p) else {
                break;
            };
            if member.flags & SKIP == 0 {
                return Some(p);
            }
            prev = member.prev;
            self.members.get_mut(&ndx).expect("member exists").prev = prev;
        }
        self.members.get_mut(&ndx).expect("member exists").prev = None;
        None
    }

    /// Notes that member `ndx`'s transfer has been requested.
    ///
    /// upstream: generator.c:2414-2417
    pub fn sent(&mut self, ndx: i32) {
        if let Some(member) = self.members.get_mut(&ndx) {
            member.flags |= SENT;
        }
    }

    /// Finishes member `ndx`, which now holds the group's data, and returns
    /// the members to link to it in the order they are linked.
    ///
    /// upstream: hlink.c:510-570 finish_hard_link()
    pub fn done(&mut self, ndx: i32) -> Vec<i32> {
        let Some(member) = self.members.get_mut(&ndx) else {
            return Vec::new();
        };
        member.flags |= FIRST | DONE;
        let group = member.group;
        let mut next = member.prev.take();
        let mut linked = Vec::new();
        while let Some(at) = next {
            let Some(member) = self.members.get_mut(&at) else {
                break;
            };
            member.flags = (member.flags & !(FIRST | WAIT)) | DONE;
            next = member.prev.replace(ndx);
            linked.push(at);
        }
        let state = self.groups.entry(group).or_default();
        if state.done.is_none() {
            state.done = Some(ndx);
        }
        linked
    }

    /// Skips member `ndx`, which will not be processed. When it was its
    /// group's last member, the member before it becomes the last one and is
    /// returned for the caller to reach again.
    ///
    /// upstream: hlink.c:601-620 skip_hard_link(), generator.c:2590-2603
    pub fn skip(&mut self, ndx: i32) -> Option<i32> {
        let member = self.members.get_mut(&ndx)?;
        member.flags |= SKIP;
        if member.flags & LAST == 0 {
            return None;
        }
        let prior = self.prior(ndx)?;
        let prior_member = self.members.get_mut(&prior).expect("prior exists");
        if prior_member.flags & (DONE | SENT) != 0 {
            return None;
        }
        prior_member.flags = (prior_member.flags | LAST) & !WAIT;
        Some(prior)
    }

    /// Members still waiting: parked or joined to a transfer that never
    /// finished.
    pub fn waiting(&self) -> impl Iterator<Item = i32> + '_ {
        self.members
            .iter()
            .filter(|(_, m)| m.flags & WAIT != 0)
            .map(|(&ndx, _)| ndx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const G: i32 = 7;

    /// The fixture rsync 3.5.2 was measured on: `top` in the initial list,
    /// then `a/x`, `b/x` and `c/x` in their own sub-lists, all listed before
    /// the generator reaches them (the hard-link lookahead).
    fn four_lists() -> HardLinkGroups {
        let mut groups = HardLinkGroups::new(true);
        for ndx in [1, 4, 7, 10] {
            groups.add_list([(G, ndx)]);
        }
        groups
    }

    /// Fresh destination: every member but the last waits, the last carries
    /// the data, and the chain links the others back to front.
    /// 3.5.2: `>f c/x`, then `hf b/x`, `hf a/x`, `hf top`.
    #[test]
    fn a_fresh_group_parks_all_but_the_last_and_links_back_to_front() {
        let mut groups = four_lists();
        assert_eq!(groups.reach(1, false), HardLinkStep::Park);
        assert_eq!(groups.reach(4, false), HardLinkStep::Park);
        assert_eq!(groups.reach(7, false), HardLinkStep::Park);
        assert_eq!(groups.reach(10, false), HardLinkStep::Process);
        groups.sent(10);
        assert_eq!(groups.done(10), [7, 4, 1]);
        assert_eq!(groups.waiting().count(), 0);
    }

    /// Existing a/x and b/x: the first existing member carries the data,
    /// later members join its transfer, and the chain runs front to back.
    /// 3.5.2: `>f..t a/x`, then `hf b/x`, `hf c/x`, `hf top`.
    #[test]
    fn an_existing_member_carries_and_later_members_join_its_transfer() {
        let mut groups = four_lists();
        assert_eq!(groups.reach(1, false), HardLinkStep::Park);
        assert_eq!(groups.reach(4, true), HardLinkStep::Process);
        groups.sent(4);
        assert_eq!(groups.reach(7, true), HardLinkStep::Join);
        assert_eq!(groups.reach(10, false), HardLinkStep::Join);
        assert_eq!(groups.done(4), [7, 10, 1]);
        assert_eq!(groups.waiting().count(), 0);
    }

    /// A member reached after its group is done links at its own place to
    /// the member that finished (hlink.c:366).
    #[test]
    fn a_member_after_the_carrier_finished_links_in_place() {
        let mut groups = HardLinkGroups::new(true);
        groups.add_list([(G, 2)]);
        assert_eq!(groups.reach(2, false), HardLinkStep::Process);
        groups.sent(2);
        assert!(groups.done(2).is_empty());
        groups.add_list([(G, 9)]);
        assert_eq!(groups.reach(9, false), HardLinkStep::Link { to: 2 });
    }

    /// The same, with a done member that was not first: the link goes to the
    /// member that finished first.
    #[test]
    fn a_link_after_a_finished_chain_names_the_first_done_member() {
        let mut groups = four_lists();
        groups.reach(1, false);
        groups.reach(4, true);
        groups.sent(4);
        groups.reach(7, true);
        groups.reach(10, false);
        groups.done(4);
        groups.add_list([(G, 20)]);
        assert_eq!(groups.reach(20, true), HardLinkStep::Link { to: 4 });
    }

    /// A member whose prior member is parked looks for a leader: it is
    /// processed on its own existence.
    #[test]
    fn a_member_behind_a_parked_one_follows_its_own_existence() {
        let mut groups = four_lists();
        groups.reach(1, false);
        assert_eq!(groups.reach(4, false), HardLinkStep::Park);
        let mut groups = four_lists();
        groups.reach(1, false);
        assert_eq!(groups.reach(4, true), HardLinkStep::Process);
    }

    /// A flat list's lone member is no hard link at all (hlink.c:186-191).
    #[test]
    fn a_lone_flat_member_is_not_linked() {
        let mut groups = HardLinkGroups::new(false);
        groups.add_list([(G, 3), (8, 4), (8, 6)]);
        assert!(!groups.is_linked(3));
        assert!(groups.is_linked(4) && groups.is_linked(6));
        assert_eq!(groups.reach(4, false), HardLinkStep::Park);
        assert_eq!(groups.reach(6, false), HardLinkStep::Process);
        assert_eq!(groups.done(6), [4]);
    }

    /// A skipped last member hands the group to the member before it, which
    /// is reached again as the last (skip_hard_link()).
    #[test]
    fn a_skipped_last_member_hands_the_group_back() {
        let mut groups = four_lists();
        for ndx in [1, 4, 7] {
            groups.reach(ndx, false);
        }
        assert_eq!(groups.skip(10), Some(7));
        assert_eq!(groups.reach(7, false), HardLinkStep::Process);
        groups.sent(7);
        assert_eq!(groups.done(7), [4, 1]);
    }

    /// Members left waiting are reported, so a caller can tell a group
    /// whose carrier never finished.
    #[test]
    fn waiting_members_are_reported_until_the_carrier_finishes() {
        let mut groups = four_lists();
        groups.reach(1, false);
        groups.reach(4, false);
        let mut waiting: Vec<i32> = groups.waiting().collect();
        waiting.sort_unstable();
        assert_eq!(waiting, [1, 4]);
    }
}
