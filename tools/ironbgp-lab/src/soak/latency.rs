//! From a request for one block or unblock to its UPDATE at the router.
//!
//! The start is the host's clock just before the controller sends the RPC;
//! the end is the capture's time of the last octet of the UPDATE at the
//! router's interface. Both are the same clock. The figure so includes the
//! controller's own client and can only be too large, but for the clock's
//! moves, which the monitor bounds, and the capture's own delay, which its
//! once-a-second mark measures.

use std::collections::{BTreeMap, HashMap, VecDeque};

use serde::Serialize;

use super::model::members;
use super::records::{Ask, Phase, PhaseKind, Set};

/// What was going on when the request was made.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum During {
    Rest,
    /// The full table was being sent: from its first request to the arrival
    /// of its last route.
    Load,
    Burst,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Change {
    pub asked: f64,
    pub announce: bool,
    /// Seconds; none if it never arrived.
    pub took: Option<f64>,
}

/// Matches requests for pool addresses with the arrivals of their prefixes.
#[derive(Default)]
pub struct Matcher {
    waiting: HashMap<usize, VecDeque<Ask>>,
    pub done: Vec<Change>,
    /// Arrivals nobody asked for.
    pub unasked: Vec<String>,
}

impl Matcher {
    /// The requests of a run, in order, and the pool's size. Those after the
    /// cycles, which withdraw the pool in one go, are matched like the rest:
    /// [`place`] then leaves them out.
    #[must_use]
    pub fn new(asks: impl IntoIterator<Item = Ask>, pool: usize) -> Self {
        let mut m = Matcher::default();
        for a in asks.into_iter().filter(|a| a.set == Set::Pool) {
            for i in members(&a, pool) {
                m.waiting.entry(i).or_default().push_back(a.clone());
            }
        }
        m
    }

    /// An announcement or a withdrawal of pool address `i` arrived at `t`.
    pub fn arrived(&mut self, i: usize, announce: bool, t: f64) {
        let q = self.waiting.entry(i).or_default();
        // Requests for one address arrive in the order made. One that was
        // overtaken by a later one of the same kind is passed over here and
        // stays without an arrival.
        let Some(at) = q.iter().position(|a| a.announce == announce && a.t <= t) else {
            if self.unasked.len() < 10 {
                self.unasked.push(format!(
                    "pool address {i} {} at {t:.6}",
                    if announce { "announced" } else { "withdrawn" }
                ));
            }
            return;
        };
        for a in q.drain(..=at) {
            let hit = a.announce == announce && a.t <= t;
            self.done.push(Change {
                asked: a.t,
                announce: a.announce,
                took: hit.then_some(t - a.t),
            });
        }
    }

    /// Every change, in the order asked; what never arrived has no time.
    #[must_use]
    pub fn finish(mut self) -> (Vec<Change>, Vec<String>) {
        for a in self.waiting.into_values().flatten() {
            self.done.push(Change {
                asked: a.t,
                announce: a.announce,
                took: None,
            });
        }
        self.done.sort_by(|a, b| a.asked.total_cmp(&b.asked));
        (self.done, self.unasked)
    }
}

