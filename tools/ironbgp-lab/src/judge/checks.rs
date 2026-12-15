//! The verdicts: each compares what the ledger says the router must hold
//! (`model::Expected`) with one of two independent views of what it does
//! hold: its own table (`rib`) and the session on the wire (`wire`). Every
//! verdict is judged per address family.
//!
//! These are pure functions of their inputs, tested here against hand-made
//! inputs, each with the defect it must catch.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde::Serialize;
use serde_json::{Value, json};

use super::model::{Change, Expected, Family, Net, PeerRoute, State, refused};
use super::rib::Rib;
use super::wire::{Capture, Kind};

/// The outcome of one verdict.
#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub id: String,
    pub pass: bool,
    pub reason: String,
    pub detail: Value,
}

/// Everything a judgement is made from.
pub struct Inputs<'a> {
    pub expected: &'a Expected,
    pub capture: &'a Capture,
    /// The router's table per family; a family missing here was not read,
    /// and its RIB verdicts fail.
    pub rib: &'a BTreeMap<Family, Rib>,
    /// The prefixes the router's import policy refused, per family.
    pub filtered: &'a BTreeMap<Family, BTreeMap<Net, PeerRoute>>,
    /// Seconds from a request to the UPDATE that carries it. A correctness
    /// bound, not a performance target: generous on purpose (see README).
    pub latency_limit: f64,
    /// The same for a withdrawal: tighter, because ironbgpd's design sends
    /// a withdrawal at once rather than holding it for MRAI (RFC 4271
    /// §9.2.1.1 would allow the hold). It also bounds when a session reset
    /// may stand in for a withdrawal that was never sent.
    pub withdraw_limit: f64,
    /// BGP sessions the scenario expects on the wire (1 + resets).
    pub expect_sessions: usize,
    /// Whether the scenario sends routes into the refused ranges, so that
    /// the refusal verdict must find some.
    pub refusal: bool,
    /// Whether the scenario cuts the link (`judge.partition`).
    pub partition: bool,
}

/// The names of the verdicts a run declares, for `families`.
#[must_use]
pub fn declared(refusal: bool, partition: bool) -> Vec<String> {
    let mut v = vec!["judge.sessions".to_owned()];
    if partition {
        v.push("judge.partition".to_owned());
    }
    for f in Family::ALL {
        for name in VERDICTS {
            v.push(format!("judge.{name}.{}", f.name()));
        }
        if refusal {
            v.push(format!("judge.refusal.{}", f.name()));
        }
    }
    v
}

/// Verdicts judged per family.
pub const VERDICTS: [&str; 7] = [
    "rib.set",
    "rib.attrs",
    "wire.set",
    "wire.attrs",
    "last_intent",
    "latency",
    "churn",
];

const EXAMPLES: usize = 10;

fn check(id: String, failures: &[String], total_failures: usize, detail: Value) -> Check {
    Check {
        id,
        pass: total_failures == 0,
        reason: if total_failures == 0 {
            String::new()
        } else {
            format!(
                "{total_failures} problem(s); first: {}",
                failures
                    .iter()
                    .take(3)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("; ")
            )
        },
        detail,
    }
}

/// One prefix's wire history: `(time, stream, route or withdrawn)`.
type WireEvent = (f64, u64, Option<Arc<PeerRoute>>);
type Events = Vec<WireEvent>;

struct Wire {
    events: BTreeMap<Net, Events>,
    /// First and last message time of each stream.
    span: BTreeMap<u64, (f64, f64)>,
    /// The session the run ended in: the stream whose first UPDATE from the
    /// speaker came last.
    last: Option<u64>,
    /// ROUTE-REFRESH from the router, by stream and family: every time.
    /// Each lets every prefix of that family be sent once more unchanged
    /// (the answer re-advertises the table, RFC 2918 §4), once.
    refresh: BTreeMap<(u64, Family), Vec<f64>>,
}

fn wire(cap: &Capture) -> Wire {
    let mut w = Wire {
        events: BTreeMap::new(),
        span: BTreeMap::new(),
        last: None,
        refresh: BTreeMap::new(),
    };
    let mut first_update: BTreeMap<u64, f64> = BTreeMap::new();
    for m in &cap.msgs {
        let s = w.span.entry(m.stream).or_insert((m.t, m.t));
        s.0 = s.0.min(m.t);
        s.1 = s.1.max(m.t);
        if m.from_speaker && matches!(m.kind, Kind::Update { .. }) {
            first_update.entry(m.stream).or_insert(m.t);
        }
        match &m.kind {
            Kind::RouteRefresh(Some(f)) if !m.from_speaker => {
                w.refresh.entry((m.stream, *f)).or_default().push(m.t);
            }
            // RFC 4271 §9 (and RFC 7606 §5.3): a prefix both withdrawn and
            // announced in one UPDATE ends announced, so withdrawals first.
            Kind::Update {
                withdrawn,
                announced,
            } if m.from_speaker => {
                for p in withdrawn {
                    w.events.entry(*p).or_default().push((m.t, m.stream, None));
                }
                for (p, r) in announced {
                    w.events
                        .entry(*p)
                        .or_default()
                        .push((m.t, m.stream, Some(r.clone())));
                }
            }
            _ => {}
        }
    }
    w.last = first_update
        .iter()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .map(|(s, _)| *s);
    w
}

fn same(state: &State, wire: Option<&PeerRoute>) -> bool {
    match (state, wire) {
        (State::Absent, None) => true,
        (State::Present(a), Some(b)) => a == b,
        _ => false,
    }
}

fn show(r: Option<&PeerRoute>) -> String {
    r.map_or_else(|| "absent".to_owned(), |r| format!("{r:?}"))
}

