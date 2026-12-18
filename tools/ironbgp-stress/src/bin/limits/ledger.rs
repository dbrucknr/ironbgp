//! What the receiver must end with, worked out from the client's own record of
//! its requests and never from what the daemon says it holds.
//!
//! **One connection** sends a request only once the last one is answered, so
//! its requests have an order, and the last one to name a prefix decides.
//!
//! **Several connections** that name the same prefix have no such order while
//! their requests overlap: the daemon may apply either last. What is certain is
//! that a request answered before another was sent came first. So a prefix may
//! end as any request left it that was not followed by one sent after its
//! answer, and as nothing else. That is the rule for the final value of an
//! atomic register. Connections that keep to their own prefixes always leave
//! exactly one such value.
//!
//! A request the daemon refused changed nothing: the API refuses whole
//! (ADR-093). A request with no answer may or may not have been applied, so it
//! allows both.

use std::{collections::HashMap, ops::Range, time::Instant};

use crate::{
    wire::Prefix,
    workload::{Afi, base_prefix_of, burst_prefix_of},
};

/// Which routes a request names: a range of one of two disjoint sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Set {
    Base,
    Burst,
}

impl Set {
    pub fn prefix(self, afi: Afi, i: u32) -> Prefix {
        match self {
            Set::Base => base_prefix_of(afi, i),
            Set::Burst => burst_prefix_of(afi, i),
        }
    }
}

/// `Some(v)`: originate with attribute variant `v`. `None`: withdraw.
pub type Want = Option<u8>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Applied,
    /// An error status: the daemon answered that it applied nothing.
    Refused(String),
    /// No answer, or one that does not say whether it was applied.
    Unknown(String),
}

/// One request, as the client saw it.
#[derive(Clone, Debug)]
pub struct Request {
    pub set: Set,
    pub range: Range<u32>,
    pub want: Want,
    pub sent: Instant,
    pub answered: Instant,
    pub outcome: Outcome,
}

impl Request {
    /// The request's end, for ordering: one without an answer may still be
    /// applied at any later time.
    fn end(&self) -> Option<Instant> {
        match self.outcome {
            Outcome::Unknown(_) => None,
            _ => Some(self.answered),
        }
    }

    /// Whether neither request is known to have come first, and both name
    /// some prefix.
    fn contends(&self, other: &Self) -> bool {
        let before = |a: &Self, b: &Self| a.end().is_some_and(|e| e <= b.sent);
        self.set == other.set
            && self.range.start < other.range.end
            && other.range.start < self.range.end
            && !before(self, other)
            && !before(other, self)
    }
}

/// A value a prefix may have, and when the request that gave it was answered.
/// `None`: not before anything sent later (it had no answer).
#[derive(Clone, Copy, Debug)]
struct Candidate {
    want: Want,
    end: Option<Instant>,
}

/// The state the receiver must hold.
#[derive(Debug)]
pub struct Ledger {
    afi: Afi,
    /// The routes that must be there, with their variant.
    pub routes: HashMap<Prefix, u8>,
    /// The prefixes with more than one allowed end.
    open: HashMap<Prefix, Vec<Candidate>>,
}

impl Ledger {
    pub fn new(afi: Afi) -> Self {
        Self {
            afi,
            routes: HashMap::new(),
            open: HashMap::new(),
        }
    }

    /// Takes in `requests`, all of them sent after every request taken in
    /// before was answered or given up.
    pub fn take(&mut self, mut requests: Vec<Request>) {
        requests.retain(|r| !matches!(r.outcome, Outcome::Refused(_)));
        requests.sort_by_key(|r| r.sent);
        for (j, r) in requests.iter().enumerate() {
            let alone = r.outcome == Outcome::Applied
                && requests
                    .iter()
                    .enumerate()
                    .all(|(k, o)| j == k || !r.contends(o));
            for i in r.range.clone() {
                let p = r.set.prefix(self.afi, i);
                if alone {
                    self.settle(p, r);
                } else {
                    self.contend(p, r);
                }
            }
        }
        // Where every allowed end is the same, it is certain: unless one is of
        // a request without an answer, which may still follow a later one.
        let open = std::mem::take(&mut self.open);
        for (p, c) in open {
            if c.iter().all(|x| x.want == c[0].want && x.end.is_some()) {
                self.set(p, c[0].want);
            } else {
                self.open.insert(p, c);
            }
        }
    }