/// `q` by nearest rank: the smallest value that at least that share of the
/// values do not exceed. A change that never arrived counts as infinite.
#[must_use]
pub fn percentile(sorted: &[f64], q: f64) -> f64 {
    crate::judge::checks::percentile(sorted, q).unwrap_or(f64::INFINITY)
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Summary {
    pub during: During,
    /// `all`, `block` or `unblock`.
    pub kind: &'static str,
    /// The cycles joined, first and last; none for the whole run.
    pub cycles: Option<(usize, usize)>,
    pub changes: usize,
    pub lost: usize,
    pub p50_ms: f64,
    pub p99_ms: f64,
    pub worst_ms: f64,
}

fn summary(
    during: During,
    kind: &'static str,
    cycles: Option<(usize, usize)>,
    changes: &[Change],
) -> Summary {
    let mut v: Vec<f64> = changes
        .iter()
        .map(|c| c.took.map_or(f64::INFINITY, |s| s * 1000.0))
        .collect();
    v.sort_by(f64::total_cmp);
    Summary {
        during,
        kind,
        cycles,
        changes: v.len(),
        lost: changes.iter().filter(|c| c.took.is_none()).count(),
        p50_ms: percentile(&v, 0.5),
        p99_ms: percentile(&v, 0.99),
        worst_ms: percentile(&v, 1.0),
    }
}

/// Which cycle a request belongs to, and what was going on. `loads` gives,
/// per cycle, when the last route of its load arrived, which may be after the
/// controller had finished sending it.
#[must_use]
pub fn place(t: f64, phases: &[Phase], loads: &BTreeMap<usize, f64>) -> Option<(usize, During)> {
    let p = phases.iter().find(|p| p.start <= t && t < p.end)?;
    let during = match p.kind {
        PhaseKind::Load | PhaseKind::Steady if loads.get(&p.cycle).is_some_and(|end| t <= *end) => {
            During::Load
        }
        PhaseKind::Burst => During::Burst,
        _ => During::Rest,
    };
    Some((p.cycle, during))
}

/// The whole run and then each interval, per situation: blocks, unblocks and
/// both. An interval is consecutive cycles joined until they hold `least`
/// changes; what is left at the end joins the last interval.
#[must_use]
pub fn summarise(placed: &[(usize, During, Change)], least: usize) -> Vec<Summary> {
    let mut out = Vec::new();
    for during in [During::Rest, During::Load, During::Burst] {
        let mine: Vec<&(usize, During, Change)> = placed.iter().filter(|p| p.1 == during).collect();
        let all: Vec<Change> = mine.iter().map(|p| p.2).collect();
        out.push(summary(during, "all", None, &all));
        for (kind, announce) in [("block", true), ("unblock", false)] {
            let some: Vec<Change> = all
                .iter()
                .filter(|c| c.announce == announce)
                .copied()
                .collect();
            out.push(summary(during, kind, None, &some));
        }
        let mut intervals: Vec<(usize, usize, Vec<Change>)> = Vec::new();
        for (cycle, _, c) in mine {
            match intervals.last_mut() {
                Some((_, to, v)) if v.len() < least || *to == *cycle => {
                    *to = *cycle;
                    v.push(*c);
                }
                _ => intervals.push((*cycle, *cycle, vec![*c])),
            }
        }
        if intervals.len() > 1
            && intervals.last().is_some_and(|i| i.2.len() < least)
            && let Some((_, last, v)) = intervals.pop()
            && let Some(before) = intervals.last_mut()
        {
            before.1 = last;
            before.2.extend(v);
        }
        for (from, to, v) in intervals {
            out.push(summary(during, "all", Some((from, to)), &v));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(seq: u64, t: f64, i: usize, announce: bool) -> Ask {
        Ask {
            seq,
            t,
            set: Set::Pool,
            announce,
            first: i,
            step: 1,
            count: 1,
            version: 1,
        }
    }

    #[test]
    fn percentiles_by_nearest_rank() {
        // 1..=200: the 99th percentile is the 198th value, the median the
        // 100th.
        let v: Vec<f64> = (1..=200).map(f64::from).collect();
        assert!((percentile(&v, 0.99) - 198.0).abs() < 1e-9);
        assert!((percentile(&v, 0.5) - 100.0).abs() < 1e-9);
        assert!((percentile(&v, 1.0) - 200.0).abs() < 1e-9);
        // NIST/Excel would interpolate; nearest rank takes a value measured:
        // of 15 20 35 40 50, the 40th percentile is 20.
        assert!((percentile(&[15.0, 20.0, 35.0, 40.0, 50.0], 0.4) - 20.0).abs() < 1e-9);
        assert!(percentile(&[], 0.99).is_infinite());
    }

    #[test]
    fn requests_are_matched_in_order_per_address() {
        let asks = [
            ask(0, 1.0, 5, true),
            ask(1, 1.5, 6, true),
            ask(2, 3.0, 5, false),
            ask(3, 5.0, 5, true),
        ];
        let mut m = Matcher::new(asks, 10);
        m.arrived(5, true, 1.25);
        m.arrived(5, false, 3.5);
        // Before it was asked for, and an address nobody asked for.
        m.arrived(5, true, 4.0);
        m.arrived(9, true, 4.0);
        let (done, unasked) = m.finish();
        let took: Vec<_> = done.iter().map(|c| c.took).collect();
        assert_eq!(took, [Some(0.25), None, Some(0.5), None]);
        assert_eq!(unasked.len(), 2);
    }

    #[test]
    fn one_lost_change_in_fifty_makes_the_p99_infinite() {
        let c = |took| {
            (
                0,
                During::Rest,
                Change {
                    asked: 0.0,
                    announce: true,
                    took,
                },
            )
        };
        let mut v = vec![c(Some(0.01)); 49];
        v.push(c(None));
        let s = &summarise(&v, 10)[0];
        assert!(s.p99_ms.is_infinite() && s.lost == 1);
        assert!((s.p50_ms - 10.0).abs() < 1e-9);
    }

    #[test]
    fn a_bad_last_interval_is_not_hidden_by_a_good_run() {
        // Ten cycles of 100; the last one is slow. Of 1,000 changes 9 in the
        // last cycle take 900 ms: under 1%, so the whole run's p99 is good.
        let mut v = Vec::new();
        for cycle in 0..10 {
            for k in 0..100 {
                let slow = cycle == 9 && k < 9;
                v.push((
                    cycle,
                    During::Rest,
                    Change {
                        asked: 0.0,
                        announce: k % 2 == 0,
                        took: Some(if slow { 0.9 } else { 0.01 }),
                    },
                ));
            }
        }
        let s = summarise(&v, 200);
        let whole = s.iter().find(|s| s.cycles.is_none()).unwrap();
        assert!((whole.p99_ms - 10.0).abs() < 1e-9);
        let last = s
            .iter()
            .rfind(|s| s.during == During::Rest && s.cycles.is_some())
            .unwrap();
        assert_eq!((last.cycles, last.changes), (Some((8, 9)), 200));
        assert!((last.p99_ms - 900.0).abs() < 1e-9);
    }

    #[test]
    fn the_load_ends_with_its_last_route() {
        let p = |kind, start, end| Phase {
            cycle: 3,
            kind,
            start,
            end,
        };
        let phases = [
            p(PhaseKind::Load, 0.0, 10.0),
            p(PhaseKind::Steady, 10.0, 20.0),
            p(PhaseKind::Burst, 20.0, 30.0),
        ];
        let loads = BTreeMap::from([(3, 7.0)]);
        let at = |t| place(t, &phases, &loads);
        assert_eq!(at(6.0), Some((3, During::Load)));
        assert_eq!(at(8.0), Some((3, During::Rest)));
        assert_eq!(at(10.0), Some((3, During::Rest)));
        assert_eq!(at(25.0), Some((3, During::Burst)));
        // The table still arriving after the load phase.
        let loads = BTreeMap::from([(3, 14.0)]);
        let at = |t| place(t, &phases, &loads);
        assert_eq!(at(10.0), Some((3, During::Load)));
        assert_eq!(at(25.0), Some((3, During::Burst)));
        assert_eq!(at(31.0), None);
    }
}