fn diff_routes(want: &PeerRoute, got: &PeerRoute) -> String {
    let mut d = Vec::new();
    if want.origin != got.origin {
        d.push(format!("origin {:?} != {:?}", got.origin, want.origin));
    }
    if want.as_path != got.as_path {
        d.push(format!("as_path {:?} != {:?}", got.as_path, want.as_path));
    }
    if want.next_hop != got.next_hop {
        d.push(format!("next_hop {} != {}", got.next_hop, want.next_hop));
    }
    if want.med != got.med {
        d.push(format!("med {:?} != {:?}", got.med, want.med));
    }
    if want.local_pref != got.local_pref {
        d.push(format!(
            "local_pref {:?} != {:?}",
            got.local_pref, want.local_pref
        ));
    }
    if want.communities != got.communities {
        let f = |s: &BTreeSet<u32>| {
            s.iter()
                .map(|c| format!("{}:{}", c >> 16, c & 0xffff))
                .collect::<Vec<_>>()
                .join(" ")
        };
        d.push(format!(
            "communities [{}] != [{}]",
            f(&got.communities),
            f(&want.communities)
        ));
    }
    if want.large != got.large {
        d.push(format!("large {:?} != {:?}", got.large, want.large));
    }
    if !got.other.is_empty() {
        d.push(format!("unexpected {:?}", got.other));
    }
    d.join(", ")
}

fn set_check(
    id: String,
    want: &BTreeSet<Net>,
    got: &BTreeSet<Net>,
    extra_problems: &[String],
) -> Check {
    let missing: Vec<String> = want.difference(got).map(ToString::to_string).collect();
    let extra: Vec<String> = got.difference(want).map(ToString::to_string).collect();
    let mut problems: Vec<String> = missing
        .iter()
        .take(EXAMPLES)
        .map(|p| format!("missing {p}"))
        .chain(extra.iter().take(EXAMPLES).map(|p| format!("extra {p}")))
        .collect();
    problems.extend(extra_problems.iter().cloned());
    let total = missing.len() + extra.len() + extra_problems.len();
    check(
        id,
        &problems,
        total,
        json!({
            "expected": want.len(), "held": got.len(),
            "missing": missing.len(), "extra": extra.len(),
            "missing_examples": missing.iter().take(EXAMPLES).collect::<Vec<_>>(),
            "extra_examples": extra.iter().take(EXAMPLES).collect::<Vec<_>>(),
            "other": extra_problems,
        }),
    )
}

fn attrs_check<'a>(
    id: String,
    want: &BTreeMap<Net, PeerRoute>,
    got: impl Iterator<Item = (Net, &'a PeerRoute)>,
) -> Check {
    let mut problems = Vec::new();
    let mut total = 0;
    let mut compared = 0;
    for (p, r) in got {
        let Some(w) = want.get(&p) else { continue };
        compared += 1;
        if w != r {
            total += 1;
            if problems.len() < EXAMPLES {
                problems.push(format!("{p}: {}", diff_routes(w, r)));
            }
        }
    }
    check(
        id,
        &problems,
        total,
        json!({"compared": compared, "different": total, "examples": problems}),
    )
}

fn percentile(sorted: &[f64], q: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let i = ((q * sorted.len() as f64).ceil() as usize).clamp(1, sorted.len()) - 1;
    Some(sorted[i])
}

