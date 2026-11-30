// daemon/stale_timer.rs — when stale routes have been stale too long (RFC 8538
// §4.1).
//
// Pure: no I/O, no daemon state and no clock of its own. The caller says when a
// route became stale and what time it is.
//
// RFC 8538 §4.1 requires "an upper bound on the amount of time a router retains
// the stale routes". The bound is per route: it runs from the session loss that
// made the route stale until the route is re-announced or removed. A further
// loss therefore leaves the time of a still-stale route alone, and gives a
// route re-announced in between a new one.

use std::collections::HashSet;

use pathvector_types::{IpAddress, Nlri};
use tokio::time::Instant;

/// The deadlines of one peer's stale routes in one address family.
///
/// Routes are listed only when losses have to be told apart. The usual case, a
/// single loss, holds one deadline and no prefixes.
#[derive(Debug)]
pub(super) struct StaleDeadlines<A: IpAddress> {
    /// The deadline of every stale route not listed in `earlier`: the routes
    /// the latest loss made stale. Never earlier than any in `earlier`.
    latest: Instant,
    /// Routes already stale at a later loss, with the deadline they had,
    /// soonest first. No prefix is in two entries and no entry is empty.
    earlier: Vec<(Instant, HashSet<Nlri<A>>)>,
}

/// Which stale routes a deadline has caught up with.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Due<A: IpAddress> {
    /// Those of these prefixes that are still stale.
    Listed(HashSet<Nlri<A>>),
    /// Every stale route.
    EveryStaleRoute,
}

impl<A: IpAddress> StaleDeadlines<A> {
    /// The deadlines after a session loss that makes routes stale.
    ///
    /// `previous` is what held before this loss, `still_stale` the prefixes
    /// that were stale already when it happened, and `deadline` the one for the
    /// routes becoming stale now.
    pub(super) fn after_loss(
        previous: Option<Self>,
        still_stale: &HashSet<Nlri<A>>,
        deadline: Instant,
    ) -> Self {
        let Some(mut times) = previous.filter(|_| !still_stale.is_empty()) else {
            return Self {
                latest: deadline,
                earlier: Vec::new(),
            };
        };
        // A prefix no longer stale was re-announced: it leaves its old entry.
        let mut unlisted = still_stale.clone();
        for (_, prefixes) in &mut times.earlier {
            prefixes.retain(|nlri| unlisted.remove(nlri));
        }
        times.earlier.retain(|(_, prefixes)| !prefixes.is_empty());
        if !unlisted.is_empty() {
            times.earlier.push((times.latest, unlisted));
        }
        times.latest = deadline;
        times
    }

    /// The soonest deadline.
    pub(super) fn next(&self) -> Instant {
        self.earlier.first().map_or(self.latest, |&(at, _)| at)
    }

