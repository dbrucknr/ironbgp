//! Whether the planned workload was carried out, from the recorded requests
//! and phases against the plan: a run that skipped its load, its bursts or
//! its single changes proves nothing about them.

use std::collections::{BTreeMap, BTreeSet};

use super::model::members;
use super::plan::Params;
use super::records::{Ask, Phase, PhaseKind, Request, Set};

/// The share of the planned single changes and probe toggles that must have
/// been asked for in each phase. The controller sends them on time whatever
/// the daemon does, so only its own delays are allowed for.
const SHARE: f64 = 0.9;

/// Seconds a burst may start after it was due: its gap after the last one
/// started, or that one's last answer if that came later.
const BURST_LATE: f64 = 1.0;

/// Seconds a phase may be recorded short of its plan: the wall clock being
/// slewed while the controller waits by the monotonic one.
const PHASE_SHORT: f64 = 0.1;

/// What was done, and every way it was not what was planned.
pub struct Performed {
    pub summary: String,
    pub problems: Vec<String>,
}

#[allow(clippy::cast_precision_loss)]
#[must_use]
pub fn check(p: &Params, phases: &[Phase], requests: &[Request]) -> Performed {
    let mut asks: Vec<&Ask> = Vec::new();
    let mut answered: BTreeMap<u64, f64> = BTreeMap::new();
    for r in requests {
        match r {
            Request::Ask(a) => asks.push(a),
            Request::Answer { seq, t, .. } => {
                answered.insert(*seq, *t);
            }
        }
    }
    asks.sort_by(|a, b| a.t.total_cmp(&b.t).then(a.seq.cmp(&b.seq)));
    let mut bad = Vec::new();
    let mut loads = 0usize;
    // Bursts done so far: their sizes are taken in turn over the whole run.
    let mut bursts = 0usize;
    for ph in phases {
        let from = asks.partition_point(|a| a.t < ph.start);
        let to = asks.partition_point(|a| a.t < ph.end);
        let inside = &asks[from..to.max(from)];
        let of = |set: Set| inside.iter().copied().filter(move |a| a.set == set);
        let mut say = |what: String| bad.push(format!("cycle {} {:?}: {what}", ph.cycle, ph.kind));
        // A load lasts as long as it takes; the others, at least as planned.
        let (lasted, least) = match ph.kind {
            PhaseKind::Load => (0.0, 0.0),
            PhaseKind::Steady => (ph.end - ph.start, p.steady),
            PhaseKind::Burst => (ph.end - ph.start, p.burst),
            PhaseKind::Quiet => (ph.end - ph.start, p.quiet),
        };
        if lasted < least - PHASE_SHORT {
            say(format!("lasted {lasted:.1} s of {least} s"));
        }
        if ph.kind == PhaseKind::Quiet {
            if !inside.is_empty() {
                say(format!("{} request(s) in a quiet phase", inside.len()));
            }
            continue;
        }
        let (singles, planned) = (of(Set::Pool).count(), p.rate * (ph.end - ph.start));
        if (singles as f64) < SHARE * planned - 2.0 {
            say(format!("{singles} single changes of {planned:.0} planned"));
        }
        let bulk: Vec<&Ask> = of(Set::Bulk).collect();
        match ph.kind {
            PhaseKind::Load => {
                loads += 1;
                let version = u16::try_from(ph.cycle + 1).unwrap_or(u16::MAX);
                let mut seen = vec![false; p.routes];
                for a in bulk.iter().filter(|a| a.announce && a.version == version) {
                    for i in members(a, p.routes) {
                        seen[i] = true;
                    }
                }
                let n = seen.iter().filter(|s| **s).count();
                if n != p.routes {
                    say(format!(
                        "{n} of {} routes announced with new attributes",
                        p.routes
                    ));
                }
                if !of(Set::Toggle).any(|a| a.announce) {
                    say("no probe block at its end".into());
                }
                if let Some(what) = blocks_in_load(p, inside) {
                    say(what);
                }
            }
            PhaseKind::Steady => {
                if !bulk.is_empty() {
                    say(format!("{} bulk request(s)", bulk.len()));
                }
                // The unblock of what the load blocked, once the router has
                // caught up; then a pair of toggles starts while three more
                // fit in the phase. One at least, or no block was made at rest.
                let caught_up = of(Set::Toggle)
                    .find(|a| !a.announce)
                    .map_or(p.toggle, |a| a.t - ph.start);
                let pairs = ((p.steady - 3.0 * p.toggle - caught_up) / (2.0 * p.toggle))
                    .ceil()
                    .max(1.0);
                for announce in [true, false] {
                    let n = of(Set::Toggle).filter(|a| a.announce == announce).count();
                    if (n as f64) < SHARE * pairs {
                        say(format!(
                            "{n} probe {} of {pairs} planned",
                            if announce { "blocks" } else { "unblocks" }
                        ));
                    }
                }
            }
            PhaseKind::Burst => one_phase(p, ph, &bulk, &answered, &mut bursts, &mut say),
            PhaseKind::Quiet => {}
        }
    }
    // Every size, however few bursts fit in one phase. First in the report,
    // which shows only the first few problems.
    let sizes: BTreeSet<usize> = p.burst_sizes.iter().copied().collect();
    let reached: BTreeSet<usize> = p.burst_sizes.iter().take(bursts).copied().collect();
    for s in sizes.difference(&reached) {
        bad.insert(0, format!("no burst of {s} routes ran"));
    }
    Performed {
        summary: format!("{loads} full loads, {bursts} bursts, single changes at the planned rate"),
        problems: bad,
    }
}