/// Judges everything. The order of the result follows [`declared`].
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn judge(inp: &Inputs) -> Vec<Check> {
    let w = wire(inp.capture);
    let mut out = Vec::new();

    // As many sessions as the scenario caused, and the last one still up
    // when the capture stopped: no scenario closes the session it ends in
    // (flap and restart close earlier ones), so a FIN or RST on it is a
    // session lost that nobody asked for. Its routes would be gone from the
    // router without a withdrawal, which an empty expected table (an export
    // policy that rejects everything) would not show.
    let sessions = inp.capture.sessions();
    let last_closed = w.last.and_then(|s| inp.capture.closes.get(&s).copied());
    let mut problems = Vec::new();
    if sessions.len() != inp.expect_sessions {
        problems.push(format!(
            "{} BGP session(s) on the wire, expected {}",
            sessions.len(),
            inp.expect_sessions
        ));
    }
    if let (Some(s), Some(t)) = (w.last, last_closed) {
        problems.push(format!(
            "the last session (stream {s}) closed at {t:.3} (FIN or RST) and none followed"
        ));
    }
    let n = problems.len();
    out.push(check(
        "judge.sessions".into(),
        &problems,
        n,
        json!({"sessions": sessions, "expected": inp.expect_sessions, "last_closed_at": last_closed}),
    ));

    // Link cuts. While the link is cut nothing can cross it, so that time
    // is not the speaker's: each cut is excused from when it was made to
    // when the link carried its first BGP message again, in either
    // direction (TCP resumes at its next retransmission, which can come
    // well after the link is restored). `judge.partition` checks that the
    // cut held (no message was captured inside it) and that it was tested
    // (a request was made inside it).
    let msg_times: Vec<f64> = {
        let mut v: Vec<f64> = inp.capture.msgs.iter().map(|m| m.t).collect();
        v.sort_by(f64::total_cmp);
        v
    };
    let outages: Vec<(f64, f64, f64)> = inp
        .expected
        .outages
        .iter()
        .map(|&(cut, up)| {
            let resumed = msg_times.iter().find(|t| **t >= up).copied().unwrap_or(up);
            (cut, up, resumed)
        })
        .collect();
    if inp.partition {
        let mut problems = Vec::new();
        let mut detail = Vec::new();
        if outages.is_empty() {
            problems.push("the scenario recorded no link cut".to_owned());
        }
        for &(cut, up, resumed) in &outages {
            let inside = msg_times.iter().filter(|t| **t > cut && **t < up).count();
            let requests = inp
                .expected
                .changes
                .values()
                .flatten()
                .filter(|c| c.t > cut && c.t < up)
                .count();
            if up.is_infinite() {
                problems.push(format!("the link cut at {cut:.3} was never restored"));
            }
            if inside > 0 {
                problems.push(format!(
                    "{inside} BGP message(s) crossed the link while it was cut ({cut:.3} to {up:.3})"
                ));
            }
            if requests == 0 {
                problems.push(format!(
                    "no request was made while the link was cut ({cut:.3} to {up:.3}), so the cut shows nothing"
                ));
            }
            detail.push(json!({
                "cut": cut, "restored": up, "resumed": resumed,
                "cut_s": up - cut, "resumed_after_restore_s": resumed - up,
                "messages_inside": inside, "requests_inside": requests,
            }));
        }
        let n = problems.len();
        out.push(check(
            "judge.partition".into(),
            &problems,
            n,
            json!({ "outages": detail }),
        ));
    }
    // Seconds of [a, b] the link was cut, up to when it carried traffic again.
    let excused = |a: f64, b: f64| -> f64 {
        outages
            .iter()
            .map(|&(cut, _, resumed)| (b.min(resumed) - a.max(cut)).max(0.0))
            .sum()
    };

    // The state each session ended with is gone when its connection closes
    // (the first FIN or RST on it); the last session's is the end. Without a
    // close in the capture, the next session's start stands in: later than
    // the real close, so it excuses no more than the close would.
    let stream_end: BTreeMap<u64, f64> = w
        .span
        .iter()
        .filter(|(s, _)| Some(**s) != w.last && sessions.contains(s))
        .map(|(s, (start, end))| {
            let next = w
                .span
                .iter()
                .filter(|(o, (b, _))| sessions.contains(o) && *b > *start)
                .map(|(_, (b, _))| *b)
                .reduce(f64::min);
            let at = inp.capture.closes.get(s).copied().or(next).unwrap_or(*end);
            (*s, at)
        })
        .collect();

    for f in Family::ALL {
        let fam = f.name();
        let end = inp.expected.end(f);
        let accepted: BTreeMap<Net, PeerRoute> = end
            .iter()
            .filter(|(p, _)| !refused(p))
            .map(|(p, r)| (*p, r.clone()))
            .collect();

        // Wire end state: the last session's history folded.
        let mut wire_end: BTreeMap<Net, Arc<PeerRoute>> = BTreeMap::new();
        for (p, evs) in w.events.iter().filter(|(p, _)| p.family() == f) {
            let last = evs
                .iter()
                .rev()
                .find(|(_, s, _)| Some(*s) == w.last)
                .and_then(|(_, _, r)| r.clone());
            if let Some(r) = last {
                wire_end.insert(*p, r);
            }
        }

        match inp.rib.get(&f) {
            Some(rib) => {
                let got: BTreeSet<Net> = rib.routes.keys().copied().collect();
                let want: BTreeSet<Net> = accepted.keys().copied().collect();
                let unselected: Vec<String> = rib
                    .unselected
                    .iter()
                    .take(EXAMPLES)
                    .map(|p| format!("held but not selected from the speaker: {p}"))
                    .collect();
                out.push(set_check(
                    format!("judge.rib.set.{fam}"),
                    &want,
                    &got,
                    &unselected,
                ));
                out.push(attrs_check(
                    format!("judge.rib.attrs.{fam}"),
                    &accepted,
                    rib.routes.iter().map(|(p, r)| (*p, r)),
                ));
            }
            None => {
                for v in ["rib.set", "rib.attrs"] {
                    out.push(check(
                        format!("judge.{v}.{fam}"),
                        &["the router's table was not read".into()],
                        1,
                        Value::Null,
                    ));
                }
            }
        }

        let want: BTreeSet<Net> = end.keys().copied().collect();
        let got: BTreeSet<Net> = wire_end.keys().copied().collect();
        out.push(set_check(format!("judge.wire.set.{fam}"), &want, &got, &[]));
        out.push(attrs_check(
            format!("judge.wire.attrs.{fam}"),
            &end,
            wire_end.iter().map(|(p, r)| (*p, r.as_ref())),
        ));

        // Last request wins: every prefix requested more than once ends,
        // on the wire and in the router, in its last requested state.
        let mut problems = Vec::new();
        let mut total = 0;
        let mut flipped = 0;
        for (p, changes) in inp.expected.changes.iter().filter(|(p, _)| p.family() == f) {
            if changes.len() < 2 {
                continue;
            }
            flipped += 1;
            let last = &changes[changes.len() - 1].state;
            let on_wire = wire_end.get(p).map(AsRef::as_ref);
            let mut bad = Vec::new();
            if !same(last, on_wire) {
                bad.push(format!("wire {}", show(on_wire)));
            }
            if let Some(rib) = inp.rib.get(&f) {
                let want = if refused(p) { &State::Absent } else { last };
                if !same(want, rib.routes.get(p)) {
                    bad.push(format!("router {}", show(rib.routes.get(p))));
                }
            }
            if !bad.is_empty() {
                total += 1;
                if problems.len() < EXAMPLES {
                    problems.push(format!(
                        "{p}: last request {last:?}, but {}",
                        bad.join(", ")
                    ));
                }
            }
        }
        out.push(check(
            format!("judge.last_intent.{fam}"),
            &problems,
            total,
            json!({"prefixes_changed_more_than_once": flipped, "wrong": total, "examples": problems}),
        ));

        // Latency: each request that was not superseded within its limit
        // must be on the wire within that limit. A withdrawal's limit is the
        // tighter one; an announcement's covers MRAI.
        let mut lat = Vec::new();
        let mut wd_max: Option<f64> = None;
        let mut by_reset = 0usize;
        let mut by_reset_examples: Vec<String> = Vec::new();
        let mut late = Vec::new();
        let mut late_total = 0;
        let mut superseded = 0;
        for (p, changes) in inp.expected.changes.iter().filter(|(p, _)| p.family() == f) {
            // The prefix's wire state over time, with the reset at the close
            // of each session but the last (marked: it is not an UPDATE). A
            // reset takes the route from the router, so it can stand in for
            // a withdrawal, but only within the withdrawal limit, during
            // which the speaker may still have been about to send it; one
            // lost before a later reset fails. Each withdrawal a reset stood
            // in for is counted and listed (`withdrawals_delivered_by_reset`),
            // so none is satisfied silently.
            let mut tl: Vec<(f64, Option<&PeerRoute>, bool)> = w
                .events
                .get(p)
                .into_iter()
                .flatten()
                .map(|(t, _, r)| (*t, r.as_deref(), false))
                .collect();
            tl.extend(stream_end.values().map(|t| (*t, None, true)));
            tl.sort_by(|a, b| a.0.total_cmp(&b.0));
            for (k, c) in changes.iter().enumerate() {
                let withdraw = matches!(c.state, State::Absent);
                let limit = if withdraw {
                    inp.withdraw_limit
                } else {
                    inp.latency_limit
                };
                // Replaced within the limit, not counting the time the link
                // was cut (as for delivery, below): then it need not appear.
                if let Some(next) = changes.get(k + 1)
                    && next.t - c.t - excused(c.t, next.t) < limit
                {
                    superseded += 1;
                    continue;
                }
                let before = tl
                    .iter()
                    .rev()
                    .find(|(t, _, _)| *t <= c.t)
                    .and_then(|(_, r, _)| *r);
                let reached = if same(&c.state, before) {
                    Some(0.0)
                } else {
                    tl.iter()
                        .find(|(t, r, _)| *t > c.t && same(&c.state, *r))
                        .map(|(t, _, reset)| {
                            let d = *t - c.t - excused(c.t, *t);
                            if *reset && d <= limit {
                                by_reset += 1;
                                if by_reset_examples.len() < EXAMPLES {
                                    by_reset_examples.push(format!(
                                        "{p} (withdrawal {}): session closed {:.3} s later",
                                        c.seq, d
                                    ));
                                }
                            }
                            d
                        })
                };
                if withdraw && let Some(d) = reached {
                    wd_max = Some(wd_max.map_or(d, |m: f64| m.max(d)));
                }
                match reached {
                    Some(d) if d <= limit => lat.push(d),
                    other => {
                        late_total += 1;
                        if let Some(d) = other {
                            lat.push(d);
                        }
                        if late.len() < EXAMPLES {
                            let what = if withdraw { "withdrawal" } else { "request" };
                            late.push(match other {
                                Some(d) => format!("{p} ({what} {}): {d:.3} s", c.seq),
                                None => format!("{p} ({what} {}): never", c.seq),
                            });
                        }
                    }
                }
            }
        }
        lat.sort_by(f64::total_cmp);
        out.push(check(
            format!("judge.latency.{fam}"),
            &late,
            late_total,
            json!({
                "limit_s": inp.latency_limit,
                "withdraw_limit_s": inp.withdraw_limit,
                "withdraw_max_s": wd_max,
                "withdrawals_delivered_by_reset": by_reset,
                "withdrawals_delivered_by_reset_examples": by_reset_examples,
                "judged": lat.len() + late.iter().filter(|l| l.ends_with("never")).count(),
                "superseded_within_limit": superseded,
                "over_limit_or_never": late_total,
                "p50_s": percentile(&lat, 0.5), "p99_s": percentile(&lat, 0.99),
                "max_s": lat.last(),
                "examples": late,
            }),
        ));

        // Churn: per session, an UPDATE for a prefix must change what the
        // router holds (RFC 4271 §9.2: "A BGP speaker SHOULD NOT advertise a
        // given feasible BGP route from its Adj-RIB-Out if it would produce an
        // UPDATE message containing the same BGP route as was previously
        // advertised"), must move it to a state the controller asked for and
        // has not since replaced with one already delivered (no withdraw and
        // re-announce nobody asked for), and there must not be more changes
        // than requests.
        let mut dups = Vec::new();
        let mut dup_total = 0;
        let mut dup_after_refresh = 0;
        let mut noise = Vec::new();
        let mut noise_total = 0;
        let mut excess = Vec::new();
        let mut excess_total = 0;
        let mut wire_changes = 0usize;
        let none: Vec<Change> = Vec::new();
        for (p, evs) in w.events.iter().filter(|(p, _)| p.family() == f) {
            let changes = inp.expected.changes.get(p).unwrap_or(&none);
            let mut by_stream: BTreeMap<u64, Vec<&WireEvent>> = BTreeMap::new();
            for e in evs {
                by_stream.entry(e.1).or_default().push(e);
            }
            for (s, list) in by_stream {
                let mut cur: Option<&PeerRoute> = None;
                let mut transitions = 0;
                // Refresh answers this prefix has used up in this session.
                let mut answered = 0;
                let refreshes = w.refresh.get(&(s, f)).map_or(&[][..], Vec::as_slice);
                // The oldest request the wire may still move to: it never
                // goes back past one it has delivered. A new session starts
                // from the request in force a limit before it began.
                let start = w.span[&s].0;
                let mut delivered = changes
                    .iter()
                    .rposition(|c| c.t <= start - inp.latency_limit)
                    .unwrap_or(0);
                for (t, _, r) in list {
                    let r = r.as_deref();
                    if r == cur {
                        let allowed = refreshes.iter().filter(|rt| *rt < t).count();
                        if answered < allowed {
                            answered += 1;
                            dup_after_refresh += 1;
                        } else {
                            dup_total += 1;
                            if dups.len() < EXAMPLES {
                                dups.push(format!("{p} at {t:.3}: {}", show(r)));
                            }
                        }
                        continue;
                    }
                    transitions += 1;
                    cur = r;
                    let reached = changes
                        .iter()
                        .enumerate()
                        .skip(delivered)
                        .find(|(_, c)| c.t <= *t && same(&c.state, r))
                        .map(|(j, _)| j);
                    if let Some(j) = reached {
                        delivered = j;
                    } else {
                        noise_total += 1;
                        if noise.len() < EXAMPLES {
                            noise.push(format!("{p} at {t:.3}: {}", show(r)));
                        }
                    }
                }
                wire_changes += transitions;
                let (start, end) = w.span[&s];
                let asked = changes
                    .iter()
                    .filter(|c| c.t >= start && c.t <= end)
                    .count();
                if transitions > asked + 1 {
                    excess_total += 1;
                    if excess.len() < EXAMPLES {
                        excess.push(format!(
                            "{p}: {transitions} changes in session {s} for {asked} request(s)"
                        ));
                    }
                }
            }
        }
        let requests = inp.expected.requests.get(&f).copied().unwrap_or(0);
        let mut problems: Vec<String> = dups.iter().map(|d| format!("duplicate {d}")).collect();
        problems.extend(noise.iter().map(|n| format!("unrequested {n}")));
        problems.extend(excess.iter().map(|e| format!("excess {e}")));
        out.push(check(
            format!("judge.churn.{fam}"),
            &problems,
            dup_total + noise_total + excess_total,
            json!({
                "update_messages_total": inp.capture.updates(),
                "prefix_changes_on_wire": wire_changes,
                "requests": requests,
                "duplicates": dup_total,
                "duplicates_answering_route_refresh": dup_after_refresh,
                "unrequested": noise_total,
                "excess": excess_total,
                "duplicate_examples": dups,
                "unrequested_examples": noise,
                "excess_examples": excess,
            }),
        ));

        if inp.refusal {
            let refd: BTreeMap<Net, PeerRoute> = end
                .iter()
                .filter(|(p, _)| refused(p))
                .map(|(p, r)| (*p, r.clone()))
                .collect();
            let want: BTreeSet<Net> = refd.keys().copied().collect();
            let held = inp.filtered.get(&f).cloned().unwrap_or_default();
            let got: BTreeSet<Net> = held.keys().copied().collect();
            // The router refused exactly the routes in its refused ranges,
            // and received each as it was last asked for.
            let attrs: Vec<String> = held
                .iter()
                .filter_map(|(p, r)| {
                    refd.get(p)
                        .filter(|w| *w != r)
                        .map(|w| format!("{p} as received: {}", diff_routes(w, r)))
                })
                .collect();
            let mut c = set_check(format!("judge.refusal.{fam}"), &want, &got, &attrs);
            if want.is_empty() {
                c.pass = false;
                c.reason =
                    "no route was sent into the refused ranges, so refusal shows nothing".into();
            }
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::float_cmp)]
mod tests {
    use super::super::model::{Attrs, Entry, What, community};
    use super::super::wire::Msg;
    use super::*;

    fn n(s: &str) -> Net {
        Net::parse(s).unwrap()
    }

    struct Case {
        ledger: Vec<Entry>,
        msgs: Vec<Msg>,
        rib: BTreeMap<Family, Rib>,
        closes: BTreeMap<u64, f64>,
        partition: bool,
    }

    impl Case {
        fn new() -> Self {
            let mut c = Case {
                ledger: Vec::new(),
                msgs: Vec::new(),
                rib: BTreeMap::new(),
                closes: BTreeMap::new(),
                partition: false,
            };
            c.msgs.push(Msg {
                t: 0.5,
                stream: 0,
                from_speaker: true,
                kind: Kind::Open,
            });
            for f in Family::ALL {
                c.rib.insert(f, Rib::default());
            }
            c
        }

        fn ask(&mut self, t: f64, what: What) {
            let seq = self.ledger.len() as u64;
            self.ledger.push(Entry {
                seq,
                t,
                phase: String::new(),
                what,
            });
        }

        /// An UPDATE on the wire for `p` with `attrs`, or a withdrawal.
        fn send(&mut self, t: f64, stream: u64, p: &str, attrs: Option<&Attrs>) {
            let p = n(p);
            let kind = match attrs {
                Some(a) => Kind::Update {
                    withdrawn: vec![],
                    announced: vec![(p, Arc::new(super::super::model::peer_route(p.family(), a)))],
                },
                None => Kind::Update {
                    withdrawn: vec![p],
                    announced: vec![],
                },
            };
            self.msgs.push(Msg {
                t,
                stream,
                from_speaker: true,
                kind,
            });
        }

        /// The router holds `p` with `attrs`.
        fn hold(&mut self, p: &str, attrs: &Attrs) {
            let p = n(p);
            self.rib
                .get_mut(&p.family())
                .unwrap()
                .routes
                .insert(p, super::super::model::peer_route(p.family(), attrs));
        }

        fn run(&self, sessions: usize) -> BTreeMap<String, Check> {
            let expected = Expected::fold(&self.ledger);
            let mut msgs = self.msgs.clone();
            msgs.sort_by(|a, b| a.t.total_cmp(&b.t));
            let cap = Capture {
                msgs,
                frames: 0,
                problems: vec![],
                closes: self.closes.clone(),
                ..Capture::default()
            };
            let filtered = BTreeMap::new();
            judge(&Inputs {
                expected: &expected,
                capture: &cap,
                rib: &self.rib,
                filtered: &filtered,
                latency_limit: 10.0,
                withdraw_limit: 5.0,
                expect_sessions: sessions,
                refusal: false,
                partition: self.partition,
            })
            .into_iter()
            .map(|c| (c.id.clone(), c))
            .collect()
        }
    }

    fn failed(r: &BTreeMap<String, Check>) -> Vec<&str> {
        r.values()
            .filter(|c| !c.pass)
            .map(|c| c.id.as_str())
            .collect()
    }

    fn a(c: u16) -> Attrs {
        Attrs {
            communities: vec![community(64496, c)],
            ..Attrs::plain()
        }
    }

    /// Both families announced, one changed, one withdrawn, all delivered.
    fn good() -> Case {
        let mut c = Case::new();
        c.ask(
            1.0,
            What::Announce {
                prefix: n("198.18.0.1/32"),
                attrs: a(1),
            },
        );
        c.ask(
            1.0,
            What::Announce {
                prefix: n("2001:db8:1::/48"),
                attrs: a(1),
            },
        );
        c.ask(
            1.0,
            What::Announce {
                prefix: n("198.18.0.2/32"),
                attrs: a(1),
            },
        );
        c.send(1.1, 0, "198.18.0.1/32", Some(&a(1)));
        c.send(1.1, 0, "198.18.0.2/32", Some(&a(1)));
        c.send(1.2, 0, "2001:db8:1::/48", Some(&a(1)));
        c.ask(
            20.0,
            What::Announce {
                prefix: n("2001:db8:1::/48"),
                attrs: a(2),
            },
        );
        c.ask(
            20.0,
            What::Withdraw {
                prefix: n("198.18.0.2/32"),
            },
        );
        c.send(20.1, 0, "2001:db8:1::/48", Some(&a(2)));
        c.send(20.1, 0, "198.18.0.2/32", None);
        c.hold("198.18.0.1/32", &a(1));
        c.hold("2001:db8:1::/48", &a(2));
        c
    }

    #[test]
    fn a_correct_run_passes_every_verdict() {
        let r = good().run(1);
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        assert_eq!(r.len(), declared(false, false).len());
    }

    #[test]
    fn a_missing_route_fails_the_set_verdicts_of_its_family_only() {
        let mut c = good();
        c.rib.get_mut(&Family::Ipv6).unwrap().routes.clear();
        c.msgs.retain(|m| !matches!(&m.kind, Kind::Update { announced, .. } if announced.iter().any(|(p, _)| p.family() == Family::Ipv6)));
        let r = c.run(1);
        let f = failed(&r);
        assert!(f.contains(&"judge.rib.set.ipv6"), "{f:?}");
        assert!(f.contains(&"judge.wire.set.ipv6"), "{f:?}");
        assert!(f.contains(&"judge.latency.ipv6"), "{f:?}");
        assert!(f.iter().all(|id| id.ends_with("ipv6")), "{f:?}");
    }

    #[test]
    fn a_missing_route_offset_by_an_extra_one_fails() {
        let mut c = good();
        let v4 = c.rib.get_mut(&Family::Ipv4).unwrap();
        v4.routes.clear();
        v4.routes.insert(
            n("198.18.0.9/32"),
            super::super::model::peer_route(Family::Ipv4, &a(1)),
        );
        let r = c.run(1);
        assert!(!r["judge.rib.set.ipv4"].pass);
        assert_eq!(r["judge.rib.set.ipv4"].detail["missing"], 1);
        assert_eq!(r["judge.rib.set.ipv4"].detail["extra"], 1);
    }

    #[test]
    fn a_wrong_community_fails_the_attribute_verdicts() {
        let mut c = good();
        c.hold("198.18.0.1/32", &a(9));
        let r = c.run(1);
        assert_eq!(failed(&r), vec!["judge.rib.attrs.ipv4"]);
        let mut c = good();
        c.send(20.2, 0, "198.18.0.1/32", Some(&a(9)));
        let r = c.run(1);
        let f = failed(&r);
        assert!(f.contains(&"judge.wire.attrs.ipv4"), "{f:?}");
        assert!(f.contains(&"judge.churn.ipv4"), "unrequested: {f:?}");
    }

    #[test]
    fn local_pref_on_the_wire_to_an_ebgp_peer_fails() {
        let mut c = good();
        let mut r = super::super::model::peer_route(Family::Ipv4, &a(1));
        r.local_pref = Some(100);
        c.msgs.push(Msg {
            t: 1.15,
            stream: 0,
            from_speaker: true,
            kind: Kind::Update {
                withdrawn: vec![],
                announced: vec![(n("198.18.0.1/32"), Arc::new(r))],
            },
        });
        let f = c.run(1);
        assert!(!f["judge.wire.attrs.ipv4"].pass);
    }

    #[test]
    fn a_stale_route_after_a_flip_fails_last_intent() {
        let mut c = good();
        // The IPv6 route's change never went out; the router kept the first.
        c.msgs.retain(|m| {
            m.t != 20.1
                || !matches!(&m.kind, Kind::Update { announced, .. } if !announced.is_empty())
        });
        c.hold("2001:db8:1::/48", &a(1));
        let r = c.run(1);
        let f = failed(&r);
        assert!(f.contains(&"judge.last_intent.ipv6"), "{f:?}");
        assert!(f.contains(&"judge.latency.ipv6"), "{f:?}");
    }

    #[test]
    fn a_late_update_fails_latency_and_a_superseded_request_need_not_appear() {
        let mut c = good();
        for m in &mut c.msgs {
            if m.t == 20.1 {
                m.t = 31.0; // 11 s after the request, over the 10 s limit
            }
        }
        let r = c.run(1);
        assert_eq!(failed(&r), vec!["judge.latency.ipv4", "judge.latency.ipv6"]);
        // A request replaced 1 s later need never be sent.
        let mut c = good();
        c.ask(
            40.0,
            What::Announce {
                prefix: n("198.18.0.1/32"),
                attrs: a(5),
            },
        );
        c.ask(
            41.0,
            What::Announce {
                prefix: n("198.18.0.1/32"),
                attrs: a(1),
            },
        );
        let r = c.run(1);
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        assert_eq!(r["judge.latency.ipv4"].detail["superseded_within_limit"], 1);
    }

    #[test]
    fn a_duplicate_update_fails_churn() {
        let mut c = good();
        c.send(5.0, 0, "198.18.0.1/32", Some(&a(1)));
        let r = c.run(1);
        assert_eq!(failed(&r), vec!["judge.churn.ipv4"]);
        assert_eq!(r["judge.churn.ipv4"].detail["duplicates"], 1);
        // The same after a ROUTE-REFRESH from the router is its answer:
        // once per prefix per refresh, and only in the refreshed family.
        let refreshed = |fam| {
            let mut c = good();
            c.msgs.push(Msg {
                t: 4.0,
                stream: 0,
                from_speaker: false,
                kind: Kind::RouteRefresh(Some(fam)),
            });
            c.send(5.0, 0, "198.18.0.1/32", Some(&a(1)));
            c
        };
        let r = refreshed(Family::Ipv4).run(1);
        assert_eq!(failed(&r), Vec::<&str>::new());
        assert_eq!(
            r["judge.churn.ipv4"].detail["duplicates_answering_route_refresh"],
            1
        );
        // A second copy after the answer is a duplicate again.
        let mut c = refreshed(Family::Ipv4);
        c.send(6.0, 0, "198.18.0.1/32", Some(&a(1)));
        let r = c.run(1);
        assert_eq!(failed(&r), vec!["judge.churn.ipv4"]);
        assert_eq!(r["judge.churn.ipv4"].detail["duplicates"], 1);
        // Two refreshes answer twice.
        let mut c = refreshed(Family::Ipv4);
        c.msgs.push(Msg {
            t: 5.5,
            stream: 0,
            from_speaker: false,
            kind: Kind::RouteRefresh(Some(Family::Ipv4)),
        });
        c.send(6.0, 0, "198.18.0.1/32", Some(&a(1)));
        assert_eq!(failed(&c.run(1)), Vec::<&str>::new());
        // A refresh of the other family answers nothing here.
        let r = refreshed(Family::Ipv6).run(1);
        assert_eq!(failed(&r), vec!["judge.churn.ipv4"]);
    }

    #[test]
    fn a_withdraw_and_reannounce_nobody_asked_for_fails_churn() {
        let mut c = good();
        c.send(5.0, 0, "2001:db8:1::/48", None);
        c.send(5.1, 0, "2001:db8:1::/48", Some(&a(1)));
        let r = c.run(1);
        assert_eq!(failed(&r), vec!["judge.churn.ipv6"]);
        assert_eq!(r["judge.churn.ipv6"].detail["unrequested"], 1);
    }

    #[test]
    fn going_back_to_a_replaced_state_fails_churn() {
        // Asked a(1) then a(2); the wire sends a(1), a(2), a(1), a(2).
        let mut c = good();
        c.send(21.0, 0, "2001:db8:1::/48", Some(&a(1)));
        c.send(21.5, 0, "2001:db8:1::/48", Some(&a(2)));
        let r = c.run(1);
        assert_eq!(failed(&r), vec!["judge.churn.ipv6"]);
        assert_eq!(r["judge.churn.ipv6"].detail["unrequested"], 1);
    }

    #[test]
    fn a_session_reset_needs_declaring_and_the_resync_is_not_churn() {
        let mut c = good();
        c.msgs.push(Msg {
            t: 30.0,
            stream: 1,
            from_speaker: true,
            kind: Kind::Open,
        });
        c.send(30.1, 1, "198.18.0.1/32", Some(&a(1)));
        c.send(30.1, 1, "2001:db8:1::/48", Some(&a(2)));
        assert_eq!(failed(&c.run(1)), vec!["judge.sessions"]);
        assert_eq!(failed(&c.run(2)), Vec::<&str>::new(), "{:#?}", c.run(2));
        // A new session that forgets a route: the wire end state shows it.
        let mut c = good();
        c.msgs.push(Msg {
            t: 30.0,
            stream: 1,
            from_speaker: true,
            kind: Kind::Open,
        });
        c.send(30.1, 1, "198.18.0.1/32", Some(&a(1)));
        let f = c.run(2);
        assert!(!f["judge.wire.set.ipv6"].pass);
    }

    /// A withdrawal the speaker never sends, then a session reset: the new
    /// session leaves the prefix out, so the router and the wire end right,
    /// and only the latency verdict can tell. The reset stands in for the
    /// withdrawal only when it came within the withdrawal limit (5 s here).
    #[test]
    fn a_withdrawal_lost_before_a_reset_fails_latency() {
        let case = |close: Option<f64>, sent: bool| {
            let mut c = good();
            c.ask(
                30.0,
                What::Withdraw {
                    prefix: n("198.18.0.1/32"),
                },
            );
            if sent {
                c.send(30.1, 0, "198.18.0.1/32", None);
            }
            if let Some(t) = close {
                c.closes.insert(0, t);
            }
            c.msgs.push(Msg {
                t: 41.0,
                stream: 1,
                from_speaker: true,
                kind: Kind::Open,
            });
            c.send(41.1, 1, "2001:db8:1::/48", Some(&a(2)));
            c.rib.get_mut(&Family::Ipv4).unwrap().routes.clear();
            c.run(2)
        };
        // Closed 10 s after the request, no withdrawal sent: lost.
        let r = case(Some(40.0), false);
        assert_eq!(failed(&r), vec!["judge.latency.ipv4"], "{r:#?}");
        // No close in the capture: the next session's start (41 s) stands in.
        assert_eq!(failed(&case(None, false)), vec!["judge.latency.ipv4"]);
        // Closed 2 s after the request: the speaker was within its limit,
        // and the reset is counted as what delivered it.
        let r = case(Some(32.0), false);
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        assert_eq!(
            r["judge.latency.ipv4"].detail["withdrawals_delivered_by_reset"],
            1
        );
        // Sent before the reset: delivered by the UPDATE.
        let r = case(Some(40.0), true);
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        assert_eq!(
            r["judge.latency.ipv4"].detail["withdrawals_delivered_by_reset"],
            0
        );
    }

    /// Everything withdrawn (as an export policy that rejects would), then
    /// the session lost: every end state is empty either way, so only the
    /// close on the last session shows it.
    #[test]
    fn a_session_lost_after_the_table_empties_fails_sessions() {
        let emptied = |close: Option<f64>| {
            let mut c = good();
            c.ask(30.0, What::ExportPolicy { accept: false });
            c.send(30.1, 0, "198.18.0.1/32", None);
            c.send(30.1, 0, "2001:db8:1::/48", None);
            for f in Family::ALL {
                c.rib.get_mut(&f).unwrap().routes.clear();
            }
            if let Some(t) = close {
                c.closes.insert(0, t);
            }
            c.run(1)
        };
        let r = emptied(None);
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        let r = emptied(Some(35.0));
        assert_eq!(failed(&r), vec!["judge.sessions"], "{r:#?}");
        assert_eq!(r["judge.sessions"].detail["last_closed_at"], 35.0);
    }

    #[test]
    fn an_export_policy_that_rejects_expects_nothing_held() {
        let mut c = good();
        c.ask(40.0, What::ExportPolicy { accept: false });
        let r = c.run(1);
        let f = failed(&r);
        assert!(
            f.contains(&"judge.rib.set.ipv4") && f.contains(&"judge.rib.set.ipv6"),
            "{f:?}"
        );
        assert!(
            f.contains(&"judge.latency.ipv4"),
            "nothing was withdrawn: {f:?}"
        );
        c.send(40.5, 0, "198.18.0.1/32", None);
        c.send(40.5, 0, "2001:db8:1::/48", None);
        c.rib.values_mut().for_each(|r| r.routes.clear());
        assert_eq!(failed(&c.run(1)), Vec::<&str>::new());
    }

    #[test]
    fn an_empty_family_passes_on_empty_views() {
        let mut c = Case::new();
        c.ask(
            1.0,
            What::Announce {
                prefix: n("2001:db8:1::/48"),
                attrs: a(1),
            },
        );
        c.send(1.1, 0, "2001:db8:1::/48", Some(&a(1)));
        c.hold("2001:db8:1::/48", &a(1));
        assert_eq!(failed(&c.run(1)), Vec::<&str>::new());
        // ...and fails if the empty family gets a route.
        c.hold("198.18.0.1/32", &a(1));
        assert_eq!(failed(&c.run(1)), vec!["judge.rib.set.ipv4"]);
    }

    #[test]
    fn a_table_that_was_not_read_fails_rather_than_passes() {
        let mut c = good();
        c.rib.remove(&Family::Ipv6);
        let f = c.run(1);
        assert!(!f["judge.rib.set.ipv6"].pass && !f["judge.rib.attrs.ipv6"].pass);
    }

    /// A keepalive at `t` on stream 0, from the router.
    fn keepalive(c: &mut Case, t: f64) {
        c.msgs.push(Msg {
            t,
            stream: 0,
            from_speaker: false,
            kind: Kind::Keepalive,
        });
    }

    /// `good()`, then the link cut from 30 s to 50 s, a withdrawal asked for
    /// at 31 s, and the first message after the restore at 58 s (TCP's next
    /// retransmission), carrying the withdrawal.
    fn partitioned(record_cut: bool, delivered: f64) -> Case {
        let mut c = good();
        c.partition = true;
        if record_cut {
            c.ask(30.0, What::Link { up: false });
        }
        c.ask(
            31.0,
            What::Withdraw {
                prefix: n("198.18.0.1/32"),
            },
        );
        if record_cut {
            c.ask(50.0, What::Link { up: true });
        }
        c.send(delivered, 0, "198.18.0.1/32", None);
        c.rib.get_mut(&Family::Ipv4).unwrap().routes.clear();
        c
    }

    /// While the link is cut nothing crosses it: the time from the cut to
    /// the first message after the restore is not the speaker's. The same
    /// delivery without the cut recorded is 27 s for a 5 s limit.
    #[test]
    fn a_request_made_while_the_link_is_cut_is_timed_from_when_it_carries_traffic_again() {
        let r = partitioned(true, 58.0).run(1);
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        // Delivered 6 s after another message had already crossed the
        // restored link: the speaker held it, over the 5 s limit.
        let mut c = partitioned(true, 64.0);
        keepalive(&mut c, 58.0);
        let r = c.run(1);
        assert_eq!(failed(&r), vec!["judge.latency.ipv4"], "{r:#?}");
        // Control: no cut recorded, so nothing is excused.
        let r = partitioned(false, 58.0).run(1);
        assert_eq!(
            failed(&r),
            vec!["judge.latency.ipv4", "judge.partition"],
            "{r:#?}"
        );
    }

    /// The cut's time does not count toward supersession either: a state
    /// asked for inside the cut and replaced, still inside it, needs never
    /// reach the wire, however long the cut (Codex review of #603). The
    /// same state asked for before the cut, when it could have been sent,
    /// and never sent fails.
    #[test]
    fn a_state_replaced_while_the_link_is_cut_need_not_be_sent() {
        let case = |asked: f64| {
            let mut c = good();
            c.partition = true;
            c.ask(30.0, What::Link { up: false });
            c.ask(
                asked,
                What::Announce {
                    prefix: n("198.18.0.1/32"),
                    attrs: a(3),
                },
            );
            c.ask(
                45.0,
                What::Withdraw {
                    prefix: n("198.18.0.1/32"),
                },
            );
            c.ask(50.0, What::Link { up: true });
            c.send(58.0, 0, "198.18.0.1/32", None);
            c.rib.get_mut(&Family::Ipv4).unwrap().routes.clear();
            c
        };
        // Asked at 31, replaced at 45: 14 s of wall time, all of it cut.
        let r = case(31.0).run(1);
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        // Negative control: asked at 18, 12 s before the cut, so 12 s of
        // the 27 s were the speaker's, over the 10 s limit, and never sent.
        let r = case(18.0).run(1);
        assert_eq!(failed(&r), vec!["judge.latency.ipv4"], "{r:#?}");
        assert!(r["judge.latency.ipv4"].reason.contains("never"), "{r:#?}");
    }

    #[test]
    fn a_cut_that_let_a_message_through_or_carried_no_request_fails_partition() {
        // A keepalive captured inside the cut: the link was not cut.
        let mut c = partitioned(true, 58.0);
        keepalive(&mut c, 40.0);
        let r = c.run(1);
        assert!(!r["judge.partition"].pass, "{r:#?}");
        assert!(r["judge.partition"].reason.contains("crossed the link"));
        // Nothing asked for while it was cut: the cut tested nothing.
        let mut c = good();
        c.partition = true;
        c.ask(30.0, What::Link { up: false });
        c.ask(50.0, What::Link { up: true });
        let r = c.run(1);
        assert_eq!(failed(&r), vec!["judge.partition"], "{r:#?}");
        // Never restored.
        let mut c = good();
        c.partition = true;
        c.ask(30.0, What::Link { up: false });
        c.ask(
            31.0,
            What::Announce {
                prefix: n("198.18.0.9/32"),
                attrs: a(1),
            },
        );
        let r = c.run(1);
        assert!(
            r["judge.partition"].reason.contains("never restored"),
            "{r:#?}"
        );
    }
}
