//! The prefixes last originated as urgent (#789, ADR-122): what a new session
//! is sent first in its initial update, so that what a caller marked as urgent
//! does not go in address order with the rest of a large table.
//!
//! - An urgent origination puts its prefix last. An ordinary one changes
//!   nothing here. Any withdrawal takes the prefix out, so the list holds only
//!   prefixes that are originated now.
//! - At most [`MOST`]: past it, the oldest are forgotten. That affects when a
//!   prefix goes and nothing else: the walk over the table sends every prefix
//!   this list does not.
//! - One list for all peers. A session keeps its place in it as a number
//!   ([`Unvisited`]), not a copy.

use std::collections::BTreeMap;
use std::ops::Range;

use ironbgp_types::{IpAddress, Nlri};

/// The most prefixes remembered for each family. Provisional: to be settled by
/// measurement (#789).
pub(crate) const MOST: usize = 10_000;

/// The part of the list a session has yet to visit, by the numbers of its
/// entries. Its end is fixed when the session starts: what is originated as
/// urgent later is a change, and goes as one.
pub(crate) type Unvisited = Range<u64>;

#[derive(Debug)]
pub(crate) struct RecentUrgent<A: IpAddress> {
    by_number: BTreeMap<u64, Nlri<A>>,
    numbers: BTreeMap<Nlri<A>, u64>,
    next: u64,
    most: usize,
}

impl<A: IpAddress> Default for RecentUrgent<A> {
    fn default() -> Self {
        Self {
            by_number: BTreeMap::new(),
            numbers: BTreeMap::new(),
            next: 0,
            most: MOST,
        }
    }
}

impl<A: IpAddress> RecentUrgent<A> {
    /// `nlri` has been originated as urgent: it is the latest.
    pub(crate) fn originated(&mut self, nlri: Nlri<A>) {
        let nlri = nlri.masked();
        if let Some(old) = self.numbers.insert(nlri, self.next) {
            self.by_number.remove(&old);
        }
        self.by_number.insert(self.next, nlri);
        self.next += 1;
        if self.by_number.len() > self.most
            && let Some((_, oldest)) = self.by_number.pop_first()
        {
            self.numbers.remove(&oldest);
        }
    }

    /// `nlri` is not originated any more.
    pub(crate) fn withdrawn(&mut self, nlri: &Nlri<A>) {
        #[cfg(test)]
        if super::mutants::active(super::mutants::Mutant::RecentKeepsWithdrawn) {
            return;
        }
        if let Some(number) = self.numbers.remove(&nlri.masked()) {
            self.by_number.remove(&number);
        }
    }

    /// All of the list as it is now, for a session that starts.
    pub(crate) fn all(&self) -> Unvisited {
        0..self.next
    }

    /// The first prefix of `unvisited`, which is then visited.
    pub(crate) fn visit(&self, unvisited: &mut Unvisited) -> Option<Nlri<A>> {
        if unvisited.is_empty() {
            return None;
        }
        let Some((&number, &nlri)) = self.by_number.range(unvisited.clone()).next() else {
            unvisited.start = unvisited.end;
            return None;
        };
        unvisited.start = number + 1;
        Some(nlri)
    }

    #[cfg(test)]
    pub(crate) fn remember_at_most(&mut self, most: usize) {
        self.most = most;
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        assert_eq!(self.by_number.len(), self.numbers.len());
        self.numbers.len()
    }
}