/// What is wrong with the blocks made while a load was being sent: each
/// address kept for it is blocked once.
fn blocks_in_load(p: &Params, inside: &[&Ask]) -> Option<String> {
    let blocked: Vec<usize> = inside
        .iter()
        .filter(|a| a.set == Set::InLoad && a.announce)
        .map(|a| a.first)
        .collect();
    let each: BTreeSet<usize> = blocked.iter().copied().collect();
    (each.len() != p.in_load || blocked.len() != p.in_load).then(|| {
        format!(
            "{} probe blocks of {} while it was being sent",
            blocked.len(),
            p.in_load
        )
    })
}

/// The bursts of one phase: each withdraws the next planned number of routes
/// and announces the same ones again, and the next is never late.
fn one_phase(
    p: &Params,
    ph: &Phase,
    bulk: &[&Ask],
    answered: &BTreeMap<u64, f64>,
    bursts: &mut usize,
    say: &mut impl FnMut(String),
) {
    if p.burst_sizes.is_empty() {
        return;
    }
    let version = u16::try_from(ph.cycle + 1).unwrap_or(u16::MAX);
    let parts: Vec<&[&Ask]> = bulk.chunk_by(|a, b| a.announce == b.announce).collect();
    let mut due = ph.start;
    for pair in parts.chunks(2) {
        let want = p.burst_sizes[*bursts % p.burst_sizes.len()].min(p.routes);
        let shape = |part: &[&Ask]| -> Vec<(usize, usize, usize)> {
            part.iter().map(|a| (a.first, a.step, a.count)).collect()
        };
        let start = pair[0][0].t;
        let whole = matches!(pair, [gone, back]
            if !gone[0].announce
                && back.iter().all(|a| a.version == version)
                && shape(gone) == shape(back)
                && gone.iter().map(|a| a.count).sum::<usize>() == want);
        if !whole {
            say(format!(
                "burst {bursts} is not {want} routes withdrawn and announced again"
            ));
        }
        if start > due + BURST_LATE {
            say(format!("burst {bursts} {:.1} s late", start - due));
        }
        // An unanswered request is the requests check's to report.
        due = pair
            .iter()
            .flat_map(|part| part.iter())
            .filter_map(|a| answered.get(&a.seq).copied())
            .fold(start + p.burst_gap, f64::max);
        *bursts += 1;
    }
    if ph.end > due + BURST_LATE {
        say(format!("no burst in its last {:.1} s", ph.end - due));
    }
}