    fn set(&mut self, p: Prefix, want: Want) {
        match want {
            Some(v) => {
                self.routes.insert(p, v);
            }
            None => {
                self.routes.remove(&p);
            }
        }
    }

    /// A request that nothing overlaps decides, unless one without an answer
    /// came before it: that one may still be applied.
    fn settle(&mut self, p: Prefix, r: &Request) {
        let late = self.open.remove(&p).unwrap_or_default();
        let mut c: Vec<_> = late.into_iter().filter(|c| c.end.is_none()).collect();
        if c.is_empty() {
            self.set(p, r.want);
        } else {
            self.routes.remove(&p);
            c.push(Candidate {
                want: r.want,
                end: r.end(),
            });
            self.open.insert(p, c);
        }
    }

    fn contend(&mut self, p: Prefix, r: &Request) {
        let before = Candidate {
            want: self.routes.remove(&p),
            end: Some(r.sent),
        };
        let c = self.open.entry(p).or_insert_with(|| vec![before]);
        if r.outcome == Outcome::Applied {
            // What was answered before this was sent is overwritten.
            c.retain(|c| c.end.is_none_or(|e| e > r.sent));
        }
        c.push(Candidate {
            want: r.want,
            end: r.end(),
        });
    }

    /// Whether each prefix has exactly one allowed end.
    pub fn is_certain(&self) -> bool {
        self.open.is_empty()
    }

    /// Compares the receiver's table with this state. `variant` tells which
    /// variant a held route's attributes are, if any.
    pub fn compare(
        &self,
        held: &HashMap<Prefix, u16>,
        variant: impl Fn(u16) -> Option<u8>,
    ) -> Difference {
        let mut d = Difference {
            held: held.len(),
            ..Difference::default()
        };
        for (p, attributes) in held {
            let v = variant(*attributes);
            if let Some(want) = self.routes.get(p) {
                if v != Some(*want) {
                    d.wrong.add(*p);
                }
            } else if let Some(c) = self.open.get(p) {
                if c.iter().all(|c| c.want.is_none()) {
                    d.stale.add(*p);
                } else if v.is_none() || !c.iter().any(|c| c.want == v) {
                    d.wrong.add(*p);
                }
            } else {
                d.stale.add(*p);
            }
        }
        let certain = self.routes.keys();
        let open = self.open.iter();
        let present = open.filter(|(_, c)| c.iter().all(|c| c.want.is_some()));
        for p in certain.chain(present.map(|(p, _)| p)) {
            if !held.contains_key(p) {
                d.missing.add(*p);
            }
        }
        d
    }
}

/// Some prefixes: how many, and the first few.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Found {
    pub count: usize,
    pub examples: Vec<Prefix>,
}

impl Found {
    pub fn add(&mut self, p: Prefix) {
        self.count += 1;
        if self.examples.len() < 3 {
            self.examples.push(p);
        }
    }
}

/// How the receiver's table differs from the ledger.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Difference {
    /// Routes the receiver holds.
    pub held: usize,
    /// Requested and not held.
    pub missing: Found,
    /// Held, and withdrawn or never requested.
    pub stale: Found,
    /// Held with other attributes than requested.
    pub wrong: Found,
}

