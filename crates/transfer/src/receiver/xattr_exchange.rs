//! Xattr list state shared by every entry that references the list.

use std::collections::{HashMap, HashSet};

use protocol::xattr::XattrList;

/// What earlier entries already settled for the xattr lists they share.
///
/// The file list sends one xattr list once and later entries refer to it by
/// index. Upstream keeps the exchange state in those shared items: the
/// generator flips an item it has asked for to `XSTATE_DONE`
/// (`xattrs.c:676-677`) and the receiver replaces the digest with the value
/// it reads (`xattrs.c:779-794`). The sender leaves the run when an item is
/// asked for twice (`xattrs.c:769-772`), so the second entry must send an
/// empty request and take the value the first one fetched.
#[derive(Debug, Default)]
pub(crate) struct XattrExchange {
    requested: HashSet<(usize, u32)>,
    values: HashMap<(usize, u32), Vec<u8>>,
}

impl XattrExchange {
    /// Remembers every item `list` is about to ask the sender for.
    pub(crate) fn note_requested(&mut self, list_ndx: usize, list: &XattrList) {
        self.requested.extend(
            list.iter()
                .filter(|entry| entry.state().needs_send())
                .map(|entry| (list_ndx, entry.num())),
        );
    }

    /// Keeps the `(1-based num, value)` pairs the sender delivered.
    pub(crate) fn store_values(&mut self, list_ndx: usize, values: &[(i32, Vec<u8>)]) {
        for (num, value) in values {
            if let Ok(num) = u32::try_from(*num) {
                self.values.insert((list_ndx, num), value.clone());
            }
        }
    }

    /// Brings a fresh copy of the list up to what earlier entries settled: a
    /// delivered value replaces its digest and an item already asked for is
    /// never asked for again.
    pub(crate) fn settle(&self, list_ndx: usize, list: &mut XattrList) {
        if self.requested.is_empty() && self.values.is_empty() {
            return;
        }
        for entry in list.entries_mut() {
            let key = (list_ndx, entry.num());
            if let Some(value) = self.values.get(&key) {
                entry.set_full_value(value.clone());
            } else if self.requested.contains(&key) {
                entry.mark_done();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use protocol::xattr::{XattrEntry, XattrState};

    use super::*;

    fn shared_list() -> XattrList {
        let mut long = XattrEntry::abbreviated("user.k", vec![0xAB; 16], 100);
        long.set_num(1);
        let mut other = XattrEntry::abbreviated("user.z", vec![0xCD; 16], 64);
        other.set_num(2);
        XattrList::with_entries(vec![long, other])
    }

    /// A second request for an item makes a 3.5.2 sender exit with
    /// "internal abbrev error" (`xattrs.c:769-772`), so an item one entry
    /// asked for must come back settled for the next entry, in that list
    /// only, and its value must reach every later entry once it has arrived.
    #[test]
    fn an_item_is_requested_once_and_its_value_reaches_later_entries() {
        let mut exchange = XattrExchange::default();
        let mut first = shared_list();
        first.entries_mut()[0].mark_todo();
        exchange.note_requested(7, &first);

        let mut second = shared_list();
        exchange.settle(7, &mut second);
        assert_eq!(second.entries()[0].state(), XattrState::Done);
        assert_eq!(
            second.entries()[1].state(),
            XattrState::Abbrev,
            "an item nobody asked for is still open"
        );
        assert!(second.entries()[0].is_abbreviated(), "no value yet");

        let mut other_list = shared_list();
        exchange.settle(8, &mut other_list);
        assert_eq!(other_list.entries()[0].state(), XattrState::Abbrev);

        exchange.store_values(7, &[(1, vec![b'v'; 100])]);
        let mut third = shared_list();
        exchange.settle(7, &mut third);
        assert_eq!(third.entries()[0].datum(), vec![b'v'; 100].as_slice());
        assert!(!third.entries()[0].is_abbreviated());
    }
}