    /// Takes what is due at `now`, if anything, and returns the deadlines still
    /// to come.
    pub(super) fn expire(mut self, now: Instant) -> (Option<Due<A>>, Option<Self>) {
        if self.latest <= now {
            return (Some(Due::EveryStaleRoute), None);
        }
        let passed = self.earlier.partition_point(|&(at, _)| at <= now);
        let due: HashSet<Nlri<A>> = self
            .earlier
            .drain(..passed)
            .flat_map(|(_, prefixes)| prefixes)
            .collect();
        let due = (!due.is_empty()).then_some(Due::Listed(due));
        (due, Some(self))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::Ipv4Addr;
    use std::time::Duration;

    use proptest::prelude::*;

    use super::*;

    const LIMIT: Duration = Duration::from_secs(180);

    fn nlri(n: u8) -> Nlri<Ipv4Addr> {
        Nlri::new(Ipv4Addr::new(10, n, 0, 0), 16).unwrap()
    }

    #[test]
    fn a_single_loss_lists_no_prefixes() {
        let start = Instant::now();
        let times = StaleDeadlines::<Ipv4Addr>::after_loss(None, &HashSet::new(), start + LIMIT);
        assert!(times.earlier.is_empty());
        assert_eq!(times.next(), start + LIMIT);
        let (due, rest) = times.expire(start + LIMIT);
        assert_eq!(due, Some(Due::EveryStaleRoute));
        assert!(rest.is_none());
    }

    #[test]
    fn a_route_still_stale_keeps_its_deadline() {
        let start = Instant::now();
        let first = StaleDeadlines::after_loss(None, &HashSet::new(), start + LIMIT);
        let later = start + Duration::from_secs(60);
        let still = HashSet::from([nlri(1)]);
        let second = StaleDeadlines::after_loss(Some(first), &still, later + LIMIT);

        assert_eq!(second.next(), start + LIMIT);
        let (due, rest) = second.expire(start + LIMIT);
        assert_eq!(due, Some(Due::Listed(still)));
        assert_eq!(rest.unwrap().next(), later + LIMIT);
    }

    /// What happens to a peer's routes between two ticks of a model.
    #[derive(Debug, Clone)]
    enum Step {
        /// The session is lost; every route held becomes or stays stale.
        Lose,
        /// The peer announces a prefix: held and fresh.
        Announce(u8),
        /// The peer withdraws a prefix.
        Withdraw(u8),
        /// Time passes, and what is due is removed.
        Wait(u64),
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            Just(Step::Lose),
            (0u8..6).prop_map(Step::Announce),
            (0u8..6).prop_map(Step::Withdraw),
            (0u64..250).prop_map(Step::Wait),
        ]
    }

    proptest! {
        /// Against a model that keeps, for each route, the time it became
        /// stale: exactly the routes stale for the limit or longer are removed.
        #[test]
        fn prop_each_route_is_removed_a_limit_after_it_became_stale(
            steps in proptest::collection::vec(step(), 0..40),
        ) {
            let mut now = Instant::now();
            // The model: every held route, with when it became stale if it is.
            let mut model: HashMap<Nlri<Ipv4Addr>, Option<Instant>> = HashMap::new();
            // The subject: the held routes' stale flags, and the deadlines.
            let mut held: HashMap<Nlri<Ipv4Addr>, bool> = HashMap::new();
            let mut times: Option<StaleDeadlines<Ipv4Addr>> = None;

            for step in steps {
                match step {
                    Step::Lose => {
                        for since in model.values_mut() {
                            since.get_or_insert(now);
                        }
                        let still: HashSet<_> =
                            held.iter().filter(|(_, stale)| **stale).map(|(n, _)| *n).collect();
                        times = Some(StaleDeadlines::after_loss(times, &still, now + LIMIT));
                        for stale in held.values_mut() {
                            *stale = true;
                        }
                    }
                    Step::Announce(n) => {
                        model.insert(nlri(n), None);
                        held.insert(nlri(n), false);
                    }
                    Step::Withdraw(n) => {
                        model.remove(&nlri(n));
                        held.remove(&nlri(n));
                    }
                    Step::Wait(secs) => {
                        now += Duration::from_secs(secs);
                        model.retain(|_, since| since.is_none_or(|at| now < at + LIMIT));
                        if let Some(current) = times.take() {
                            let (due, rest) = current.expire(now);
                            times = rest;
                            match due {
                                Some(Due::EveryStaleRoute) => held.retain(|_, stale| !*stale),
                                Some(Due::Listed(due)) => {
                                    held.retain(|n, stale| !(*stale && due.contains(n)));
                                }
                                None => {}
                            }
                        }
                    }
                }
                let expected: HashMap<_, _> =
                    model.iter().map(|(n, since)| (*n, since.is_some())).collect();
                prop_assert_eq!(&held, &expected);
                if let Some(times) = &times {
                    prop_assert!(times.next() > now || times.latest > now);
                }
            }
        }
    }
}