impl Difference {
    pub fn is_empty(&self) -> bool {
        self.missing.count + self.stale.count + self.wrong.count == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const AFI: Afi = Afi::Ipv4;

    /// A request for burst routes `range`, sent and answered at these times.
    fn req(t0: Instant, ms: (u64, u64), range: Range<u32>, want: Want) -> Request {
        Request {
            set: Set::Burst,
            range,
            want,
            sent: t0 + Duration::from_millis(ms.0),
            answered: t0 + Duration::from_millis(ms.1),
            outcome: Outcome::Applied,
        }
    }

    /// The receiver holding burst routes `held`, as (index, variant).
    fn judge(l: &Ledger, held: &[(u32, u8)]) -> (usize, usize, usize) {
        let held = held
            .iter()
            .map(|(i, v)| (Set::Burst.prefix(AFI, *i), u16::from(*v)))
            .collect();
        let d = l.compare(&held, |a| u8::try_from(a).ok());
        (d.missing.count, d.stale.count, d.wrong.count)
    }

    fn ledger(requests: Vec<Request>) -> Ledger {
        let mut l = Ledger::new(AFI);
        l.take(requests);
        l
    }

    #[test]
    fn on_one_connection_the_last_request_decides() {
        let t = Instant::now();
        // Given out of order: they are ordered by when they were sent.
        let l = ledger(vec![
            req(t, (20, 30), 1..2, None),
            req(t, (0, 10), 0..4, Some(0)),
            req(t, (40, 50), 2..3, Some(1)),
        ]);
        assert!(l.is_certain());
        assert_eq!(judge(&l, &[(0, 0), (2, 1), (3, 0)]), (0, 0, 0));
        // A lost route, a stale one, and one with the old attributes.
        assert_eq!(judge(&l, &[(0, 0), (2, 1)]), (1, 0, 0));
        assert_eq!(judge(&l, &[(0, 0), (1, 0), (2, 1), (3, 0)]), (0, 1, 0));
        assert_eq!(judge(&l, &[(0, 0), (2, 0), (3, 0)]), (0, 0, 1));
    }

    #[test]
    fn overlapping_requests_allow_either_end_and_no_other() {
        let t = Instant::now();
        let l = ledger(vec![
            req(t, (0, 10), 0..1, Some(0)),
            req(t, (20, 40), 0..1, Some(1)),
            req(t, (30, 50), 0..1, None),
        ]);
        assert!(!l.is_certain());
        assert_eq!(judge(&l, &[(0, 1)]), (0, 0, 0));
        assert_eq!(judge(&l, &[]), (0, 0, 0));
        // Variant 0 was answered before either was sent.
        assert_eq!(judge(&l, &[(0, 0)]), (0, 0, 1));
    }

    /// Of A (0–100), B (10–20) and C (30–40), B was answered before C was
    /// sent, so B cannot be last; A and C can.
    #[test]
    fn a_long_request_keeps_only_what_was_not_overwritten_before_the_last_was_sent() {
        let t = Instant::now();
        let l = ledger(vec![
            req(t, (0, 100), 0..1, Some(0)),
            req(t, (10, 20), 0..1, Some(1)),
            req(t, (30, 40), 0..1, Some(2)),
        ]);
        assert_eq!(judge(&l, &[(0, 0)]), (0, 0, 0));
        assert_eq!(judge(&l, &[(0, 2)]), (0, 0, 0));
        assert_eq!(judge(&l, &[(0, 1)]), (0, 0, 1));
        // All three announce, so the route must be there.
        assert_eq!(judge(&l, &[]), (1, 0, 0));
    }

    #[test]
    fn connections_with_their_own_prefixes_leave_one_end() {
        let t = Instant::now();
        let l = ledger(vec![
            req(t, (0, 50), 0..2, Some(0)),
            req(t, (10, 40), 2..4, Some(1)),
        ]);
        assert!(l.is_certain());
        assert_eq!(judge(&l, &[(0, 0), (1, 0), (2, 1), (3, 1)]), (0, 0, 0));
    }

    #[test]
    fn a_later_request_settles_what_overlapping_ones_left_open() {
        let t = Instant::now();
        let mut l = ledger(vec![
            req(t, (0, 20), 0..1, Some(0)),
            req(t, (10, 30), 0..1, None),
        ]);
        assert!(!l.is_certain());
        l.take(vec![req(t, (30, 40), 0..1, Some(2))]);
        assert!(l.is_certain());
        assert_eq!(judge(&l, &[(0, 2)]), (0, 0, 0));
        assert_eq!(judge(&l, &[(0, 0)]), (0, 0, 1));
    }

    #[test]
    fn overlapping_requests_that_agree_leave_one_end() {
        let t = Instant::now();
        let l = ledger(vec![
            req(t, (0, 20), 0..1, Some(3)),
            req(t, (10, 30), 0..1, Some(3)),
        ]);
        assert!(l.is_certain());
        assert_eq!(judge(&l, &[]), (1, 0, 0));
    }

    #[test]
    fn a_refused_request_changes_nothing_and_an_unanswered_one_might_have() {
        let t = Instant::now();
        let refused = Request {
            outcome: Outcome::Refused("RESOURCE_EXHAUSTED".into()),
            ..req(t, (20, 30), 0..2, Some(1))
        };
        let l = ledger(vec![req(t, (0, 10), 0..1, Some(0)), refused]);
        assert!(l.is_certain());
        assert_eq!(judge(&l, &[(0, 0)]), (0, 0, 0));
        assert_eq!(judge(&l, &[(0, 1), (1, 1)]), (0, 1, 1));

        let unanswered = Request {
            outcome: Outcome::Unknown("timed out".into()),
            ..req(t, (20, 30), 0..1, None)
        };
        // Even a request sent after it was given up may be overwritten by it.
        let l = ledger(vec![
            req(t, (0, 10), 0..1, Some(0)),
            unanswered,
            req(t, (40, 50), 0..1, Some(1)),
        ]);
        assert_eq!(judge(&l, &[(0, 1)]), (0, 0, 0));
        assert_eq!(judge(&l, &[]), (0, 0, 0));
        assert_eq!(judge(&l, &[(0, 0)]), (0, 0, 1));
    }

    /// What one prefix may end as, by trying every order in which the daemon
    /// could have applied `requests`: any that keeps a request answered before
    /// another was sent ahead of it. One without an answer may be applied at
    /// any time after it was sent, or never.
    fn every_end(requests: &[Request]) -> Vec<Want> {
        fn go(left: &[&Request], now: Want, ends: &mut Vec<Want>) {
            if left.iter().all(|r| r.end().is_none()) {
                ends.push(now);
            }
            for (k, r) in left.iter().enumerate() {
                let first = left
                    .iter()
                    .all(|o| o.end().is_none_or(|e| e > r.sent) || std::ptr::eq(*o, *r));
                if first {
                    let mut rest = left.to_vec();
                    rest.remove(k);
                    go(&rest, r.want, ends);
                }
            }
        }
        let applied: Vec<_> = requests
            .iter()
            .filter(|r| !matches!(r.outcome, Outcome::Refused(_)))
            .collect();
        let mut ends = Vec::new();
        go(&applied, None, &mut ends);
        ends
    }

    proptest::proptest! {
        /// The ledger allows exactly the ends that some order gives, whether it
        /// takes the requests in at once or in two parts.
        #[test]
        fn the_ledger_allows_exactly_what_some_order_of_the_requests_leaves(
            history in proptest::collection::vec(
                (0_u64..12, 1_u64..6, proptest::option::of(0_u8..3), 0_u8..8),
                1..6,
            ),
            later in proptest::collection::vec(
                (0_u64..12, 1_u64..6, proptest::option::of(0_u8..3), 0_u8..8),
                0..3,
            ),
        ) {
            let t = Instant::now();
            let build = |from: u64, h: &[(u64, u64, Want, u8)]| -> Vec<Request> {
                h.iter()
                    .map(|(sent, took, want, outcome)| Request {
                        outcome: match outcome {
                            0 => Outcome::Unknown("no answer".into()),
                            1 => Outcome::Refused("full".into()),
                            _ => Outcome::Applied,
                        },
                        ..req(t, (from + sent, from + sent + took), 0..1, *want)
                    })
                    .collect()
            };
            // Every request of the first part is over by 17 ms.
            let (first, second) = (build(0, &history), build(20, &later));
            let mut l = ledger(first.clone());
            l.take(second.clone());
            let ends = every_end(&[first, second].concat());
            for want in [None, Some(0), Some(1), Some(2)] {
                let held: Vec<(u32, u8)> = want.map(|v| (0, v)).into_iter().collect();
                let allowed = judge(&l, &held) == (0, 0, 0);
                proptest::prop_assert_eq!(allowed, ends.contains(&want), "{:?}", want);
            }
        }
    }
}
