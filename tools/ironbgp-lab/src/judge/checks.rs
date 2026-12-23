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
use super::wire::{Capture, GrCap, Kind};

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
    /// Whether the scenario ends sessions on purpose
    /// (`Scenario::ends_sessions`): only then may a session's end stand in
    /// for a withdrawal (`judge.latency.session_end`).
    pub ends_sessions: bool,
    /// Graceful Restart on, with the pilot's settings: the `judge.gr.*`
    /// verdicts, and what a session's end does at the router.
    pub gr: Option<Gr<'a>>,
}

/// How the scenario ends sessions, which decides whether the router keeps
/// the speaker's routes when one ends (RFC 4724 §4.2, RFC 8538 §4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Reset {
    /// No session ends.
    None,
    /// The speaker's process stops (SIGTERM with `shutdown_mode = "retain"`,
    /// SIGKILL) and starts again: the connection closes without a
    /// NOTIFICATION, or, to a peer that exchanged the "N" bit, with a Cease
    /// that is not a Hard Reset. RFC 4724 §4.2: the Receiving Speaker "MUST
    /// retain the routes received from the peer ... and MUST mark them as
    /// stale"; RFC 8538 §4 makes the router follow the same rules after a
    /// NOTIFICATION other than a Hard Reset once "N" was exchanged.
    SpeakerRestart,
    /// The speaker's process stops with SIGTERM under `shutdown_mode =
    /// "withdraw"` (ADR-026): a Hard Reset carrying a Cease to a peer that
    /// exchanged the "N" bit, a Cease otherwise. RFC 8538 §3.2: "Whenever a
    /// BGP speaker receives a Hard Reset, the speaker MUST terminate the BGP
    /// session following the standard procedures in \[RFC4271\]"; without
    /// "N", RFC 4724 §4: "the normal BGP procedures MUST be followed when
    /// the TCP session terminates due to the sending or receiving of a BGP
    /// NOTIFICATION message". Either way the router removes the routes.
    SpeakerWithdraw,
    /// Both hold timers expire (a partition longer than the hold time).
    /// RFC 8538 §4: "When a BGP speaker resets its session due to a
    /// HOLDTIME expiry, it should generate the relevant BGP NOTIFICATION
    /// message ... but subsequently MUST follow the rules for the Receiving
    /// Speaker", for a speaker of RFC 8538, that is, when the "N" bit was
    /// exchanged. Without it, RFC 4724 §4: "the normal BGP procedures MUST
    /// be followed when the TCP session terminates due to the sending or
    /// receiving of a BGP NOTIFICATION message": the router removes them.
    HoldExpiry,
    /// The router's BGP process restarts: it is the Restarting Speaker and
    /// keeps no Adj-RIB-In, so the session's end takes the routes.
    RouterRestart,
}

/// The first OPEN of each side of each connection: `(stream, from the
/// speaker)` to its time and Graceful Restart capability.
#[must_use]
pub fn first_opens(cap: &Capture) -> BTreeMap<(u64, bool), (f64, Option<GrCap>)> {
    let mut opens = BTreeMap::new();
    for m in &cap.msgs {
        if let Kind::Open(g) = &m.kind {
            opens
                .entry((m.stream, m.from_speaker))
                .or_insert((m.t, g.clone()));
        }
    }
    opens
}

/// What the Graceful Restart verdicts are judged from.
pub struct Gr<'a> {
    /// The Restart Time the speaker is configured to advertise.
    pub restart_time: u64,
    /// When each speaker process started (host time), in order.
    pub starts: &'a [f64],
    /// Each `CompleteReplay` that answered: when, and its outcome.
    pub replays: &'a [(f64, String)],
    pub reset: Reset,
    /// Whether the speaker's configuration allows the Forwarding State bit
    /// on a process's first session (`forwarding_state_after_crash =
    /// "replay"`, ADR-073's amendment). Without it RFC 4724 §4.1 applies
    /// alone: "Unless allowed via configuration, the "Forwarding State" bit
    /// ... can be set only if the forwarding state has indeed been
    /// preserved", which an originate-only speaker with no route store
    /// never shows (ADR-027 and ADR-073 are both opt-in). The scenario's
    /// configuration decides it, never a mutant's.
    pub replay_f: bool,
    /// The router's table read while the session was down, with the time
    /// of the read: what it retained.
    pub outage_reads: &'a [(f64, BTreeMap<Family, Rib>)],
    /// The controller reconciles after an outage (`outage-reconcile`): once
    /// the new session is up it asks again for the removals it decided
    /// while the session was down, and `judge.gr.reconciled.<f>` is judged.
    pub reconcile: bool,
    /// The speaker's `replay_timeout`, in seconds: how long each new process
    /// holds its sessions for the controller's replay.
    pub replay_timeout: u64,
    /// `judge.gr.replay_margin` is judged: every scenario but `slow-replay`,
    /// whose replay is meant to outlast the hold.
    pub replay_margin: bool,
}

/// Whether both OPENs of `stream` carried the "N" bit (RFC 8538 §2).
pub(crate) fn n_exchanged(
    opens: &BTreeMap<(u64, bool), (f64, Option<GrCap>)>,
    stream: u64,
) -> bool {
    [true, false].iter().all(|side| {
        opens
            .get(&(stream, *side))
            .and_then(|(_, g)| g.as_ref())
            .is_some_and(|g| g.notification)
    })
}

/// Whether the router keeps the speaker's routes, stale, when `stream`
/// ends (`Reset`).
pub(crate) fn retains(
    gr: Option<&Gr>,
    opens: &BTreeMap<(u64, bool), (f64, Option<GrCap>)>,
    stream: u64,
) -> bool {
    match gr.map(|g| g.reset) {
        None | Some(Reset::None | Reset::RouterRestart | Reset::SpeakerWithdraw) => false,
        Some(Reset::SpeakerRestart) => true,
        Some(Reset::HoldExpiry) => n_exchanged(opens, stream),
    }
}

/// The names of the verdicts a run declares, for `families`.
#[must_use]
pub fn declared(refusal: bool, partition: bool, gr: Option<GrDeclared>) -> Vec<String> {
    let mut v = vec!["judge.sessions".to_owned(), "judge.timers".to_owned()];
    if partition {
        v.push("judge.partition".to_owned());
    }
    if let Some(g) = gr {
        v.push("judge.gr.open".to_owned());
        for f in Family::ALL {
            v.push(format!("judge.gr.eor.{}", f.name()));
            if g.outage_reads {
                v.push(format!("judge.gr.retained.{}", f.name()));
            }
            if g.reconcile {
                v.push(format!("judge.gr.reconciled.{}", f.name()));
            }
        }
        if g.replay_margin {
            v.push("judge.gr.replay_margin".to_owned());
        }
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

/// Which Graceful Restart verdicts a run declares: `judge.gr.retained.*`
/// only where the router's table is read during an outage.
#[derive(Debug, Clone, Copy)]
pub struct GrDeclared {
    pub outage_reads: bool,
    /// `judge.gr.reconciled.*`: the `outage-reconcile` scenario.
    pub reconcile: bool,
    /// `judge.gr.replay_margin`: every scenario but `slow-replay`.
    pub replay_margin: bool,
}

/// Verdicts judged per family.
///
/// Latency comes in two classes (#606), never mixed: `latency.wire`, a
/// request the speaker carried out with an UPDATE captured on the wire, and
/// `latency.session_end`, a withdrawal satisfied only because the session
/// ended (the router drops the routes with it), which proves the route left
/// the router, not that ironbgpd sent anything.
pub const VERDICTS: [&str; 8] = [
    "rib.set",
    "rib.attrs",
    "wire.set",
    "wire.attrs",
    "last_intent",
    "latency.wire",
    "latency.session_end",
    "churn",
];

/// Seconds of `[a, b]` that lie in at least one of `intervals`, which may
/// overlap: time in two of them is counted once.
fn seconds_within(intervals: &[(f64, f64)], a: f64, b: f64) -> f64 {
    let mut clipped: Vec<(f64, f64)> = intervals
        .iter()
        .map(|&(from, to)| (from.max(a), to.min(b)))
        .filter(|(from, to)| from < to)
        .collect();
    clipped.sort_by(|x, y| x.0.total_cmp(&y.0));
    let (mut total, mut counted_to) = (0.0, a);
    for (from, to) in clipped {
        total += (to - from.max(counted_to)).max(0.0);
        counted_to = counted_to.max(to);
    }
    total
}

/// Seconds a BGP message may take to cross the lab's link between the
/// speaker and the capture's tap on the router's side, either way. The
/// capture dates what the router received, not what the speaker heard or
/// sent, so `judge.timers` allows one crossing each way when it places the
/// speaker's own Hold Timer. A veth or a container bridge crosses in well
/// under a millisecond; a cut link is excused separately. A larger value only
/// makes that check later, never pass a message sent after the expiry by
/// more than this.
const CROSSING_S: f64 = 0.5;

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

/// One prefix's wire history: `(time, stream, route or withdrawn, index of
/// the message in the capture)`. The index orders messages of one frame,
/// which share a time.
type WireEvent = (f64, u64, Option<Arc<PeerRoute>>, usize);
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
    /// The speaker's first End-of-RIB of each stream and family: its time
    /// and its index in the capture.
    eor: BTreeMap<(u64, Family), (f64, usize)>,
}

fn wire(cap: &Capture) -> Wire {
    let mut w = Wire {
        events: BTreeMap::new(),
        span: BTreeMap::new(),
        last: None,
        refresh: BTreeMap::new(),
        eor: BTreeMap::new(),
    };
    let mut first_update: BTreeMap<u64, f64> = BTreeMap::new();
    for (i, m) in cap.msgs.iter().enumerate() {
        let s = w.span.entry(m.stream).or_insert((m.t, m.t));
        s.0 = s.0.min(m.t);
        s.1 = s.1.max(m.t);
        if m.from_speaker && matches!(m.kind, Kind::Update { .. } | Kind::EndOfRib(_)) {
            first_update.entry(m.stream).or_insert(m.t);
        }
        match &m.kind {
            Kind::RouteRefresh(Some(f)) if !m.from_speaker => {
                w.refresh.entry((m.stream, *f)).or_default().push(m.t);
            }
            Kind::EndOfRib(f) if m.from_speaker => {
                w.eor.entry((m.stream, *f)).or_insert((m.t, i));
            }
            // RFC 4271 §9 (and RFC 7606 §5.3): a prefix both withdrawn and
            // announced in one UPDATE ends announced, so withdrawals first.
            Kind::Update {
                withdrawn,
                announced,
            } if m.from_speaker => {
                for p in withdrawn {
                    w.events
                        .entry(*p)
                        .or_default()
                        .push((m.t, m.stream, None, i));
                }
                for (p, r) in announced {
                    w.events
                        .entry(*p)
                        .or_default()
                        .push((m.t, m.stream, Some(r.clone()), i));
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

/// `q` of `sorted` by nearest rank; none of none.
pub(crate) fn percentile(sorted: &[f64], q: f64) -> Option<f64> {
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
    // The first OPEN of each side of each connection ([`first_opens`], the
    // one implementation the host-loss timeline uses too), and every
    // End-of-RIB the speaker sent: `(time, stream, family)`.
    let opens = first_opens(inp.capture);
    let eors: Vec<(f64, u64, Family)> = inp
        .capture
        .msgs
        .iter()
        .filter_map(|m| match m.kind {
            Kind::EndOfRib(f) if m.from_speaker => Some((m.t, m.stream, f)),
            _ => None,
        })
        .collect();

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
    // A last session the router must have dropped although the capture
    // shows no close (a cut link can keep the FIN or RST out of it): the
    // speaker silent at the router for the negotiated Hold Time or longer
    // (RFC 4271 §6.5, §8 Event 10: the router "drops the TCP connection").
    // A cut does not excuse it: the router's Hold Timer runs through one.
    // An inference about the router's side, in the failing direction only.
    let capture_end = inp.capture.msgs.iter().map(|m| m.t).reduce(f64::max);
    let mut last_silence = None;
    if let (Some(s), Some(end), Some(h)) = (w.last, capture_end, hold_of(inp.capture, w.last)) {
        let mut heard: Vec<f64> = inp
            .capture
            .msgs
            .iter()
            .filter(|m| m.stream == s && m.from_speaker)
            .map(|m| m.t)
            .collect();
        heard.push(end);
        if let Some((a, b)) = heard
            .windows(2)
            .map(|p| (p[0], p[1]))
            .max_by(|x, y| (x.1 - x.0).total_cmp(&(y.1 - y.0)))
        {
            last_silence = Some(b - a);
            if b - a >= h {
                problems.push(format!(
                    "the last session (stream {s}) heard nothing from the speaker from {a:.3} to {b:.3}, as long as its Hold Time or longer ({h} s): the router dropped it (RFC 4271 §6.5), though no close was captured"
                ));
            }
        }
    }
    let n = problems.len();
    out.push(check(
        "judge.sessions".into(),
        &problems,
        n,
        json!({
            "sessions": sessions, "expected": inp.expect_sessions,
            "last_closed_at": last_closed,
            "last_session_longest_silence_s": last_silence,
        }),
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
    // Seconds of [a, b] the link was cut, up to when it carried traffic
    // again. Nothing else excuses the speaker's silence: it owes KEEPALIVEs
    // whether or not the controller has replayed.
    let cuts: Vec<(f64, f64)> = outages
        .iter()
        .map(|&(cut, _, resumed)| (cut, resumed))
        .collect();
    let cut_off = |a: f64, b: f64| seconds_within(&cuts, a, b);
    // The same, and the time the lab held the controller's replay to read the
    // router (`What::Paused`). A read made while the link is cut lies inside
    // the cut, and is counted once.
    let waits: Vec<(f64, f64)> = cuts.iter().chain(&inp.expected.pauses).copied().collect();
    let excused = |a: f64, b: f64| seconds_within(&waits, a, b);

    // The speaker's own timers, as far as a capture on the router's side of
    // the link can show them (#606). Per session, with its negotiated Hold
    // Time:
    //
    // - KeepaliveTimer: the speaker never left the router without a message
    //   for the Hold Time or longer, outside link cuts (RFC 4271 §4.4:
    //   KEEPALIVEs are exchanged "often enough not to cause the Hold Timer
    //   to expire", and "a reasonable maximum ... would be one third of the
    //   Hold Time interval"). Measured to the session's last captured
    //   message.
    // - Hold Timer: where the router sent nothing for the Hold
    //   Time on a working link, the speaker's Hold Timer expired (§6.5: "the
    //   NOTIFICATION message with the Hold Timer Expired Error Code is sent
    //   and the BGP connection is closed"; §8 Event 10), so
    //   nothing but a NOTIFICATION may follow from it, a crossing each way
    //   (`CROSSING_S`) after the expiry. An expiry inside a link cut cannot
    //   be judged: what crosses after the restore may be retransmitted, and
    //   the capture cannot tell when it was sent. Such expiries, and runs in
    //   which the router was never silent that long, leave the speaker's
    //   Hold Timer unproven, and the detail says so.
    {
        let mut problems = Vec::new();
        let mut unproven = Vec::new();
        let mut exercised = 0usize;
        let mut judged_sessions = 0usize;
        let mut longest_keepalive_gap: Option<f64> = None;
        for s in &sessions {
            let Some(h) = hold_of(inp.capture, Some(*s)) else {
                continue;
            };
            judged_sessions += 1;
            let on: Vec<&super::wire::Msg> =
                inp.capture.msgs.iter().filter(|m| m.stream == *s).collect();
            let Some(stream_end) = on.iter().map(|m| m.t).reduce(f64::max) else {
                continue;
            };
            let mut spoke: Vec<f64> = on.iter().filter(|m| m.from_speaker).map(|m| m.t).collect();
            spoke.push(stream_end);
            for p in spoke.windows(2) {
                let gap = p[1] - p[0] - cut_off(p[0], p[1]);
                longest_keepalive_gap =
                    Some(longest_keepalive_gap.map_or(gap, |g: f64| g.max(gap)));
                if gap >= h {
                    problems.push(format!(
                        "session {s}: the speaker sent nothing from {:.3} to {:.3} ({gap:.3} s outside link cuts), as long as its Hold Time or longer ({h} s)",
                        p[0], p[1]
                    ));
                }
            }
            let mut heard: Vec<f64> = on.iter().filter(|m| !m.from_speaker).map(|m| m.t).collect();
            heard.push(stream_end);
            for p in heard.windows(2) {
                if p[1] - p[0] < h {
                    continue;
                }
                let expiry = p[0] + h;
                if cut_off(p[0], p[1]) > 0.0 {
                    unproven.push(format!(
                        "session {s}: the router silent from {:.3} to {:.3} across a link cut",
                        p[0], p[1]
                    ));
                    continue;
                }
                exercised += 1;
                if let Some(m) = on.iter().find(|m| {
                    m.from_speaker
                        && m.t > expiry + 2.0 * CROSSING_S
                        && m.t <= p[1]
                        && !matches!(m.kind, Kind::Notification)
                }) {
                    problems.push(format!(
                        "session {s}: the router sent nothing from {:.3}, so the speaker's Hold Time ({h} s) ran out by {expiry:.3}, but it still sent {} at {:.3} (RFC 4271 §6.5)",
                        p[0], kind_name(&m.kind), m.t
                    ));
                }
            }
        }
        let n = problems.len();
        out.push(check(
            "judge.timers".into(),
            &problems,
            n,
            json!({
                "sessions_with_hold_time": judged_sessions,
                "longest_speaker_silence_outside_cuts_s": longest_keepalive_gap,
                "speaker_hold_expiries_judged": exercised,
                "speaker_hold_timer": if exercised == 0 {
                    "unproven: the router was never silent for a Hold Time on a working link, so this run does not show the speaker's own Hold Timer expiring"
                } else {
                    "judged where the router was silent for a Hold Time on a working link"
                },
                "speaker_hold_expiries_unjudged": unproven,
            }),
        ));
    }

    let ends = session_ends(inp.capture, &w, &sessions);
    let ends_detail: Vec<Value> = ends
        .iter()
        .map(|(s, e)| {
            json!({
                "stream": s, "close": e.close, "next_session": e.next,
                "hold_bound": e.held, "end": e.at, "decided_by": e.by,
            })
        })
        .collect();

    // Sessions by their start: `(stream, first message, end)`. The last is
    // still up when the capture stops (`judge.sessions`).
    let mut session_order: Vec<(u64, f64, f64)> = sessions
        .iter()
        .filter_map(|s| {
            let (a, _) = w.span.get(s)?;
            Some((*s, *a, ends.get(s).map_or(f64::INFINITY, |e| e.at)))
        })
        .collect();
    session_order.sort_by(|x, y| x.1.total_cmp(&y.1));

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
                .find(|(_, s, _, _)| Some(*s) == w.last)
                .and_then(|(_, _, r, _)| r.clone());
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

        // Latency, in two classes that are never mixed (#606). Each request
        // that was not superseded within its limit must reach the router
        // within that limit (a withdrawal's limit is the tighter one; an
        // announcement's covers MRAI), and what put the prefix in the
        // requested state decides the class:
        //
        // - an UPDATE from the speaker, captured on the wire:
        //   `judge.latency.wire`, which also fails every request that nothing
        //   satisfied in time;
        // - the end of a session, which takes the router's routes from that
        //   session with it: `judge.latency.session_end`. That shows the
        //   route left the router, not that ironbgpd sent the withdrawal, so
        //   it counts only in a scenario that ends sessions on purpose, at an
        //   end the capture or the protocol bounds (never the "last message"
        //   fallback), and only once the router's table, read on a later
        //   session, is seen without the route while the request is still
        //   in force. Elsewhere a session's end is a failure, not a delivery.
        let mut lat = Vec::new();
        let mut wd_max: Option<f64> = None;
        let mut late = Vec::new();
        let mut late_total = 0;
        let mut judged = 0usize;
        let mut superseded = 0;
        let mut by_end = 0usize;
        let mut by_end_how: BTreeMap<&'static str, usize> = BTreeMap::new();
        let mut by_end_inferred = 0usize;
        let mut by_end_examples: Vec<String> = Vec::new();
        let mut end_problems = Vec::new();
        let mut end_total = 0;
        let mut left_total = 0usize;
        let mut left_superseded = 0usize;
        // A decision made at `t` while no session was up, toward the
        // session that came next: that session's End-of-RIB for `f` is the
        // removal ADR-103 documents for a controller that only replays
        // ("What a controller that only replays gets"). It is owed once the
        // initial update is complete (RFC 4724 §4.1), whose announcements are
        // bounded by the announcement limit, so the bound is that session's
        // first message and the limit. None while a session was up.
        let left_to_eor = |t: f64| -> Option<Left> {
            if session_order.iter().any(|(_, a, e)| *a <= t && t <= *e) {
                return None;
            }
            let (s, a, _) = session_order.iter().find(|(_, a, _)| *a > t)?;
            Some(Left {
                eor: w.eor.get(&(*s, f)).map(|(e, _)| *e),
                bound: a + inp.latency_limit,
            })
        };
        for (p, changes) in inp.expected.changes.iter().filter(|(p, _)| p.family() == f) {
            // The prefix's state at the router over time: its UPDATEs, and
            // where each session but the last took it away (marked with
            // what did).
            let mut tl: Vec<(f64, Option<&PeerRoute>, Option<Gone>)> = w
                .events
                .get(p)
                .into_iter()
                .flatten()
                .map(|(t, _, r, _)| (*t, r.as_deref(), None))
                .collect();
            // With Graceful Restart the router may keep the route, stale,
            // past the session's end: then what takes it away is the next
            // End-of-RIB for the family (RFC 4724 §4.2: "Once the
            // End-of-RIB marker for an address family is received from the
            // peer, it MUST immediately remove any routes from the peer that
            // are still marked as stale"), and the end stands in only from
            // then.
            tl.extend(ends.iter().filter_map(|(stream, end)| {
                if !retains(inp.gr.as_ref(), &opens, *stream) {
                    return Some((end.at, None, Some(Gone::End(end.by))));
                }
                let ended = end.at;
                // §4.2 again: an OPEN of the next session whose Forwarding
                // State bit for the family is clear has the router
                // "immediately remove all the stale routes", at once. That
                // OPEN may itself date the end (no close captured, and it
                // starts the next session), so it counts at `ended` too.
                let flushed = opens
                    .iter()
                    .filter(|((_, sp), (o, g))| {
                        *sp && *o >= ended && g.as_ref().and_then(|g| g.forwarding(f)) != Some(true)
                    })
                    .map(|(_, (o, _))| *o)
                    .reduce(f64::min);
                // End-of-RIB is sent only once the next session is
                // established, after its OPEN, so it is strictly later than
                // an end that OPEN dates; one at the very instant of the end
                // is the old session's own.
                let eor = eors
                    .iter()
                    .find(|(at, _, ef)| *ef == f && *at > ended)
                    .map(|(at, _, _)| *at);
                let (gone, how) = match (flushed, eor) {
                    (Some(a), Some(b)) if a <= b => (a, Gone::Flushed),
                    (_, Some(b)) => (b, Gone::EndOfRib),
                    (Some(a), None) => (a, Gone::Flushed),
                    (None, None) => return None,
                };
                // End-of-RIB removes only routes "still marked as stale":
                // one a later session sent again before it is fresh, and its
                // own UPDATEs (in `tl` already) say what became of it.
                let sent_again = w.events.get(p).is_some_and(|evs| {
                    evs.iter()
                        .any(|(te, se, _, _)| se != stream && *te > ended && *te <= gone)
                });
                (!sent_again).then_some((gone, None, Some(how)))
            }));
            tl.sort_by(|a, b| a.0.total_cmp(&b.0));
            // A session's end takes away only a route the router held: one
            // that changes nothing is no event (a prefix withdrawn, or never
            // announced, before the session ended).
            let mut held: Option<&PeerRoute> = None;
            tl.retain(|(_, r, gone)| {
                let keep = gone.is_none() || held.is_some();
                if keep {
                    held = *r;
                }
                keep
            });
            for (k, c) in changes.iter().enumerate() {
                let withdraw = matches!(c.state, State::Absent);
                let mut limit = if withdraw {
                    inp.withdraw_limit
                } else {
                    inp.latency_limit
                };
                // A removal the controller decided while the session was down
                // and never told the daemon (`Expected::untold`): ADR-103
                // expects it at the next session's End-of-RIB, which must
                // come within the announcement limit of that session's start
                // (`left_to_eor`).
                let left = (withdraw && inp.expected.untold.contains(&c.seq))
                    .then(|| left_to_eor(c.t))
                    .flatten();
                if let Some(l) = &left {
                    left_total += 1;
                    limit = limit.max(l.bound - c.t - excused(c.t, l.bound));
                }
                // Replaced within the limit, not counting the time the link
                // was cut (as for delivery, below): then it need not appear.
                // One left to End-of-RIB need not appear if it was replaced
                // before that End-of-RIB.
                if let Some(next) = changes.get(k + 1)
                    && (next.t - c.t - excused(c.t, next.t) < limit && left.is_none()
                        || left.as_ref().is_some_and(|l| next.t < l.removal()))
                {
                    superseded += 1;
                    if left.is_some() {
                        left_superseded += 1;
                    }
                    continue;
                }
                let before = tl.iter().rev().find(|(t, _, _)| *t <= c.t);
                // (seconds, what did it if not an UPDATE, when)
                let met: Option<(f64, Option<Gone>, f64)> =
                    if same(&c.state, before.and_then(|(_, r, _)| *r)) {
                        Some((0.0, before.and_then(|(_, _, g)| *g), c.t))
                    } else {
                        tl.iter()
                            .find(|(t, r, _)| *t > c.t && same(&c.state, *r))
                            .map(|(t, _, g)| (*t - c.t - excused(c.t, *t), *g, *t))
                    };
                let what = if withdraw { "withdrawal" } else { "request" };
                match met {
                    Some((d, None, _)) if d <= limit => {
                        judged += 1;
                        // Its time counts from a decision the daemon was not
                        // told of: no latency of the daemon's.
                        if left.is_some() {
                            continue;
                        }
                        lat.push(d);
                        if withdraw {
                            wd_max = Some(wd_max.map_or(d, |m: f64| m.max(d)));
                        }
                    }
                    Some((d, Some(gone), _)) if d <= limit => {
                        by_end += 1;
                        *by_end_how.entry(gone.name()).or_default() += 1;
                        if gone == Gone::End("hold time") {
                            by_end_inferred += 1;
                        }
                        let mut bad = Vec::new();
                        if !inp.ends_sessions {
                            bad.push(
                                "in a scenario that does not end sessions on purpose".to_owned(),
                            );
                        }
                        if gone == Gone::End("last message") {
                            bad.push(
                                "at a session end the capture does not bound (its last message)"
                                    .to_owned(),
                            );
                        }
                        // A later request for the same state (a removal
                        // asked for again) leaves the read's confirmation.
                        if let Some(next) = changes[k + 1..].iter().find(|n| n.state != c.state) {
                            bad.push(format!(
                                "unconfirmed: request {} replaced it at {:.3}, before the router's table was read",
                                next.seq, next.t
                            ));
                        } else {
                            match inp.rib.get(&f) {
                                None => {
                                    bad.push("unconfirmed: the router's table was not read".into());
                                }
                                Some(rib)
                                    if rib.routes.contains_key(p)
                                        || inp
                                            .filtered
                                            .get(&f)
                                            .is_some_and(|m| m.contains_key(p)) =>
                                {
                                    bad.push(
                                        "the router still held it when its table was read".into(),
                                    );
                                }
                                Some(_) => {}
                            }
                        }
                        let line =
                            format!("{p} ({what} {}): {} {d:.3} s later", c.seq, gone.name());
                        if bad.is_empty() {
                            if by_end_examples.len() < EXAMPLES {
                                by_end_examples.push(line);
                            }
                        } else {
                            end_total += 1;
                            if end_problems.len() < EXAMPLES {
                                end_problems.push(format!("{line}, {}", bad.join("; ")));
                            }
                        }
                    }
                    other => {
                        judged += 1;
                        late_total += 1;
                        if let Some((d, None, _)) = other
                            && left.is_none()
                        {
                            lat.push(d);
                        }
                        if late.len() < EXAMPLES {
                            let left_line = left.as_ref().map(|l| {
                                format!(
                                    " (decided while the session was down, left to End-of-RIB: due by {:.3}, the next session's start and {} s{})",
                                    l.bound,
                                    inp.latency_limit,
                                    l.eor.map_or_else(
                                        || ", and it sent none".to_owned(),
                                        |e| format!(", End-of-RIB at {e:.3}")
                                    )
                                )
                            });
                            let left_line = left_line.unwrap_or_default();
                            late.push(match other {
                                Some((d, None, _)) => {
                                    format!("{p} ({what} {}): {d:.3} s{left_line}", c.seq)
                                }
                                Some((d, Some(g), _)) => format!(
                                    "{p} ({what} {}): no UPDATE; {} {d:.3} s later, past the limit{left_line}",
                                    c.seq,
                                    g.name()
                                ),
                                None => format!("{p} ({what} {}): never{left_line}", c.seq),
                            });
                        }
                    }
                }
            }
        }
        lat.sort_by(f64::total_cmp);
        out.push(check(
            format!("judge.latency.wire.{fam}"),
            &late,
            late_total,
            json!({
                "limit_s": inp.latency_limit,
                "withdraw_limit_s": inp.withdraw_limit,
                "withdraw_max_s": wd_max,
                "judged": judged,
                "superseded_within_limit": superseded,
                "over_limit_or_never": late_total,
                "satisfied_by_session_end": by_end,
                "left_to_end_of_rib": left_total,
                "left_to_end_of_rib_replaced_before_it": left_superseded,
                "left_to_end_of_rib_means": "removals the controller decided while the session was down and never told the daemon (ADR-103): due at the next session's End-of-RIB, by that session's start and the announcement limit; their times are not in the percentiles",
                "p50_s": percentile(&lat, 0.5), "p99_s": percentile(&lat, 0.99),
                "max_s": lat.last(),
                "measured_at": "the capture, on the router's side of the link: not when the router processed it",
                "examples": late,
                "session_ends": ends_detail,
            }),
        ));
        if inp.gr.as_ref().is_some_and(|g| g.reconcile) {
            out.push(reconciled(inp, &w, f, &session_order, &excused));
        }
        out.push(check(
            format!("judge.latency.session_end.{fam}"),
            &end_problems,
            end_total,
            json!({
                "scenario_ends_sessions": inp.ends_sessions,
                "satisfied_by_session_end": by_end,
                "by": by_end_how,
                "time_inferred_from_hold_time": by_end_inferred,
                "rejected": end_total,
                "accepted_examples": by_end_examples,
                "examples": end_problems,
                "means": "the route left the router when the session ended (confirmed by a later read), not that ironbgpd sent a withdrawal; a time decided by \"hold time\" is inferred from the router's Hold Timer, not observed",
                "session_ends": ends_detail,
            }),
        ));

        let stale = stale_at_start(inp, &w, &opens, &ends, f);
        out.push(churn(inp, &w, f, &stale));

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
    if let Some(g) = &inp.gr {
        out.extend(gr_checks(inp, g, &w, &opens, &eors));
    }
    out
}

/// The prefixes of family `f` the router holds stale, from an earlier
/// session, when each session starts: by stream. RFC 4724 §4.2: when the
/// session ends the router "MUST retain the routes received from the peer
/// ... and MUST mark them as stale routing information" (`retains`);
/// "If the session does not get re-established within the "Restart Time"
/// that the peer advertised previously, the Receiving Speaker MUST delete
/// all the stale routes"; an OPEN whose Forwarding State bit for the family
/// is clear has it "immediately remove all the stale routes"; it "MUST
/// replace the stale routes by the routing updates received from the peer",
/// and End-of-RIB removes "any routes from the peer that are still marked as
/// stale". A route still stale when the next session ends again is kept
/// only where the "N" bit was exchanged (RFC 8538 §4.1: otherwise "a route
/// (from the peer) previously marked as stale MUST be deleted").
///
/// Not modelled: the router's own stale timer (RFC 8538 §4.1), which can
/// remove a stale route before End-of-RIB. A run longer than that timer
/// could see a withdrawal the router had nothing for counted as one that
/// removed a stale route; the lab's runs are far shorter than FRR's
/// default of 360 s.
fn stale_at_start(
    inp: &Inputs,
    w: &Wire,
    opens: &BTreeMap<(u64, bool), (f64, Option<GrCap>)>,
    ends: &BTreeMap<u64, SessionEnd>,
    f: Family,
) -> BTreeMap<u64, BTreeSet<Net>> {
    let sessions = inp.capture.sessions();
    let mut order: Vec<(f64, u64)> = sessions
        .iter()
        .filter_map(|s| w.span.get(s).map(|(a, _)| (*a, *s)))
        .collect();
    order.sort_by(|a, b| a.0.total_cmp(&b.0));
    // The speaker's first UPDATE or End-of-RIB of each session.
    let first_update = |s: u64| {
        inp.capture
            .msgs
            .iter()
            .find(|m| {
                m.stream == s
                    && m.from_speaker
                    && matches!(m.kind, Kind::Update { .. } | Kind::EndOfRib(_))
            })
            .map(|m| m.t)
    };
    let mut out: BTreeMap<u64, BTreeSet<Net>> = BTreeMap::new();
    for pair in order.windows(2) {
        let ((_, prev), (_, next)) = (pair[0], pair[1]);
        let mut held = BTreeSet::new();
        let ended = ends.get(&prev).map(|e| e.at);
        let opened = first_update(next);
        let restart_time = opens
            .get(&(prev, true))
            .and_then(|(_, g)| g.as_ref())
            .map(|g| g.time);
        let kept = retains(inp.gr.as_ref(), opens, prev)
            && match (ended, opened, restart_time) {
                (Some(e), Some(o), Some(rt)) => {
                    // Back within the Restart Time the router was told.
                    #[allow(clippy::cast_precision_loss)]
                    let back = o - e <= rt as f64;
                    // No OPEN in between with F clear for the family.
                    let flushed = opens.iter().any(|((_, sp), (t, g))| {
                        *sp && *t >= e
                            && *t <= o
                            && g.as_ref().and_then(|g| g.forwarding(f)) != Some(true)
                    });
                    back && !flushed
                }
                _ => false,
            };
        if kept {
            let swept = w.eor.contains_key(&(prev, f));
            let carry = !swept && n_exchanged(opens, prev);
            let before = out.get(&prev).cloned().unwrap_or_default();
            for (p, evs) in w.events.iter().filter(|(p, _)| p.family() == f) {
                match evs.iter().rev().find(|(_, s, _, _)| *s == prev) {
                    Some((_, _, r, _)) => {
                        if r.is_some() {
                            held.insert(*p);
                        }
                    }
                    None => {
                        if carry && before.contains(p) {
                            held.insert(*p);
                        }
                    }
                }
            }
        }
        out.insert(next, held);
    }
    out
}

/// What the router holds for a prefix from the session being judged.
#[derive(Clone, Copy, PartialEq)]
enum Held<'a> {
    /// A route from an earlier session, marked stale (`stale_at_start`):
    /// any UPDATE for the prefix changes it, replacing or removing it.
    Stale,
    /// What this session sent, or nothing.
    Sent(Option<&'a PeerRoute>),
}

/// `judge.churn.<f>`: per session, an UPDATE for a prefix must change what
/// the router holds (RFC 4271 §9.2: "A BGP speaker SHOULD NOT advertise a
/// given feasible BGP route from its Adj-RIB-Out if it would produce an
/// UPDATE message containing the same BGP route as was previously
/// advertised"), must move it to a state the controller asked for and has
/// not since replaced with one already delivered (no withdraw and
/// re-announce nobody asked for), and there must not be more changes than
/// requests.
///
/// A session starts with what the router holds stale from the previous one
/// (`stale`, from `stale_at_start`), until the family's End-of-RIB in it:
/// RFC 4724 §4.2, "The Receiving Speaker MUST replace the stale routes by
/// the routing updates received from the peer". A withdrawal of a stale
/// route removes it (RFC 4271 §9: "the previously advertised routes, whose
/// destinations ... are contained in this field, SHALL be removed from the
/// Adj-RIB-In"), so it is no duplicate (ADR-103). Without a stale copy, or
/// after End-of-RIB, a session starts from nothing.
#[allow(clippy::too_many_lines)]
fn churn(inp: &Inputs, w: &Wire, f: Family, stale: &BTreeMap<u64, BTreeSet<Net>>) -> Check {
    let fam = f.name();
    let mut dups = Vec::new();
    let mut dup_total = 0;
    let mut dup_after_refresh = 0;
    let mut noise = Vec::new();
    let mut noise_total = 0;
    let mut excess = Vec::new();
    let mut excess_total = 0;
    let mut wire_changes = 0usize;
    let mut stale_withdrawn = 0usize;
    let mut stale_replaced = 0usize;
    let none: Vec<Change> = Vec::new();
    let no_stale = BTreeSet::new();
    for (p, evs) in w.events.iter().filter(|(p, _)| p.family() == f) {
        let changes = inp.expected.changes.get(p).unwrap_or(&none);
        let mut by_stream: BTreeMap<u64, Vec<&WireEvent>> = BTreeMap::new();
        for e in evs {
            by_stream.entry(e.1).or_default().push(e);
        }
        for (s, list) in by_stream {
            let mut cur = if stale.get(&s).unwrap_or(&no_stale).contains(p) {
                Held::Stale
            } else {
                Held::Sent(None)
            };
            let eor = w.eor.get(&(s, f)).map(|(_, i)| *i);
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
            for (t, _, r, i) in list {
                let r = r.as_deref();
                // End-of-RIB came first: what was still stale is gone.
                if cur == Held::Stale && eor.is_some_and(|e| e < *i) {
                    cur = Held::Sent(None);
                }
                if cur == Held::Sent(r) {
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
                if cur == Held::Stale {
                    if r.is_none() {
                        stale_withdrawn += 1;
                    } else {
                        stale_replaced += 1;
                    }
                }
                transitions += 1;
                cur = Held::Sent(r);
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
    check(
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
            "stale_at_session_start": stale.values().map(BTreeSet::len).sum::<usize>(),
            "withdrawals_of_stale_routes": stale_withdrawn,
            "updates_replacing_stale_routes": stale_replaced,
            "duplicate_examples": dups,
            "unrequested_examples": noise,
            "excess_examples": excess,
        }),
    )
}

/// The wire state `stream` ended with, for `f`: its UPDATEs folded.
/// When the router lost a session other than the last: the earliest of
/// three bounds, each of which the router's session cannot outlast.
struct SessionEnd {
    /// The first FIN or RST of the connection in the capture. A cut link
    /// can keep it out of the capture until long after (seen at XRd, where
    /// the cut drops BGP only and XR's RST came after the restore).
    close: Option<f64>,
    /// The first message of the next session (a stream in which the speaker
    /// sent an UPDATE, so one the router accepted). With Graceful Restart
    /// the router "MUST treat the subsequent open connection from the peer
    /// as an indication of the termination of the old TCP session" (RFC
    /// 4724 §4.2); without it, "a connection collision with an existing BGP
    /// connection that is in the Established state causes closing of the
    /// newly created connection" (RFC 4271 §6.8), so a new session the
    /// router accepted means the old one was gone.
    next: Option<f64>,
    /// The negotiated Hold Time after the speaker's last captured message
    /// on the connection. RFC 4271 §4.2: the router calculates "the value
    /// of the Hold Timer by using the smaller of its configured Hold Time
    /// and the Hold Time received in the OPEN message", the "maximum number
    /// of seconds that may elapse between the receipt of successive
    /// KEEPALIVE and/or UPDATE messages from the sender"; §6.5 and §8
    /// (HoldTimer_Expires, Event 10): when it expires the router "releases
    /// all BGP resources" and "drops the TCP connection". Every message the
    /// speaker sent counts as heard, which can only make the bound later. A
    /// message the router heard and the capture missed would make it early;
    /// the capture's drop count and byte checks (`harness.capture`) rule
    /// that out.
    held: Option<f64>,
    at: f64,
    by: &'static str,
}

/// The negotiated Hold Time of `stream`: the smaller of the two OPENs'
/// (RFC 4271 §4.2), or None when either OPEN is missing or it is zero (no
/// Hold Timer, §4.4).
fn hold_of(cap: &Capture, stream: Option<u64>) -> Option<f64> {
    let s = stream?;
    let (a, b) = (
        cap.hold_times.get(&(s, true))?,
        cap.hold_times.get(&(s, false))?,
    );
    // A Hold Time is two octets (RFC 4271 §4.2): exact in f64.
    let h = u16::try_from((*a).min(*b)).unwrap_or(u16::MAX);
    (h > 0).then(|| f64::from(h))
}

fn session_ends(cap: &Capture, w: &Wire, sessions: &BTreeSet<u64>) -> BTreeMap<u64, SessionEnd> {
    w.span
        .iter()
        .filter(|(s, _)| Some(**s) != w.last && sessions.contains(s))
        .map(|(s, (start, end))| {
            let next = w
                .span
                .iter()
                .filter(|(o, (b, _))| sessions.contains(o) && *b > *start)
                .map(|(_, (b, _))| *b)
                .reduce(f64::min);
            let held = hold_of(cap, Some(*s)).and_then(|h| {
                cap.msgs
                    .iter()
                    .filter(|m| m.stream == *s && m.from_speaker)
                    .map(|m| m.t)
                    .reduce(f64::max)
                    .map(|last| last + h)
            });
            let close = cap.closes.get(s).copied();
            let (at, by) = [
                (close, "close"),
                (next, "next session"),
                (held, "hold time"),
            ]
            .into_iter()
            .filter_map(|(t, by)| t.map(|t| (t, by)))
            .reduce(|a, b| if b.0 < a.0 { b } else { a })
            .unwrap_or((*end, "last message"));
            (
                *s,
                SessionEnd {
                    close,
                    next,
                    held,
                    at,
                    by,
                },
            )
        })
        .collect()
}

fn kind_name(k: &Kind) -> &'static str {
    match k {
        Kind::Open(_) => "an OPEN",
        Kind::EndOfRib(_) => "an End-of-RIB",
        Kind::Keepalive => "a KEEPALIVE",
        Kind::Notification => "a NOTIFICATION",
        Kind::RouteRefresh(_) => "a ROUTE-REFRESH",
        Kind::Update { .. } => "an UPDATE",
        Kind::Other(_) => "a message",
    }
}

/// `judge.gr.reconciled.<f>` (`outage-reconcile`): each removal the
/// controller decided while the session was down (`Expected::untold`) and
/// asked for again once the next session was up must reach the router's
/// wire before that session's End-of-RIB for the family, within the
/// withdrawal limit. ADR-103: "One that withdraws such prefixes again during
/// its replay has them withdrawn before End-of-RIB". The router still holds
/// the route stale then (RFC 4724 §4.2), and the withdrawal removes it (RFC
/// 4271 §9), so the daemon owes it although it never held the prefix. One
/// asked for after End-of-RIB shows nothing (End-of-RIB removed the route)
/// and is counted apart; a run in which none came before it fails, since it
/// shows nothing either.
fn reconciled(
    inp: &Inputs,
    w: &Wire,
    f: Family,
    session_order: &[(u64, f64, f64)],
    excused: &dyn Fn(f64, f64) -> f64,
) -> Check {
    let mut problems = Vec::new();
    let mut total = 0usize;
    let mut exercised = 0usize;
    let mut after_eor = 0usize;
    let mut lat: Vec<f64> = Vec::new();
    for (p, changes) in inp.expected.changes.iter().filter(|(p, _)| p.family() == f) {
        for pair in changes.windows(2) {
            let (decided, asked) = (&pair[0], &pair[1]);
            if !(inp.expected.untold.contains(&decided.seq)
                && decided.state == State::Absent
                && asked.state == State::Absent
                && !inp.expected.untold.contains(&asked.seq))
            {
                continue;
            }
            let mut fail = |text: String| {
                total += 1;
                if problems.len() < EXAMPLES {
                    problems.push(format!("{p} (withdrawal {}): {text}", asked.seq));
                }
            };
            let Some((stream, _, _)) = session_order
                .iter()
                .find(|(_, a, e)| *a <= asked.t && asked.t <= *e)
            else {
                fail("asked for while no session was up".into());
                continue;
            };
            let Some(&(eor_t, eor_i)) = w.eor.get(&(*stream, f)) else {
                fail(format!("session {stream} sent no End-of-RIB"));
                continue;
            };
            if eor_t <= asked.t {
                after_eor += 1;
                continue;
            }
            exercised += 1;
            let sent = w.events.get(p).and_then(|evs| {
                evs.iter()
                    .find(|(t, st, r, _)| st == stream && *t >= asked.t && r.is_none())
            });
            match sent {
                Some((at, _, _, idx)) if *idx < eor_i => {
                    let d = at - asked.t - excused(asked.t, *at);
                    lat.push(d);
                    if d > inp.withdraw_limit {
                        fail(format!(
                            "withdrawn {d:.3} s after it was asked for, past the limit of {} s",
                            inp.withdraw_limit
                        ));
                    }
                }
                Some((at, _, _, _)) => fail(format!(
                    "withdrawn at {at:.3}, after End-of-RIB at {eor_t:.3}: End-of-RIB, not the daemon, removed it"
                )),
                None => fail(format!(
                    "never withdrawn on the wire; End-of-RIB at {eor_t:.3}"
                )),
            }
        }
    }
    if exercised == 0 {
        total += 1;
        problems.push(format!(
            "no removal was asked for again before the family's End-of-RIB ({after_eor} after it), so the run shows nothing: the initial update must outlast the controller's reaction (raise --restart-routes)"
        ));
    }
    lat.sort_by(f64::total_cmp);
    check(
        format!("judge.gr.reconciled.{}", f.name()),
        &problems,
        total,
        json!({
            "asked_before_end_of_rib": exercised,
            "asked_after_end_of_rib": after_eor,
            "limit_s": inp.withdraw_limit,
            "p50_s": percentile(&lat, 0.5),
            "max_s": lat.last(),
            "examples": problems,
        }),
    )
}

/// A removal left to the next session's End-of-RIB (`left_to_eor`).
struct Left {
    /// That session's End-of-RIB for the family, if it sent one.
    eor: Option<f64>,
    /// When it is due: the session's first message and the announcement
    /// limit.
    bound: f64,
}

impl Left {
    /// When the router removes it: at End-of-RIB, or by the bound.
    fn removal(&self) -> f64 {
        self.eor.map_or(self.bound, |e| e.min(self.bound))
    }
}

/// What took a route from the router other than an UPDATE.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gone {
    /// Its session ended, at the time [`SessionEnd`] gives, decided by
    /// `SessionEnd::by`.
    End(&'static str),
    /// The next session's End-of-RIB removed it, stale (RFC 4724 §4.2).
    EndOfRib,
    /// The next session's OPEN, without the Forwarding State bit, removed
    /// it, stale (RFC 4724 §4.2).
    Flushed,
}

impl Gone {
    fn name(self) -> &'static str {
        match self {
            Gone::End("close") => "session closed (FIN or RST)",
            Gone::End("next session") => "session ended (next session began)",
            Gone::End("hold time") => "session ended (Hold Time, inferred)",
            Gone::End(_) => "session ended (its last message)",
            Gone::EndOfRib => "End-of-RIB of the next session",
            Gone::Flushed => "next OPEN without the Forwarding State bit",
        }
    }
}

fn stream_end_state(w: &Wire, stream: u64, f: Family) -> BTreeMap<Net, Arc<PeerRoute>> {
    let mut out = BTreeMap::new();
    for (p, evs) in w.events.iter().filter(|(p, _)| p.family() == f) {
        if let Some((_, _, r, _)) = evs.iter().rev().find(|(_, s, _, _)| *s == stream)
            && let Some(r) = r
        {
            out.insert(*p, r.clone());
        }
    }
    out
}

/// The most of `replay_timeout` a replay may use: half. The hold bounds the
/// controller's replay, and the time a process was down plus the hold must
/// stay "well under `graceful_restart_time`" (ironbgpd's `replay_timeout`;
/// RFC 4724 §4.2: past the Restart Time the router "MUST delete all the
/// stale routes"). If the hold runs out the daemon opens with F = 0 and the
/// router flushes everything (ADR-073's amendment), so a replay that takes
/// most of the hold in the lab fails in deployment the first time its host
/// is slower or its table larger. Half leaves room for a replay twice as
/// long before that happens.
pub const REPLAY_MARGIN: f64 = 0.5;

/// `judge.gr.replay_margin`: each process's replay, from its start (the
/// entrypoint's log, a little before the daemon starts its hold, so never
/// short) to the `CompleteReplay` that released it, took at most
/// `REPLAY_MARGIN` of `replay_timeout`, not counting the time the lab held
/// the replay to read the router (`What::Paused`; a controller replays at
/// once). It fails apart from the hold expiring: a release that came, but
/// late, is "past the margin"; a `CompleteReplay` that did not release is
/// "the hold expired"; a process none answered for, "never released".
fn replay_margin(g: &Gr, pauses: &[(f64, f64)]) -> Check {
    #[allow(clippy::cast_precision_loss)]
    let hold = g.replay_timeout as f64;
    let mut problems = Vec::new();
    let mut detail = Vec::new();
    for (k, start) in g.starts.iter().enumerate() {
        let next = g.starts.get(k + 1).copied().unwrap_or(f64::INFINITY);
        let Some((t, outcome)) = g.replays.iter().find(|(t, _)| *t >= *start && *t < next) else {
            problems.push(format!(
                "process {} (started {start:.3}): no CompleteReplay answered: the hold was never released",
                k + 1
            ));
            continue;
        };
        let raw = t - start;
        let paused = seconds_within(pauses, *start, *t);
        let used = raw - paused;
        detail.push(json!({
            "process": k + 1, "start": start, "complete_replay": t, "outcome": outcome,
            "replay_s": used, "lab_pause_s": paused, "hold_s": hold,
            "fraction_of_hold": used / hold, "fraction_with_lab_pause": raw / hold,
        }));
        if outcome != "Released" {
            problems.push(format!(
                "process {}: the hold expired: CompleteReplay at {t:.3} answered {outcome}, {raw:.1} s after the start, against a hold of {hold} s",
                k + 1
            ));
        } else if used > REPLAY_MARGIN * hold {
            problems.push(format!(
                "process {}: the replay took {used:.1} s, {:.0}% of the {hold} s hold (the lab's pause of {paused:.1} s excluded), past the margin of {:.0}%",
                k + 1,
                100.0 * used / hold,
                100.0 * REPLAY_MARGIN
            ));
        }
    }
    let n = problems.len();
    check(
        "judge.gr.replay_margin".into(),
        &problems,
        n,
        json!({ "margin": REPLAY_MARGIN, "replays": detail }),
    )
}

/// The Graceful Restart verdicts (`--graceful-restart`), each derived from
/// RFC 4724, RFC 8538 and the ADRs, never from what the daemon does:
///
/// - `judge.gr.open`: every OPEN the speaker sent carries the capability
///   with the configured Restart Time, the "N" bit (RFC 8538 §2), IPv4 and
///   IPv6 unicast and nothing else, the Forwarding State bit and the
///   Restart State bit each as below; and the router's OPENs carry the
///   capability too (without it the lab tests nothing).
///   - R (RFC 4724 §4.1: "the Restarting Speaker MUST set the "Restart
///     State" bit"; §4.2: it "MUST NOT be set unless the Receiving Speaker
///     has restarted"; ADR-027's amendment, #531): set exactly on the OPENs
///     a process sends after a restart until it has had a session.
///   - F: on a session the process re-establishes, set (RFC 8538 §4: "Once
///     the session is re-established, both BGP speakers SHOULD set their
///     Forwarding State bit to 1"; ADR-073 decision 1); on a process's first
///     session, set when a `CompleteReplay` of that process released the
///     replay hold before it and the configuration allows it
///     (`forwarding_state_after_crash = "replay"`, ADR-073's amendment,
///     `Gr::replay_f`), clear otherwise (RFC 4724 §4.1: "can be set only if
///     the forwarding state has indeed been preserved").
/// - `judge.gr.eor.<f>`: every session carries one End-of-RIB for `f` from
///   the speaker (RFC 4724 §4.1: "Once the initial update is complete for an
///   address family ... the End-of-RIB marker MUST be sent"), not before its
///   process's `CompleteReplay` (ADR-062: "End-of-RIB is never sent for an
///   originated table the controller has not declared complete"), and after
///   every route of the table the session started with.
/// - `judge.gr.retained.<f>`: while the session was down, the router held
///   exactly what the last session had sent it, every route stale, where
///   `Reset` says it retains (RFC 4724 §4.2), or nothing from the speaker
///   where it does not; and at the end it holds no stale route (§4.2:
///   removed at End-of-RIB).
#[allow(clippy::too_many_lines)]
fn gr_checks(
    inp: &Inputs,
    g: &Gr,
    w: &Wire,
    opens: &BTreeMap<(u64, bool), (f64, Option<GrCap>)>,
    eors: &[(f64, u64, Family)],
) -> Vec<Check> {
    let mut out = Vec::new();
    let sessions = inp.capture.sessions();
    // The process (index into `starts`) an event at `t` belongs to.
    let process = |t: f64| g.starts.iter().rposition(|s| *s <= t);
    let replayed = |k: usize, before: f64| {
        let from = g.starts[k];
        g.replays
            .iter()
            .any(|(t, o)| *t >= from && *t <= before && o == "Released")
    };
    // Sessions (streams with an UPDATE from the speaker) by their start.
    let session_starts: Vec<(u64, f64)> = sessions
        .iter()
        .filter_map(|s| w.span.get(s).map(|(a, _)| (*s, *a)))
        .collect();

    let mut problems = Vec::new();
    let mut detail = Vec::new();
    for ((stream, from_speaker), (t, cap)) in opens {
        let who = if *from_speaker { "speaker" } else { "router" };
        let Some(cap) = cap else {
            problems.push(format!(
                "the {who}'s OPEN at {t:.3} (stream {stream}) has no Graceful Restart capability"
            ));
            continue;
        };
        detail.push(json!({
            "stream": stream, "from": who, "t": t, "restart": cap.restart,
            "notification": cap.notification, "time": cap.time, "afs": cap.afs,
        }));
        if !from_speaker {
            continue;
        }
        let Some(k) = process(*t) else {
            problems.push(format!(
                "speaker OPEN at {t:.3} before any start was logged"
            ));
            continue;
        };
        let from = g.starts[k];
        // A session this process had before this OPEN.
        let had_session = session_starts
            .iter()
            .any(|(s, a)| s != stream && *a >= from && *a < *t);
        let want_r = k > 0 && !had_session;
        let want_f = had_session || (g.replay_f && replayed(k, *t));
        let mut bad = Vec::new();
        if cap.restart != want_r {
            bad.push(format!(
                "R = {}, expected {}",
                u8::from(cap.restart),
                u8::from(want_r)
            ));
        }
        if !cap.notification {
            bad.push("no N bit".to_owned());
        }
        if cap.time != g.restart_time {
            bad.push(format!(
                "Restart Time {}, expected {}",
                cap.time, g.restart_time
            ));
        }
        let mut afs: Vec<(u64, u64)> = cap.afs.iter().map(|(a, s, _)| (*a, *s)).collect();
        afs.sort_unstable();
        if afs != [(1, 1), (2, 1)] {
            bad.push(format!("families {afs:?}, expected IPv4 and IPv6 unicast"));
        }
        for f in Family::ALL {
            if let Some(fwd) = cap.forwarding(f)
                && fwd != want_f
            {
                bad.push(format!(
                    "F({}) = {}, expected {}",
                    f.name(),
                    u8::from(fwd),
                    u8::from(want_f)
                ));
            }
        }
        if !bad.is_empty() {
            problems.push(format!(
                "speaker OPEN at {t:.3} (stream {stream}, process {}): {}",
                k + 1,
                bad.join(", ")
            ));
        }
    }
    if !opens.keys().any(|(_, sp)| *sp) {
        problems.push("no OPEN from the speaker was captured".into());
    }
    let n = problems.len();
    out.push(check(
        "judge.gr.open".into(),
        &problems,
        n,
        json!({ "opens": detail, "starts": g.starts, "replays": g.replays }),
    ));
    if g.replay_margin {
        out.push(replay_margin(g, &inp.expected.pauses));
    }

    for f in Family::ALL {
        let mut problems = Vec::new();
        let mut detail = Vec::new();
        for (stream, start) in &session_starts {
            let mine: Vec<f64> = eors
                .iter()
                .filter(|(_, s, ef)| s == stream && *ef == f)
                .map(|(t, _, _)| *t)
                .collect();
            let Some(&first) = mine.first() else {
                problems.push(format!("session {stream}: no End-of-RIB"));
                continue;
            };
            if let Some(k) = process(*start)
                && !g
                    .replays
                    .iter()
                    .any(|(t, _)| *t >= g.starts[k] && *t <= first)
            {
                problems.push(format!(
                    "session {stream}: End-of-RIB at {first:.3} before its process's CompleteReplay"
                ));
            }
            // The table the session must send before End-of-RIB: every
            // prefix whose last request came before the cutoff, and none
            // since, up to End-of-RIB. The cutoff is a second before the
            // session's first message (RFC 4724 §4.1: End-of-RIB "after it
            // completes the initial update"), or the process's last
            // CompleteReplay before End-of-RIB if that is later: ADR-062,
            // "End-of-RIB is never sent while any prefix whose latest change
            // was accepted before `CompleteReplay` is unsent". A replay ends
            // just before the call, so often less than a second before the
            // session.
            let cutoff = process(*start)
                .and_then(|k| {
                    g.replays
                        .iter()
                        .filter(|(t, _)| *t >= g.starts[k] && *t <= first)
                        .map(|(t, _)| *t)
                        .reduce(f64::max)
                })
                .map_or(*start - 1.0, |r| r.max(*start - 1.0));
            let mut late = Vec::new();
            for (p, changes) in inp.expected.changes.iter().filter(|(p, _)| p.family() == f) {
                let Some(c) = changes.iter().rev().find(|c| c.t < cutoff) else {
                    continue;
                };
                if changes.iter().any(|c| c.t >= cutoff && c.t <= first) {
                    continue;
                }
                let State::Present(want) = &c.state else {
                    continue;
                };
                let sent = w.events.get(p).is_some_and(|evs| {
                    evs.iter().any(|(t, s, r, _)| {
                        s == stream && *t <= first && r.as_deref() == Some(want)
                    })
                });
                if !sent {
                    late.push(p.to_string());
                }
            }
            if !late.is_empty() {
                problems.push(format!(
                    "session {stream}: End-of-RIB at {first:.3} before {} route(s) of its initial table, e.g. {}",
                    late.len(),
                    late.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
                ));
            }
            detail.push(json!({"stream": stream, "eor": mine, "session_start": start}));
        }
        let n = problems.len();
        out.push(check(
            format!("judge.gr.eor.{}", f.name()),
            &problems,
            n,
            json!({ "sessions": detail }),
        ));
    }

    if !g.outage_reads.is_empty() {
        for f in Family::ALL {
            let mut problems = Vec::new();
            let mut detail = Vec::new();
            for (t, ribs) in g.outage_reads {
                // The session the outage ended: the last to start before
                // the read.
                let Some((prev, _)) = session_starts
                    .iter()
                    .filter(|(_, a)| *a < *t)
                    .max_by(|a, b| a.1.total_cmp(&b.1))
                else {
                    problems.push(format!("read at {t:.3}: no session before it"));
                    continue;
                };
                let keep = retains(Some(g), opens, *prev);
                let want: BTreeMap<Net, PeerRoute> = if keep {
                    stream_end_state(w, *prev, f)
                        .into_iter()
                        .filter(|(p, _)| !refused(p))
                        .map(|(p, r)| (p, (*r).clone()))
                        .collect()
                } else {
                    BTreeMap::new()
                };
                let Some(rib) = ribs.get(&f) else {
                    problems.push(format!("read at {t:.3}: the table was not read"));
                    continue;
                };
                let missing: Vec<String> = want
                    .keys()
                    .filter(|p| !rib.routes.contains_key(p))
                    .map(ToString::to_string)
                    .collect();
                let extra: Vec<String> = rib
                    .routes
                    .keys()
                    .filter(|p| !want.contains_key(p))
                    .map(ToString::to_string)
                    .collect();
                let changed: Vec<String> = want
                    .iter()
                    .filter_map(|(p, r)| {
                        rib.routes
                            .get(p)
                            .filter(|got| *got != r)
                            .map(|got| format!("{p}: {}", diff_routes(r, got)))
                    })
                    .collect();
                let fresh: Vec<String> = rib
                    .routes
                    .keys()
                    .filter(|p| !rib.stale.contains(p))
                    .map(ToString::to_string)
                    .collect();
                for (what, list) in [
                    ("missing (not retained)", &missing),
                    ("held that the last session did not leave", &extra),
                    ("held with other attributes", &changed),
                    ("held but not marked stale", &fresh),
                ] {
                    if !list.is_empty() {
                        problems.push(format!(
                            "read at {t:.3} after session {prev} ({}): {} route(s) {what}, e.g. {}",
                            if keep { "retains" } else { "flushes" },
                            list.len(),
                            list.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
                        ));
                    }
                }
                detail.push(json!({
                    "read_at": t, "after_session": prev, "router_retains": keep,
                    "expected": want.len(), "held": rib.routes.len(), "stale": rib.stale.len(),
                }));
            }
            if let Some(rib) = inp.rib.get(&f)
                && !rib.stale.is_empty()
            {
                problems.push(format!(
                    "at the end the router still marks {} route(s) stale, e.g. {}",
                    rib.stale.len(),
                    rib.stale
                        .iter()
                        .take(3)
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            let n = problems.len();
            out.push(check(
                format!("judge.gr.retained.{}", f.name()),
                &problems,
                n,
                json!({ "reads": detail }),
            ));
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
        /// The scenario ends sessions on purpose (`Scenario::ends_sessions`).
        ends_sessions: bool,
        /// Each OPEN's Hold Time, by (stream, from the speaker).
        holds: BTreeMap<(u64, bool), u64>,
        /// (announcement, withdrawal) limits: 10 s and 5 s unless set.
        limits: (f64, f64),
        /// `judge.refusal` runs, against `filtered`: what the router's
        /// import policy refused, as received.
        refusal: bool,
        filtered: BTreeMap<Family, BTreeMap<Net, PeerRoute>>,
    }

    impl Case {
        fn new() -> Self {
            let mut c = Case {
                ledger: Vec::new(),
                msgs: Vec::new(),
                rib: BTreeMap::new(),
                closes: BTreeMap::new(),
                partition: false,
                ends_sessions: false,
                holds: BTreeMap::new(),
                limits: (10.0, 5.0),
                refusal: false,
                filtered: BTreeMap::new(),
            };
            c.msgs.push(Msg {
                t: 0.5,
                stream: 0,
                from_speaker: true,
                kind: Kind::Open(None),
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

        /// A KEEPALIVE on `stream` every `every` seconds from `from` to
        /// `to`, from the speaker or the router.
        fn keepalives(&mut self, stream: u64, from_speaker: bool, from: f64, to: f64, every: f64) {
            let mut t = from;
            while t <= to {
                self.msgs.push(Msg {
                    t,
                    stream,
                    from_speaker,
                    kind: Kind::Keepalive,
                });
                t += every;
            }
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
            self.run_with(sessions, None)
        }

        fn run_with(&self, sessions: usize, gr: Option<Gr>) -> BTreeMap<String, Check> {
            let expected = Expected::fold(&self.ledger);
            let mut msgs = self.msgs.clone();
            msgs.sort_by(|a, b| a.t.total_cmp(&b.t));
            let cap = Capture {
                msgs,
                frames: 0,
                problems: vec![],
                closes: self.closes.clone(),
                hold_times: self.holds.clone(),
                ..Capture::default()
            };
            judge(&Inputs {
                expected: &expected,
                capture: &cap,
                rib: &self.rib,
                filtered: &self.filtered,
                latency_limit: self.limits.0,
                withdraw_limit: self.limits.1,
                expect_sessions: sessions,
                refusal: self.refusal,
                partition: self.partition,
                ends_sessions: self.ends_sessions,
                gr,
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
        assert_eq!(r.len(), declared(false, false, None).len());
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
        assert!(f.contains(&"judge.latency.wire.ipv6"), "{f:?}");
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
        assert!(f.contains(&"judge.latency.wire.ipv6"), "{f:?}");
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
        assert_eq!(
            failed(&r),
            vec!["judge.latency.wire.ipv4", "judge.latency.wire.ipv6"]
        );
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
        assert_eq!(
            r["judge.latency.wire.ipv4"].detail["superseded_within_limit"],
            1
        );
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
            kind: Kind::Open(None),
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
            kind: Kind::Open(None),
        });
        c.send(30.1, 1, "198.18.0.1/32", Some(&a(1)));
        let f = c.run(2);
        assert!(!f["judge.wire.set.ipv6"].pass);
    }

    /// RFC 4271 §4.2 and §6.5: a session whose close the capture misses
    /// (the cut link dropped it) ended at the latest a negotiated hold time
    /// after the router last heard the speaker on it, so a withdrawal asked
    /// for after that needs no UPDATE. Without the hold times the next
    /// session's start stands in, as before.
    #[test]
    fn a_session_ends_a_hold_time_after_the_router_last_heard_it() {
        let case = |holds: bool| {
            let mut c = good();
            c.ends_sessions = true;
            // The speaker's KEEPALIVEs until it last sent, at 20.1.
            c.keepalives(0, true, 3.0, 19.0, 3.0);
            if holds {
                c.closes.clear();
            }
            c.ask(
                30.0,
                What::Withdraw {
                    prefix: n("198.18.0.1/32"),
                },
            );
            // No close captured; the next session starts at 60.
            c.msgs.push(Msg {
                t: 60.0,
                stream: 1,
                from_speaker: true,
                kind: Kind::Open(None),
            });
            c.send(60.1, 1, "2001:db8:1::/48", Some(&a(2)));
            c.rib.get_mut(&Family::Ipv4).unwrap().routes.clear();
            c
        };
        let run = |c: &Case, hold: Option<u64>| {
            let expected = Expected::fold(&c.ledger);
            let mut msgs = c.msgs.clone();
            msgs.sort_by(|a, b| a.t.total_cmp(&b.t));
            let mut cap = Capture {
                msgs,
                closes: c.closes.clone(),
                ..Capture::default()
            };
            if let Some(h) = hold {
                cap.hold_times.insert((0, true), 90);
                cap.hold_times.insert((0, false), h);
            }
            let filtered = BTreeMap::new();
            judge(&Inputs {
                expected: &expected,
                capture: &cap,
                rib: &c.rib,
                filtered: &filtered,
                latency_limit: 10.0,
                withdraw_limit: 5.0,
                expect_sessions: 2,
                refusal: false,
                partition: false,
                ends_sessions: true,
                gr: None,
            })
            .into_iter()
            .map(|c| (c.id.clone(), c))
            .collect::<BTreeMap<_, _>>()
        };
        let c = case(true);
        // Last speaker message at 20.1, hold min(90, 9) = 9: ended by 29.1,
        // before the withdrawal at 30.
        let r = run(&c, Some(9));
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        // A hold of 90 ends it at 110.1, after the next session's start
        // (60): that stands in, 30 s late.
        assert_eq!(failed(&run(&c, Some(180))), vec!["judge.latency.wire.ipv4"]);
        assert_eq!(failed(&run(&c, None)), vec!["judge.latency.wire.ipv4"]);
    }

    /// The hold-time bound's fixture: `good()`'s session (the speaker last
    /// sent at 20.1) with no close captured unless `close`, a withdrawal of
    /// 198.18.0.1/32 asked at `asked` and never sent, any `extra` speaker
    /// messages on the old connection, and a next session at 60 that leaves
    /// the prefix out. Judged with the router's OPEN offering `hold` (the
    /// speaker's offers 90), or with no Hold Time decoded.
    fn held_case(asked: f64, close: Option<f64>, extra: &[(f64, Kind)]) -> Case {
        let mut c = good();
        c.ends_sessions = true;
        c.keepalives(0, true, 3.0, 19.0, 3.0);
        c.closes.clear();
        if let Some(t) = close {
            c.closes.insert(0, t);
        }
        c.ask(
            asked,
            What::Withdraw {
                prefix: n("198.18.0.1/32"),
            },
        );
        for (t, kind) in extra {
            c.msgs.push(Msg {
                t: *t,
                stream: 0,
                from_speaker: true,
                kind: kind.clone(),
            });
        }
        c.msgs.push(Msg {
            t: 60.0,
            stream: 1,
            from_speaker: true,
            kind: Kind::Open(None),
        });
        c.send(60.1, 1, "2001:db8:1::/48", Some(&a(2)));
        c.rib.get_mut(&Family::Ipv4).unwrap().routes.clear();
        c
    }

    fn judge_held(c: &Case, hold: Option<u64>) -> BTreeMap<String, Check> {
        let expected = Expected::fold(&c.ledger);
        let mut msgs = c.msgs.clone();
        msgs.sort_by(|a, b| a.t.total_cmp(&b.t));
        let mut cap = Capture {
            msgs,
            closes: c.closes.clone(),
            ..Capture::default()
        };
        if let Some(h) = hold {
            cap.hold_times.insert((0, true), 90);
            cap.hold_times.insert((0, false), h);
        }
        let filtered = BTreeMap::new();
        judge(&Inputs {
            expected: &expected,
            capture: &cap,
            rib: &c.rib,
            filtered: &filtered,
            latency_limit: 10.0,
            withdraw_limit: 5.0,
            expect_sessions: 2,
            refusal: false,
            partition: false,
            ends_sessions: c.ends_sessions,
            gr: None,
        })
        .into_iter()
        .map(|c| (c.id.clone(), c))
        .collect()
    }

    fn decided_by(r: &BTreeMap<String, Check>) -> &str {
        r["judge.latency.wire.ipv4"].detail["session_ends"][0]["decided_by"]
            .as_str()
            .unwrap()
    }

    /// Negative control for the hold-time bound: a speaker the router still
    /// heard after the cut (a KEEPALIVE at 40 restarts the router's Hold
    /// Timer, RFC 4271 §8 Event 26) keeps the session up until 49, so a
    /// withdrawal asked at 30 and never sent is late (9 s, the cut's time
    /// excused), though without that KEEPALIVE the session would have
    /// ended at 29.1, before it.
    #[test]
    fn a_speaker_heard_after_the_cut_keeps_its_session_up() {
        let quiet = judge_held(&held_case(30.0, None, &[]), Some(9));
        assert_eq!(failed(&quiet), Vec::<&str>::new(), "{quiet:#?}");
        assert_eq!(decided_by(&quiet), "hold time");
        // The link was cut from 20.5 to 39.5: the speaker's silence is the
        // cut's (`judge.timers` excuses it), and the request at 30, inside
        // it, is timed from 40, when the link carried traffic again.
        let mut c = held_case(30.0, None, &[(40.0, Kind::Keepalive)]);
        c.ask(20.5, What::Link { up: false });
        c.ask(39.5, What::Link { up: true });
        let heard = judge_held(&c, Some(9));
        assert_eq!(
            failed(&heard),
            vec!["judge.latency.wire.ipv4"],
            "{heard:#?}"
        );
        assert_eq!(decided_by(&heard), "hold time");
        assert_eq!(
            heard["judge.latency.wire.ipv4"].detail["session_ends"][0]["end"],
            json!(49.0)
        );
    }

    /// Negative control for the hold-time bound: a withdrawal asked while
    /// the router still held the session (at 15, which ended at 29.1) and
    /// never sent still fails latency with the bound in place: the end
    /// stands in for it only within the withdrawal limit.
    #[test]
    fn a_withdrawal_lost_before_the_hold_time_ran_out_still_fails() {
        let r = judge_held(&held_case(15.0, None, &[]), Some(9));
        assert_eq!(failed(&r), vec!["judge.latency.wire.ipv4"], "{r:#?}");
        assert_eq!(decided_by(&r), "hold time");
        // Within the withdrawal limit of that end, the end stands in, and
        // is counted as doing so.
        let r = judge_held(&held_case(25.0, None, &[]), Some(9));
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        assert_eq!(
            r["judge.latency.session_end.ipv4"].detail["satisfied_by_session_end"],
            json!(1)
        );
    }

    /// Positive control: when the captured RST comes before the hold-time
    /// bound (a late RST that is the true end), the bound changes nothing:
    /// every verdict is the same with the Hold Times decoded and without.
    #[test]
    fn a_close_before_the_hold_time_bound_decides_as_before() {
        for asked in [30.0, 36.0] {
            let c = held_case(asked, Some(40.0), &[]);
            let with = judge_held(&c, Some(90));
            let without = judge_held(&c, None);
            assert_eq!(decided_by(&with), "close");
            assert_eq!(decided_by(&without), "close");
            let verdicts = |r: &BTreeMap<String, Check>| {
                r.values()
                    .map(|c| (c.id.clone(), c.pass, c.reason.clone()))
                    .collect::<Vec<_>>()
            };
            assert_eq!(verdicts(&with), verdicts(&without), "asked at {asked}");
        }
        // At 30 the RST at 40 is 10 s late; at 36, 4 s: within the limit.
        assert_eq!(
            failed(&judge_held(&held_case(30.0, Some(40.0), &[]), Some(90))),
            vec!["judge.latency.wire.ipv4"]
        );
        assert_eq!(
            failed(&judge_held(&held_case(36.0, Some(40.0), &[]), Some(90))),
            Vec::<&str>::new()
        );
    }

    /// A withdrawal the speaker never sends, then a session reset: the new
    /// session leaves the prefix out, so the router and the wire end right,
    /// and only the latency verdict can tell. The reset stands in for the
    /// withdrawal only when it came within the withdrawal limit (5 s here).
    #[test]
    fn a_withdrawal_lost_before_a_reset_fails_latency() {
        let case = |close: Option<f64>, sent: bool| {
            let mut c = good();
            c.ends_sessions = true;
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
                kind: Kind::Open(None),
            });
            c.send(41.1, 1, "2001:db8:1::/48", Some(&a(2)));
            c.rib.get_mut(&Family::Ipv4).unwrap().routes.clear();
            c.run(2)
        };
        // Closed 10 s after the request, no withdrawal sent: lost.
        let r = case(Some(40.0), false);
        assert_eq!(failed(&r), vec!["judge.latency.wire.ipv4"], "{r:#?}");
        // No close in the capture: the next session's start (41 s) stands in.
        assert_eq!(failed(&case(None, false)), vec!["judge.latency.wire.ipv4"]);
        // Closed 2 s after the request: the speaker was within its limit,
        // and the reset is counted as what delivered it.
        let r = case(Some(32.0), false);
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        assert_eq!(
            r["judge.latency.session_end.ipv4"].detail["satisfied_by_session_end"],
            1
        );
        // Sent before the reset: delivered by the UPDATE.
        let r = case(Some(40.0), true);
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        assert_eq!(
            r["judge.latency.session_end.ipv4"].detail["satisfied_by_session_end"],
            0
        );
    }

    /// #606's counterexample, from an independent review: Hold Time 30 s,
    /// withdrawal limit 1 s. The speaker last sends at 0, so the router's
    /// Hold Timer ends the session at 30 (RFC 4271 §6.5); a withdrawal is
    /// asked at 29.5 and never sent. The judge of #605 let the inferred end
    /// stand in for it, 0.5 s later, and passed the run.
    ///
    /// The route did leave the router at 30, but ironbgpd sent nothing: the
    /// session ended because the speaker went silent on a working link, a
    /// KeepaliveTimer failure (§4.4: KEEPALIVEs "often enough not to cause
    /// the Hold Timer to expire"), which `judge.timers` fails. Where the
    /// scenario does not end sessions on purpose, the end may not stand in
    /// for the withdrawal either (`judge.latency.session_end`). And nothing
    /// counts it as delivered on the wire.
    fn counterexample(silent: bool, cut: bool) -> Case {
        let mut c = Case::new();
        c.msgs.clear();
        c.limits = (10.0, 1.0);
        for (stream, t) in [(0, -1.0), (1, 60.0)] {
            for sp in [true, false] {
                c.msgs.push(Msg {
                    t,
                    stream,
                    from_speaker: sp,
                    kind: Kind::Open(None),
                });
                c.holds.insert((stream, sp), 30);
            }
        }
        for p in ["198.18.0.1/32", "198.18.0.2/32"] {
            c.ask(
                -0.5,
                What::Announce {
                    prefix: n(p),
                    attrs: a(1),
                },
            );
            c.send(0.0, 0, p, Some(&a(1)));
        }
        if !silent {
            // The KEEPALIVEs of a speaker that is not silent (§10: a third
            // of the Hold Time), to the cut.
            c.keepalives(0, true, 10.0, 20.0, 10.0);
        }
        if cut {
            // The link cut from 20.5 to 59: nothing crosses it, and both
            // Hold Timers run out inside it.
            c.ask(20.5, What::Link { up: false });
        }
        // The router keeps talking until its Hold Timer expires at 30 (a
        // NOTIFICATION; RFC 4271 §6.5), unless the link is cut by then.
        let router_until = if cut { 20.0 } else { 29.0 };
        c.keepalives(0, false, 9.0, router_until, 10.0);
        if !cut {
            c.msgs.push(Msg {
                t: 30.0,
                stream: 0,
                from_speaker: false,
                kind: Kind::Notification,
            });
        }
        c.ask(
            29.5,
            What::Withdraw {
                prefix: n("198.18.0.1/32"),
            },
        );
        if cut {
            c.ask(59.0, What::Link { up: true });
        }
        // The next session leaves the withdrawn prefix out.
        c.send(60.1, 1, "198.18.0.2/32", Some(&a(1)));
        c.keepalives(1, true, 70.0, 90.0, 10.0);
        c.keepalives(1, false, 70.0, 90.0, 10.0);
        c.hold("198.18.0.2/32", &a(1));
        c
    }

    #[test]
    fn the_counterexample_a_withdrawal_never_sent_before_an_inferred_expiry_is_not_delivered() {
        // As #606 describes it: the speaker silent, in a scenario that does
        // not end sessions on purpose (the session count is as expected,
        // so `judge.sessions` cannot tell).
        let r = counterexample(true, false).run(2);
        assert_eq!(
            failed(&r),
            vec!["judge.latency.session_end.ipv4", "judge.timers"],
            "{r:#?}"
        );
        assert!(
            r["judge.latency.session_end.ipv4"]
                .reason
                .contains("does not end sessions on purpose"),
            "{r:#?}"
        );
        assert_eq!(
            r["judge.latency.wire.ipv4"].detail["satisfied_by_session_end"],
            1
        );
        assert_eq!(
            r["judge.latency.session_end.ipv4"].detail["time_inferred_from_hold_time"],
            1
        );
        // In a scenario that does end sessions, the speaker's silence on a
        // working link still fails.
        let mut c = counterexample(true, false);
        c.ends_sessions = true;
        assert_eq!(failed(&c.run(2)), vec!["judge.timers"]);
        // Positive control, `partition-long` as it should go: the speaker
        // keeps its KEEPALIVEs until the cut, the router's Hold Timer runs
        // out inside it, and the withdrawal asked inside it cannot cross:
        // the session's end stands in for it, confirmed by the router's
        // table read on the next session, and is counted as such, not as an
        // UPDATE on the wire.
        let mut c = counterexample(false, true);
        c.ends_sessions = true;
        let r = c.run(2);
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        assert_eq!(
            r["judge.latency.session_end.ipv4"].detail["satisfied_by_session_end"],
            1
        );
        assert_eq!(
            r["judge.latency.wire.ipv4"].detail["withdraw_max_s"],
            Value::Null
        );
    }

    /// #606 negative control 2: the speaker keeps its session Established
    /// past its own Hold Timer's expiry. The router sends nothing after 22
    /// on a working link, so a Hold Time of 9 s runs out at the speaker by
    /// 31 (RFC 4271 §6.5, §8 Event 10: NOTIFICATION, then drop the
    /// connection); it goes on sending KEEPALIVEs. A speaker that sends a
    /// NOTIFICATION at its expiry and stops passes; the same silence inside
    /// a link cut cannot be judged from the capture, and the verdict says
    /// so rather than passing it as proven.
    #[test]
    fn a_speaker_that_outlives_its_own_hold_time_fails_timers() {
        let case = |kept: bool| {
            let mut c = good();
            for sp in [true, false] {
                c.holds.insert((0, sp), 9);
            }
            c.keepalives(0, false, 1.0, 22.0, 3.0);
            if kept {
                c.keepalives(0, true, 3.0, 50.0, 3.0);
            } else {
                c.keepalives(0, true, 3.0, 30.0, 3.0);
                c.msgs.push(Msg {
                    t: 31.05,
                    stream: 0,
                    from_speaker: true,
                    kind: Kind::Notification,
                });
            }
            c
        };
        let r = case(true).run(1);
        assert!(failed(&r).contains(&"judge.timers"), "{r:#?}");
        assert!(r["judge.timers"].reason.contains("Hold Time"), "{r:#?}");
        assert_eq!(r["judge.timers"].detail["speaker_hold_expiries_judged"], 1);
        let r = case(false).run(1);
        assert!(!failed(&r).contains(&"judge.timers"), "{r:#?}");
        assert_eq!(r["judge.timers"].detail["speaker_hold_expiries_judged"], 1);
        // Inside a cut: the router's silence is the cut's.
        let mut c = good();
        for sp in [true, false] {
            c.holds.insert((0, sp), 9);
        }
        c.keepalives(0, false, 1.0, 10.0, 3.0);
        c.keepalives(0, true, 3.0, 9.0, 3.0);
        c.ask(10.5, What::Link { up: false });
        c.ask(39.0, What::Link { up: true });
        c.keepalives(0, true, 40.0, 40.0, 1.0);
        c.keepalives(0, false, 40.5, 40.5, 1.0);
        let r = c.run(1);
        assert!(!failed(&r).contains(&"judge.timers"), "{r:#?}");
        assert_eq!(r["judge.timers"].detail["speaker_hold_expiries_judged"], 0);
        assert!(
            r["judge.timers"].detail["speaker_hold_timer"]
                .as_str()
                .unwrap()
                .starts_with("unproven"),
            "{r:#?}"
        );
        assert_eq!(
            r["judge.timers"].detail["speaker_hold_expiries_unjudged"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    /// #606 negative control 3: the speaker drops the session instead of
    /// withdrawing, on a healthy link. The route leaves the router with
    /// the session, and the next session leaves it out, so every end state
    /// is right. In a scenario that does not end sessions on purpose the
    /// end may not stand in for the withdrawal, whatever the session count
    /// says; in one that does, the extra session fails the count.
    #[test]
    fn a_session_dropped_instead_of_a_withdrawal_fails() {
        let case = |ends_sessions: bool| {
            let mut c = good();
            c.ends_sessions = ends_sessions;
            c.ask(
                30.0,
                What::Withdraw {
                    prefix: n("198.18.0.1/32"),
                },
            );
            c.closes.insert(0, 30.2);
            c.msgs.push(Msg {
                t: 31.0,
                stream: 1,
                from_speaker: true,
                kind: Kind::Open(None),
            });
            c.send(31.1, 1, "2001:db8:1::/48", Some(&a(2)));
            c.rib.get_mut(&Family::Ipv4).unwrap().routes.clear();
            c
        };
        let r = case(false).run(1);
        assert_eq!(
            failed(&r),
            vec!["judge.latency.session_end.ipv4", "judge.sessions"],
            "{r:#?}"
        );
        // The session count alone is not what catches it.
        let r = case(false).run(2);
        assert_eq!(failed(&r), vec!["judge.latency.session_end.ipv4"], "{r:#?}");
        // A scenario that ends sessions, but not this one.
        let r = case(true).run(1);
        assert_eq!(failed(&r), vec!["judge.sessions"], "{r:#?}");
        // Control: the reset the scenario made.
        let r = case(true).run(2);
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
    }

    /// #606 negative control 4: the router has not consumed what the
    /// capture shows it was sent (capture time is not receipt time). The
    /// withdrawal's UPDATE is on the wire in time, so `judge.latency.wire`,
    /// which measures the capture, passes; the router's table, read after,
    /// still holds the route, which the receiver's verdicts fail. A
    /// session's end that stands in for a withdrawal is confirmed by the
    /// same read, and fails when the router still holds the route.
    #[test]
    fn a_router_that_has_not_consumed_the_capture_fails_the_receivers_verdicts() {
        let mut c = good();
        c.hold("198.18.0.2/32", &a(1));
        let r = c.run(1);
        assert_eq!(
            failed(&r),
            vec!["judge.last_intent.ipv4", "judge.rib.set.ipv4"],
            "{r:#?}"
        );
        // The session's end: a reset 2 s after the request, the route still
        // in the router's table when read on the next session.
        let reset = |still_held: bool| {
            let mut c = good();
            c.ends_sessions = true;
            c.ask(
                30.0,
                What::Withdraw {
                    prefix: n("198.18.0.1/32"),
                },
            );
            c.closes.insert(0, 32.0);
            c.msgs.push(Msg {
                t: 41.0,
                stream: 1,
                from_speaker: true,
                kind: Kind::Open(None),
            });
            c.send(41.1, 1, "2001:db8:1::/48", Some(&a(2)));
            if !still_held {
                c.rib
                    .get_mut(&Family::Ipv4)
                    .unwrap()
                    .routes
                    .remove(&n("198.18.0.1/32"));
            }
            c.run(2)
        };
        assert_eq!(failed(&reset(false)), Vec::<&str>::new());
        let r = reset(true);
        assert_eq!(
            failed(&r),
            vec![
                "judge.last_intent.ipv4",
                "judge.latency.session_end.ipv4",
                "judge.rib.set.ipv4"
            ],
            "{r:#?}"
        );
        assert!(
            r["judge.latency.session_end.ipv4"]
                .reason
                .contains("still held it"),
            "{r:#?}"
        );
    }

    /// The rule for a session's end, against a model written from #606
    /// rather than from the code, over a grid: a withdrawal of
    /// 198.18.0.1/32 asked at `t`, sent at `sent` or never, the session
    /// closed at 40 and the next one at 45, a 5 s limit, in a scenario that
    /// ends sessions on purpose or not, and the prefix announced again at
    /// 70 (and withdrawn again at 80) or not.
    ///
    /// The model: an UPDATE within the limit is delivered on the wire. Else
    /// the session's end, if it came within the limit of the request (or
    /// before it), satisfied it, which `latency.session_end` accepts only
    /// on purpose and when the router's table, read at the end, is seen
    /// without the route while the request is still in force (nothing
    /// replaced it). Anything else is late on the wire.
    #[test]
    fn a_session_end_stands_in_only_as_the_model_says() {
        let mut judged = 0;
        for t in [30.0, 34.0, 34.9, 35.1, 39.0, 40.0, 41.0, 44.0] {
            for sent in [None, Some(1.0), Some(5.5)] {
                if sent.is_some_and(|d: f64| t + d >= 40.0) {
                    continue;
                }
                for on_purpose in [false, true] {
                    // 0: never replaced; 1: announced again at 70; 2: and
                    // withdrawn again at 80, so the read at the end shows
                    // the prefix absent, but not the absence 1 replaced.
                    for replaced in [0, 1, 2] {
                        let mut c = good();
                        c.ends_sessions = on_purpose;
                        c.ask(
                            t,
                            What::Withdraw {
                                prefix: n("198.18.0.1/32"),
                            },
                        );
                        if let Some(d) = sent {
                            c.send(t + d, 0, "198.18.0.1/32", None);
                        }
                        c.closes.insert(0, 40.0);
                        c.msgs.push(Msg {
                            t: 45.0,
                            stream: 1,
                            from_speaker: true,
                            kind: Kind::Open(None),
                        });
                        c.send(45.1, 1, "2001:db8:1::/48", Some(&a(2)));
                        c.rib.get_mut(&Family::Ipv4).unwrap().routes.clear();
                        if replaced > 0 {
                            c.ask(
                                70.0,
                                What::Announce {
                                    prefix: n("198.18.0.1/32"),
                                    attrs: a(1),
                                },
                            );
                            c.send(70.1, 1, "198.18.0.1/32", Some(&a(1)));
                        }
                        if replaced == 1 {
                            c.hold("198.18.0.1/32", &a(1));
                        }
                        if replaced == 2 {
                            c.ask(
                                80.0,
                                What::Withdraw {
                                    prefix: n("198.18.0.1/32"),
                                },
                            );
                            c.send(80.1, 1, "198.18.0.1/32", None);
                        }
                        let r = c.run(2);
                        let on_wire = sent.is_some_and(|d| d <= 5.0);
                        let by_end = !on_wire && 40.0 - t <= 5.0;
                        let want_wire = on_wire || by_end;
                        let want_end = !by_end || (on_purpose && replaced == 0);
                        let why = format!(
                            "asked {t}, sent {sent:?}, on purpose {on_purpose}, replaced {replaced}: {r:#?}"
                        );
                        assert_eq!(r["judge.latency.wire.ipv4"].pass, want_wire, "{why}");
                        assert_eq!(r["judge.latency.session_end.ipv4"].pass, want_end, "{why}");
                        assert_eq!(
                            r["judge.latency.wire.ipv4"].detail["satisfied_by_session_end"],
                            u64::from(by_end),
                            "{why}"
                        );
                        judged += 1;
                    }
                }
            }
        }
        assert!(judged > 50, "{judged}");
    }

    /// Session continuity without a close in the capture: `partition-short`
    /// must keep its session. A cut longer than the Hold Time leaves the
    /// router without a message from the speaker for that long, so its Hold
    /// Timer ended the session (RFC 4271 §6.5), though the cut kept the
    /// close out of the capture and no new session followed: the
    /// `partition-overrun` defect, judged from the capture alone.
    #[test]
    fn a_last_session_silent_for_its_hold_time_fails_sessions() {
        let case = |cut_until: f64| {
            let mut c = good();
            c.partition = true;
            for sp in [true, false] {
                c.holds.insert((0, sp), 9);
            }
            c.keepalives(0, true, 3.0, 21.0, 3.0);
            c.keepalives(0, false, 3.0, 21.0, 3.0);
            c.ask(21.5, What::Link { up: false });
            c.ask(
                22.0,
                What::Withdraw {
                    prefix: n("2001:db8:1::/48"),
                },
            );
            c.ask(cut_until, What::Link { up: true });
            c.send(cut_until + 0.5, 0, "2001:db8:1::/48", None);
            c.keepalives(0, true, cut_until + 1.0, cut_until + 10.0, 3.0);
            c.keepalives(0, false, cut_until + 1.0, cut_until + 10.0, 3.0);
            c.rib.get_mut(&Family::Ipv6).unwrap().routes.clear();
            c.run(1)
        };
        let r = case(23.0);
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        let r = case(40.0);
        assert_eq!(failed(&r), vec!["judge.sessions"], "{r:#?}");
        assert!(r["judge.sessions"].reason.contains("Hold Time"), "{r:#?}");
    }

    /// A session that ended before a route was announced (XRd can reset a
    /// session it has just established while it finishes booting, and the
    /// run counts it) takes nothing from the router: a later withdrawal of
    /// a prefix never announced needs no UPDATE and no session's end, in a
    /// scenario that ends no session on purpose.
    #[test]
    fn a_session_end_before_a_route_was_announced_takes_nothing() {
        let mut c = Case::new();
        c.msgs.push(Msg {
            t: 0.6,
            stream: 0,
            from_speaker: true,
            kind: Kind::EndOfRib(Family::Ipv4),
        });
        c.closes.insert(0, 1.0);
        c.msgs.push(Msg {
            t: 2.0,
            stream: 1,
            from_speaker: true,
            kind: Kind::Open(None),
        });
        c.ask(
            3.0,
            What::Announce {
                prefix: n("198.18.0.1/32"),
                attrs: a(1),
            },
        );
        c.send(3.1, 1, "198.18.0.1/32", Some(&a(1)));
        c.ask(
            5.0,
            What::Withdraw {
                prefix: n("198.18.0.9/32"),
            },
        );
        c.hold("198.18.0.1/32", &a(1));
        let r = c.run(2);
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        assert_eq!(
            r["judge.latency.session_end.ipv4"].detail["satisfied_by_session_end"],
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
            f.contains(&"judge.latency.wire.ipv4"),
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

    /// The time the lab held the replay to read the router is not the
    /// speaker's: a withdrawal delivered 13 s after it was asked for, 10 s
    /// of it in such a pause, is 3 s late for a 5 s limit. Control: the
    /// same delivery with no pause recorded is 13 s and fails.
    #[test]
    fn the_time_the_lab_held_the_replay_is_not_counted_against_the_speaker() {
        let case = |paused: bool| {
            let mut c = good();
            c.ask(
                31.0,
                What::Withdraw {
                    prefix: n("198.18.0.1/32"),
                },
            );
            if paused {
                c.ask(42.0, What::Paused { since: 32.0 });
            }
            c.send(44.0, 0, "198.18.0.1/32", None);
            c.rib.get_mut(&Family::Ipv4).unwrap().routes.clear();
            c.run(1)
        };
        let r = case(true);
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        let r = case(false);
        assert_eq!(failed(&r), vec!["judge.latency.wire.ipv4"], "{r:#?}");
    }

    /// The router is read while the link is cut (`partition-long`), so that
    /// pause lies inside the cut and excuses nothing more: a withdrawal the
    /// speaker held for 6 s after the link carried traffic again is late for
    /// a 5 s limit, pause or no pause.
    #[test]
    fn a_pause_inside_a_link_cut_is_not_excused_twice() {
        let mut c = partitioned(true, 64.0);
        keepalive(&mut c, 58.0);
        c.ask(48.0, What::Paused { since: 40.0 });
        let r = c.run(1);
        assert_eq!(failed(&r), vec!["judge.latency.wire.ipv4"], "{r:#?}");
    }

    /// A controller that waits to replay is no reason for the speaker to stop
    /// sending KEEPALIVEs: #606's silent speaker still fails `judge.timers`
    /// when the lab held the replay for most of its silence.
    #[test]
    fn a_held_replay_does_not_excuse_missing_keepalives() {
        let mut c = counterexample(true, false);
        c.ask(29.0, What::Paused { since: 5.0 });
        let r = c.run(2);
        assert!(failed(&r).contains(&"judge.timers"), "{r:#?}");
    }

    #[test]
    fn overlapping_waits_are_counted_once() {
        let within = |i: &[(f64, f64)], a, b| seconds_within(i, a, b);
        // Nested, partly overlapping, apart, touching, out of order.
        assert_eq!(within(&[(2.0, 8.0), (3.0, 5.0)], 0.0, 10.0), 6.0);
        assert_eq!(within(&[(2.0, 5.0), (4.0, 8.0)], 0.0, 10.0), 6.0);
        assert_eq!(within(&[(6.0, 8.0), (1.0, 2.0)], 0.0, 10.0), 3.0);
        assert_eq!(within(&[(1.0, 2.0), (2.0, 3.0)], 0.0, 10.0), 2.0);
        // Only what lies in the window counts; an open cut never ends.
        assert_eq!(within(&[(2.0, f64::INFINITY)], 4.0, 10.0), 6.0);
        assert_eq!(within(&[(2.0, 3.0)], 4.0, 10.0), 0.0);
        assert_eq!(within(&[], 4.0, 10.0), 0.0);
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
        assert_eq!(failed(&r), vec!["judge.latency.wire.ipv4"], "{r:#?}");
        // Control: no cut recorded, so nothing is excused.
        let r = partitioned(false, 58.0).run(1);
        assert_eq!(
            failed(&r),
            vec!["judge.latency.wire.ipv4", "judge.partition"],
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
        assert_eq!(failed(&r), vec!["judge.latency.wire.ipv4"], "{r:#?}");
        assert!(
            r["judge.latency.wire.ipv4"].reason.contains("never"),
            "{r:#?}"
        );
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

    // ---- Graceful Restart (`--graceful-restart`) ----

    fn gr_cap(r: bool, n: bool, f: bool) -> GrCap {
        GrCap {
            restart: r,
            notification: n,
            time: 120,
            afs: vec![(1, 1, f), (2, 1, f)],
        }
    }

    /// A speaker restart with Graceful Restart, worked by hand from RFC
    /// 4724 and the ADRs. Process 1 starts at 0 and completes its (empty)
    /// replay at 0.2; session 0 (OPENs at 0.5, R = 0 on a first start, F = 1
    /// after `CompleteReplay`, ADR-073's amendment) carries the table and
    /// End-of-RIB. The speaker is killed at 30 (the router retains, §4.2);
    /// the controller withdraws 198.18.0.2/32 at 31 while it is down;
    /// process 2 starts at 31.5 and completes its replay at 33; session 1
    /// (OPENs at 33.5: R = 1 after a restart, F = 1) resends the other two
    /// routes and End-of-RIB at 33.7, which takes the withdrawn one away.
    struct GrFix {
        c: Case,
        starts: Vec<f64>,
        replays: Vec<(f64, String)>,
        reset: Reset,
        replay_f: bool,
        reads: Vec<(f64, BTreeMap<Family, Rib>)>,
        reconcile: bool,
        /// `judge.gr.replay_margin` judged (all but `slow-replay`).
        margin: bool,
    }

    impl GrFix {
        fn new() -> Self {
            let mut c = Case::new();
            c.ends_sessions = true;
            c.msgs.clear();
            let open = |t: f64, stream: u64, sp: bool, g: GrCap| Msg {
                t,
                stream,
                from_speaker: sp,
                kind: Kind::Open(Some(g)),
            };
            let eor = |t: f64, stream: u64, f: Family| Msg {
                t,
                stream,
                from_speaker: true,
                kind: Kind::EndOfRib(f),
            };
            c.msgs.push(open(0.5, 0, true, gr_cap(false, true, true)));
            c.msgs.push(open(0.5, 0, false, gr_cap(false, true, false)));
            c.msgs.push(eor(0.6, 0, Family::Ipv4));
            c.msgs.push(eor(0.6, 0, Family::Ipv6));
            for (p, fam) in [
                ("198.18.0.1/32", Family::Ipv4),
                ("198.18.0.2/32", Family::Ipv4),
                ("2001:db8:1::/48", Family::Ipv6),
            ] {
                let _ = fam;
                c.ask(
                    1.0,
                    What::Announce {
                        prefix: n(p),
                        attrs: a(1),
                    },
                );
                c.send(1.1, 0, p, Some(&a(1)));
            }
            c.closes.insert(0, 30.0);
            c.ask(
                31.0,
                What::Withdraw {
                    prefix: n("198.18.0.2/32"),
                },
            );
            c.msgs.push(open(33.5, 1, true, gr_cap(true, true, true)));
            c.msgs
                .push(open(33.5, 1, false, gr_cap(false, true, false)));
            c.send(33.6, 1, "198.18.0.1/32", Some(&a(1)));
            c.send(33.6, 1, "2001:db8:1::/48", Some(&a(1)));
            c.msgs.push(eor(33.7, 1, Family::Ipv4));
            c.msgs.push(eor(33.7, 1, Family::Ipv6));
            c.hold("198.18.0.1/32", &a(1));
            c.hold("2001:db8:1::/48", &a(1));
            // While down, the router held session 0's routes, stale.
            let mut read = BTreeMap::new();
            for f in Family::ALL {
                read.insert(f, Rib::default());
            }
            for p in ["198.18.0.1/32", "198.18.0.2/32", "2001:db8:1::/48"] {
                let p = n(p);
                let rib = read.get_mut(&p.family()).unwrap();
                rib.routes
                    .insert(p, super::super::model::peer_route(p.family(), &a(1)));
                rib.stale.insert(p);
            }
            GrFix {
                c,
                starts: vec![0.0, 31.5],
                replays: vec![(0.2, "Released".into()), (33.0, "Released".into())],
                reset: Reset::SpeakerRestart,
                replay_f: true,
                reads: vec![(32.0, read)],
                reconcile: false,
                margin: true,
            }
        }

        fn run(&self) -> BTreeMap<String, Check> {
            self.c.run_with(
                2,
                Some(Gr {
                    restart_time: 120,
                    starts: &self.starts,
                    replays: &self.replays,
                    reset: self.reset,
                    replay_f: self.replay_f,
                    outage_reads: &self.reads,
                    reconcile: self.reconcile,
                    replay_timeout: 60,
                    replay_margin: self.margin,
                }),
            )
        }

        /// The speaker's OPEN of `stream`.
        fn open(&mut self, stream: u64) -> &mut GrCap {
            self.c
                .msgs
                .iter_mut()
                .find_map(|m| match &mut m.kind {
                    Kind::Open(Some(g)) if m.stream == stream && m.from_speaker => Some(g),
                    _ => None,
                })
                .unwrap()
        }

        fn drop_eor(&mut self, stream: u64, f: Family) {
            self.c
                .msgs
                .retain(|m| !(m.stream == stream && matches!(m.kind, Kind::EndOfRib(e) if e == f)));
        }
    }

    #[test]
    fn a_graceful_speaker_restart_passes_every_verdict() {
        let r = GrFix::new().run();
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        for v in [
            "judge.gr.open",
            "judge.gr.eor.ipv4",
            "judge.gr.retained.ipv4",
        ] {
            assert!(r.contains_key(v), "{v} not judged");
        }
        // The withdrawal made while the speaker was down was taken away by
        // End-of-RIB, 2.7 s after it was asked for, and counted.
        assert_eq!(
            r["judge.latency.session_end.ipv4"].detail["satisfied_by_session_end"],
            1
        );
    }

    // ---- Stale retention in the churn model (ADR-103, #703) ----

    /// `judge.churn` alone, with the stale model (`stale_at_start`) or with
    /// every session starting empty, as before it: the negative control.
    fn churn_of(g: &GrFix, f: Family, stale_model: bool) -> Check {
        let expected = Expected::fold(&g.c.ledger);
        let mut msgs = g.c.msgs.clone();
        msgs.sort_by(|a, b| a.t.total_cmp(&b.t));
        let cap = Capture {
            msgs,
            closes: g.c.closes.clone(),
            hold_times: g.c.holds.clone(),
            ..Capture::default()
        };
        let inp = Inputs {
            expected: &expected,
            capture: &cap,
            rib: &g.c.rib,
            filtered: &g.c.filtered,
            latency_limit: g.c.limits.0,
            withdraw_limit: g.c.limits.1,
            expect_sessions: 2,
            refusal: false,
            partition: false,
            ends_sessions: true,
            gr: Some(Gr {
                restart_time: 120,
                starts: &g.starts,
                replays: &g.replays,
                reset: g.reset,
                replay_f: g.replay_f,
                outage_reads: &g.reads,
                reconcile: g.reconcile,
                replay_timeout: 60,
                replay_margin: g.margin,
            }),
        };
        let w = wire(&cap);
        let stale = if stale_model {
            let opens = first_opens(&cap);
            let ends = session_ends(&cap, &w, &cap.sessions());
            stale_at_start(&inp, &w, &opens, &ends, f)
        } else {
            BTreeMap::new()
        };
        churn(&inp, &w, f, &stale)
    }

    /// RFC 4724 §4.2 ("MUST retain ... and MUST mark them as stale"; "MUST
    /// replace the stale routes by the routing updates received") and RFC
    /// 4271 §9 (a withdrawn route "SHALL be removed from the Adj-RIB-In"):
    /// the new session withdraws a route the router holds stale from the
    /// old one, before End-of-RIB. That changes what the router holds, so
    /// it is no duplicate. The lab run on #721 at 500,000 routes failed
    /// `judge.churn` on exactly this (5 IPv4, 9 IPv6 "duplicate ...
    /// absent"); with every session starting empty the model reproduces it.
    #[test]
    fn a_withdrawal_of_a_route_held_stale_is_no_duplicate() {
        let mut g = GrFix::new();
        g.c.send(33.6, 1, "198.18.0.2/32", None);
        let r = g.run();
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        let d = &r["judge.churn.ipv4"].detail;
        assert_eq!(d["withdrawals_of_stale_routes"], 1, "{d:#}");
        assert_eq!(d["duplicates"], 0);
        // Delivered by the UPDATE now, not by End-of-RIB.
        assert_eq!(
            r["judge.latency.session_end.ipv4"].detail["satisfied_by_session_end"],
            0
        );
        // Negative control: the model without stale retention.
        let c = churn_of(&g, Family::Ipv4, false);
        assert!(!c.pass, "{c:#?}");
        assert_eq!(c.detail["duplicates"], 1);
        assert!(c.reason.contains("duplicate 198.18.0.2/32"), "{}", c.reason);
        assert!(churn_of(&g, Family::Ipv4, true).pass);
    }

    /// A withdrawal is still a duplicate where the router holds no stale
    /// copy: after the family's End-of-RIB removed it (§4.2: "MUST
    /// immediately remove any routes ... still marked as stale"); for a
    /// prefix the old session never announced; after an OPEN with the
    /// Forwarding State bit clear (§4.2: "MUST immediately remove all the
    /// stale routes"); after a session end the router does not retain
    /// through (a Hard Reset, RFC 8538 §3.2); and when the session came back
    /// after the Restart Time (§4.2: "MUST delete all the stale routes").
    #[test]
    fn a_withdrawal_with_no_stale_copy_is_still_a_duplicate() {
        let dup = |g: &GrFix| {
            let c = churn_of(g, Family::Ipv4, true);
            assert!(!c.pass, "{c:#?}");
            assert_eq!(c.detail["duplicates"], 1, "{c:#?}");
            assert_eq!(c.detail["withdrawals_of_stale_routes"], 0, "{c:#?}");
        };
        // After End-of-RIB (33.7).
        let mut g = GrFix::new();
        g.c.send(33.8, 1, "198.18.0.2/32", None);
        dup(&g);
        // In the same frame as End-of-RIB, after it: the capture's order
        // decides, not the time.
        let mut g = GrFix::new();
        g.c.send(33.7, 1, "198.18.0.2/32", None);
        dup(&g);
        // Before it, in the same frame, it removes the stale route.
        let mut g = GrFix::new();
        let at =
            g.c.msgs
                .iter()
                .position(|m| m.stream == 1 && matches!(m.kind, Kind::EndOfRib(Family::Ipv4)))
                .unwrap();
        g.c.msgs.insert(
            at,
            Msg {
                t: 33.7,
                stream: 1,
                from_speaker: true,
                kind: Kind::Update {
                    withdrawn: vec![n("198.18.0.2/32")],
                    announced: vec![],
                },
            },
        );
        assert!(churn_of(&g, Family::Ipv4, true).pass);
        // Never announced by the old session.
        let mut g = GrFix::new();
        g.c.ask(
            31.0,
            What::Withdraw {
                prefix: n("198.18.0.9/32"),
            },
        );
        g.c.send(33.6, 1, "198.18.0.9/32", None);
        dup(&g);
        // F clear on the new OPEN.
        let mut g = GrFix::new();
        g.open(1).afs = vec![(1, 1, false), (2, 1, false)];
        g.c.send(33.6, 1, "198.18.0.2/32", None);
        dup(&g);
        // A stop the router does not retain through.
        let mut g = GrFix::new();
        g.reset = Reset::SpeakerWithdraw;
        g.c.send(33.6, 1, "198.18.0.2/32", None);
        dup(&g);
        // Back after the Restart Time (120 s): the new session at 160.
        let mut g = GrFix::new();
        for m in &mut g.c.msgs {
            if m.stream == 1 {
                m.t += 126.5;
            }
        }
        g.c.send(160.1, 1, "198.18.0.2/32", None);
        dup(&g);
    }

    /// RFC 8538 §4.1: a route still stale when the next session ends again
    /// is kept only where the "N" bit was exchanged ("If the "N" bit has not
    /// been exchanged with the peer, then ... a route (from the peer)
    /// previously marked as stale MUST be deleted"). Session 1 ends before
    /// its End-of-RIB and sends nothing for 198.18.0.2/32; session 2
    /// withdraws it.
    #[test]
    fn a_stale_route_outlives_a_second_restart_only_with_the_n_bit() {
        let three = |n_bit: bool| {
            let mut g = GrFix::new();
            g.drop_eor(1, Family::Ipv4);
            g.c.closes.insert(1, 40.0);
            for m in &mut g.c.msgs {
                if m.stream == 1
                    && let Kind::Open(Some(cap)) = &mut m.kind
                {
                    cap.notification = n_bit;
                }
            }
            for (sp, cap) in [
                (true, gr_cap(true, true, true)),
                (false, gr_cap(false, true, false)),
            ] {
                g.c.msgs.push(Msg {
                    t: 41.0,
                    stream: 2,
                    from_speaker: sp,
                    kind: Kind::Open(Some(cap)),
                });
            }
            g.c.send(41.1, 2, "198.18.0.2/32", None);
            g
        };
        let c = churn_of(&three(true), Family::Ipv4, true);
        assert!(c.pass, "{c:#?}");
        assert_eq!(c.detail["withdrawals_of_stale_routes"], 1);
        let c = churn_of(&three(false), Family::Ipv4, true);
        assert_eq!(c.detail["duplicates"], 1, "{c:#?}");
    }

    // ---- Removals the controller never told the daemon (ADR-103) ----

    /// Marks the withdrawal of `p` as decided without telling the daemon
    /// (`Driver::decide`).
    fn untold(c: &mut Case, p: &str) {
        let seq = c
            .ledger
            .iter()
            .rev()
            .find(|e| matches!(&e.what, What::Withdraw { prefix } if *prefix == n(p)))
            .unwrap()
            .seq;
        let t = c.ledger.iter().find(|e| e.seq == seq).unwrap().t;
        c.ask(
            t,
            What::Untold {
                seqs: vec![[seq, seq]],
            },
        );
    }

    /// ADR-103, "What a controller that only replays gets": a removal
    /// decided while the session was down, never told to the new process,
    /// waits for the next session's End-of-RIB (RFC 4724 §4.2). It is
    /// judged against that End-of-RIB, due by the session's start and the
    /// announcement limit, not against the withdrawal limit. Without the
    /// mark, the same run fails the withdrawal limit, as the lab's
    /// `speaker-outage` at 500,000 routes did.
    #[test]
    fn a_removal_left_to_end_of_rib_is_judged_against_it() {
        let tight = |g: &mut GrFix| g.c.limits = (10.0, 1.0);
        // End-of-RIB 2.7 s after the decision, past a 1 s withdrawal limit.
        let mut g = GrFix::new();
        tight(&mut g);
        assert_eq!(failed(&g.run()), vec!["judge.latency.wire.ipv4"]);
        untold(&mut g.c, "198.18.0.2/32");
        let r = g.run();
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        let d = &r["judge.latency.wire.ipv4"].detail;
        assert_eq!(d["left_to_end_of_rib"], 1, "{d:#}");
        assert_eq!(
            r["judge.latency.session_end.ipv4"].detail["satisfied_by_session_end"],
            1
        );
        // Not in the daemon's percentiles.
        assert_eq!(d["withdraw_max_s"], Value::Null, "{d:#}");
        // Bounded: End-of-RIB past the session's start (33.5) and the
        // announcement limit (10 s) fails.
        for m in &mut g.c.msgs {
            if m.stream == 1 && matches!(m.kind, Kind::EndOfRib(Family::Ipv4)) {
                m.t = 44.0;
            }
        }
        let r = g.run();
        assert!(failed(&r).contains(&"judge.latency.wire.ipv4"), "{r:#?}");
        assert!(
            r["judge.latency.wire.ipv4"]
                .reason
                .contains("left to End-of-RIB: due by 43.500"),
            "{}",
            r["judge.latency.wire.ipv4"].reason
        );
        // A decision made while a session was up is no such removal.
        let mut g = GrFix::new();
        tight(&mut g);
        g.c.ask(
            20.0,
            What::Withdraw {
                prefix: n("198.18.0.1/32"),
            },
        );
        untold(&mut g.c, "198.18.0.1/32");
        g.c.ledger.retain(
            |e| !matches!(&e.what, What::Withdraw { prefix } if *prefix == n("198.18.0.2/32")),
        );
        g.c.send(25.0, 0, "198.18.0.1/32", None);
        g.c.rib.get_mut(&Family::Ipv4).unwrap().routes.clear();
        let r = g.run();
        assert!(failed(&r).contains(&"judge.latency.wire.ipv4"), "{r:#?}");
        assert_eq!(r["judge.latency.wire.ipv4"].detail["left_to_end_of_rib"], 0);
    }

    /// A removal left to End-of-RIB that the controller replaces before that
    /// End-of-RIB (the prefix wanted again) need not appear: the router
    /// never had to be without it.
    #[test]
    fn a_removal_left_to_end_of_rib_replaced_before_it_need_not_appear() {
        let mut g = GrFix::new();
        untold(&mut g.c, "198.18.0.2/32");
        g.c.ask(
            33.6,
            What::Announce {
                prefix: n("198.18.0.2/32"),
                attrs: a(2),
            },
        );
        g.c.send(33.65, 1, "198.18.0.2/32", Some(&a(2)));
        g.c.hold("198.18.0.2/32", &a(2));
        let r = g.run();
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        assert_eq!(
            r["judge.latency.wire.ipv4"].detail["left_to_end_of_rib_replaced_before_it"],
            1
        );
        // Replaced only after End-of-RIB (33.7), it was due at End-of-RIB.
        let mut g = GrFix::new();
        g.c.limits = (10.0, 1.0);
        untold(&mut g.c, "198.18.0.2/32");
        g.c.ask(
            33.9,
            What::Announce {
                prefix: n("198.18.0.2/32"),
                attrs: a(2),
            },
        );
        g.c.send(34.0, 1, "198.18.0.2/32", Some(&a(2)));
        g.c.hold("198.18.0.2/32", &a(2));
        let r = g.run();
        assert_eq!(
            r["judge.latency.wire.ipv4"].detail["left_to_end_of_rib_replaced_before_it"],
            0
        );
        assert_eq!(
            r["judge.latency.session_end.ipv4"].detail["satisfied_by_session_end"], 1,
            "{r:#?}"
        );
    }

    /// The same removal, judged at the router: End-of-RIB stands in for it
    /// only if the router's table, read at the end, is seen without the
    /// route. `speaker-outage` failed here when its churn after the outage
    /// announced a removed prefix again: the read then says nothing about
    /// whether the route ever left. The three defects below are what the
    /// verdict must keep catching in that scenario.
    #[test]
    fn a_removal_left_to_end_of_rib_needs_the_final_read() {
        let base = || {
            let mut g = GrFix::new();
            untold(&mut g.c, "198.18.0.2/32");
            g
        };
        let r = base().run();
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");

        // Announced again after End-of-RIB (33.7), before the read.
        let mut g = base();
        g.c.ask(
            33.9,
            What::Announce {
                prefix: n("198.18.0.2/32"),
                attrs: a(2),
            },
        );
        g.c.send(34.0, 1, "198.18.0.2/32", Some(&a(2)));
        g.c.hold("198.18.0.2/32", &a(2));
        let r = g.run();
        assert_eq!(failed(&r), vec!["judge.latency.session_end.ipv4"]);
        let c = &r["judge.latency.session_end.ipv4"];
        assert!(c.reason.contains("unconfirmed"), "{}", c.reason);

        // The router kept the route past End-of-RIB.
        let mut g = base();
        g.c.hold("198.18.0.2/32", &a(1));
        let r = g.run();
        let c = &r["judge.latency.session_end.ipv4"];
        assert!(!c.pass, "{r:#?}");
        assert!(c.reason.contains("still held it"), "{}", c.reason);

        // No End-of-RIB: nothing removed it.
        let mut g = base();
        g.drop_eor(1, Family::Ipv4);
        let r = g.run();
        assert!(!r["judge.latency.wire.ipv4"].pass, "{r:#?}");

        // A withdrawal the daemon was told of on the new session and never
        // sent: no session's end stands in for it.
        let mut g = base();
        g.c.ask(
            34.5,
            What::Withdraw {
                prefix: n("198.18.0.1/32"),
            },
        );
        let r = g.run();
        let c = &r["judge.latency.wire.ipv4"];
        assert!(!c.pass, "{r:#?}");
        assert!(c.reason.contains("never"), "{}", c.reason);
    }

    /// `outage-reconcile`: two removals decided in the outage (one per
    /// family) and asked for again at 33.55, once session 1 is up and before
    /// its End-of-RIB (33.7). ADR-103: "One that withdraws such prefixes
    /// again during its replay has them withdrawn before End-of-RIB".
    fn reconciling() -> GrFix {
        let mut g = GrFix::new();
        g.reconcile = true;
        g.c.ask(
            1.0,
            What::Announce {
                prefix: n("2001:db8:2::/48"),
                attrs: a(1),
            },
        );
        g.c.send(1.1, 0, "2001:db8:2::/48", Some(&a(1)));
        let read = g.reads[0].1.get_mut(&Family::Ipv6).unwrap();
        read.routes.insert(
            n("2001:db8:2::/48"),
            super::super::model::peer_route(Family::Ipv6, &a(1)),
        );
        read.stale.insert(n("2001:db8:2::/48"));
        g.c.ask(
            31.0,
            What::Withdraw {
                prefix: n("2001:db8:2::/48"),
            },
        );
        untold(&mut g.c, "198.18.0.2/32");
        untold(&mut g.c, "2001:db8:2::/48");
        for p in ["198.18.0.2/32", "2001:db8:2::/48"] {
            g.c.ask(33.55, What::Withdraw { prefix: n(p) });
            g.c.send(33.6, 1, p, None);
        }
        g
    }

    #[test]
    fn a_reconciling_controllers_removals_go_before_end_of_rib() {
        let r = reconciling().run();
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        for f in ["ipv4", "ipv6"] {
            let d = &r[&format!("judge.gr.reconciled.{f}")].detail;
            assert_eq!(d["asked_before_end_of_rib"], 1, "{d:#}");
            // The decision in the outage was replaced before End-of-RIB.
            assert_eq!(
                r[&format!("judge.latency.wire.{f}")].detail["left_to_end_of_rib_replaced_before_it"],
                1
            );
        }
        // Not judged unless the scenario reconciles.
        let mut g = reconciling();
        g.reconcile = false;
        assert!(!g.run().contains_key("judge.gr.reconciled.ipv4"));
    }

    /// Negative controls for `judge.gr.reconciled`: the daemon sends nothing
    /// (the control build: End-of-RIB removes the routes, inside the
    /// withdrawal limit here, so only this verdict sees it); it sends the
    /// withdrawal after End-of-RIB; too late; and a run in which every
    /// removal was asked for again only after End-of-RIB shows nothing.
    #[test]
    fn a_reconciling_controllers_removals_left_to_end_of_rib_fail() {
        let without = |g: &mut GrFix, p: &str| {
            g.c.msgs.retain(|m| {
                !(m.stream == 1
                    && matches!(&m.kind, Kind::Update { withdrawn, .. } if withdrawn.contains(&n(p))))
            });
        };
        let mut g = reconciling();
        without(&mut g, "198.18.0.2/32");
        let r = g.run();
        assert_eq!(failed(&r), vec!["judge.gr.reconciled.ipv4"], "{r:#?}");
        assert!(
            r["judge.gr.reconciled.ipv4"]
                .reason
                .contains("never withdrawn on the wire"),
            "{r:#?}"
        );
        // After End-of-RIB.
        let mut g = reconciling();
        without(&mut g, "2001:db8:2::/48");
        g.c.send(33.8, 1, "2001:db8:2::/48", None);
        let r = g.run();
        assert!(failed(&r).contains(&"judge.gr.reconciled.ipv6"), "{r:#?}");
        assert!(
            r["judge.gr.reconciled.ipv6"]
                .reason
                .contains("after End-of-RIB"),
            "{r:#?}"
        );
        // Past the withdrawal limit (here 0.01 s).
        let mut g = reconciling();
        g.c.limits = (10.0, 0.01);
        let r = g.run();
        assert!(failed(&r).contains(&"judge.gr.reconciled.ipv4"), "{r:#?}");
        // Asked for again only after End-of-RIB: nothing shown.
        let mut g = reconciling();
        for e in &mut g.c.ledger {
            if e.t == 33.55 {
                e.t = 33.9;
            }
        }
        without(&mut g, "198.18.0.2/32");
        without(&mut g, "2001:db8:2::/48");
        let r = g.run();
        for f in ["ipv4", "ipv6"] {
            let c = &r[&format!("judge.gr.reconciled.{f}")];
            assert!(!c.pass, "{c:#?}");
            assert!(c.reason.contains("shows nothing"), "{}", c.reason);
            assert_eq!(c.detail["asked_after_end_of_rib"], 1);
        }
    }

    /// `judge.gr.replay_margin`: process 2 starts at 31.5 against a 60 s
    /// hold, so a release past 61.5 is past the margin of half; one that
    /// does not release is the hold expiring, told apart; the lab's own
    /// pause to read the router is not the replay's.
    #[test]
    fn a_replay_that_uses_more_than_half_the_hold_fails_its_margin() {
        let mut g = GrFix::new();
        let d = &g.run()["judge.gr.replay_margin"];
        assert!(d.pass, "{d:#?}");
        assert_eq!(d.detail["replays"][1]["replay_s"], 1.5);
        // 31 s of 60: past the margin, the hold not expired.
        g.replays[1].0 = 62.5;
        g.c.msgs.retain(|m| m.stream == 0);
        let r = g.run();
        let c = &r["judge.gr.replay_margin"];
        assert!(!c.pass, "{c:#?}");
        assert!(c.reason.contains("past the margin of 50%"), "{}", c.reason);
        assert!(!c.reason.contains("expired"), "{}", c.reason);
        // The same with 2 s of it the lab's pause: within the margin.
        g.c.ask(34.0, What::Paused { since: 32.0 });
        let c = &g.run()["judge.gr.replay_margin"];
        assert!(c.pass, "{c:#?}");
        assert_eq!(c.detail["replays"][1]["lab_pause_s"], 2.0);
        // Expired: told apart from a thin margin.
        let mut g = GrFix::new();
        g.replays[1].1 = "TimedOut".into();
        let c = &g.run()["judge.gr.replay_margin"];
        assert!(c.reason.contains("the hold expired"), "{}", c.reason);
        assert!(!c.reason.contains("margin"), "{}", c.reason);
        // Never answered.
        let mut g = GrFix::new();
        g.replays.truncate(1);
        let c = &g.run()["judge.gr.replay_margin"];
        assert!(c.reason.contains("never released"), "{}", c.reason);
        // Not judged where the hold is meant to expire (`slow-replay`).
        let mut g = GrFix::new();
        g.margin = false;
        assert!(!g.run().contains_key("judge.gr.replay_margin"));
    }

    /// RFC 4724 §4.1 and §4.2: R only after a restart, and only until the
    /// process has had a session.
    #[test]
    fn a_restart_state_bit_out_of_place_fails_open() {
        let mut g = GrFix::new();
        g.open(0).restart = true;
        assert_eq!(failed(&g.run()), vec!["judge.gr.open"]);
        let mut g = GrFix::new();
        g.open(1).restart = false;
        assert_eq!(failed(&g.run()), vec!["judge.gr.open"]);
    }

    /// ADR-073's amendment: F after a crash only when `CompleteReplay`
    /// released the hold before the session; RFC 8538 §4: F on a session
    /// re-established within a process.
    #[test]
    fn the_forwarding_state_bit_follows_the_replay() {
        let mut g = GrFix::new();
        g.open(1).afs[0].2 = false;
        assert_eq!(failed(&g.run()), vec!["judge.gr.open"]);
        // Released by the timeout: F must be clear, and it was set.
        let mut g = GrFix::new();
        g.replays[1].1 = "TimedOut".into();
        // The hold expired on purpose, as in `slow-replay`.
        g.margin = false;
        assert_eq!(failed(&g.run()), vec!["judge.gr.open"]);
        // ... and clear passes.
        g.open(1).afs = vec![(1, 1, false), (2, 1, false)];
        assert_eq!(failed(&g.run()), Vec::<&str>::new());
        // A session re-established in the same process: F = 1, R = 0.
        let mut g = GrFix::new();
        g.starts = vec![0.0];
        g.replays.truncate(1);
        g.open(1).restart = false;
        assert_eq!(failed(&g.run()), Vec::<&str>::new());
        g.open(1).afs[1].2 = false;
        assert_eq!(failed(&g.run()), vec!["judge.gr.open"]);
    }

    /// RFC 4724 §4.2 and #531: R stays on only until the restarted process
    /// has had a session; a later session of the same process clears it.
    #[test]
    fn a_second_session_of_a_restarted_process_clears_r() {
        let mut g = GrFix::new();
        g.c.closes.insert(1, 39.0);
        g.c.msgs.push(Msg {
            t: 40.0,
            stream: 2,
            from_speaker: true,
            kind: Kind::Open(Some(gr_cap(false, true, true))),
        });
        g.c.msgs.push(Msg {
            t: 40.0,
            stream: 2,
            from_speaker: false,
            kind: Kind::Open(Some(gr_cap(false, true, false))),
        });
        g.c.send(40.1, 2, "198.18.0.1/32", Some(&a(1)));
        g.c.send(40.1, 2, "2001:db8:1::/48", Some(&a(1)));
        for f in Family::ALL {
            g.c.msgs.push(Msg {
                t: 40.2,
                stream: 2,
                from_speaker: true,
                kind: Kind::EndOfRib(f),
            });
        }
        let run = |g: &GrFix| {
            g.c.run_with(
                3,
                Some(Gr {
                    restart_time: 120,
                    starts: &g.starts,
                    replays: &g.replays,
                    reset: g.reset,
                    replay_f: g.replay_f,
                    outage_reads: &g.reads,
                    reconcile: g.reconcile,
                    replay_timeout: 60,
                    replay_margin: g.margin,
                }),
            )
        };
        let r = run(&g);
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        g.open(2).restart = true;
        assert_eq!(failed(&run(&g)), vec!["judge.gr.open"]);
    }

    #[test]
    fn a_wrong_restart_time_n_bit_or_family_list_fails_open() {
        let mut g = GrFix::new();
        g.open(0).time = 90;
        assert_eq!(failed(&g.run()), vec!["judge.gr.open"]);
        let mut g = GrFix::new();
        g.open(1).notification = false;
        assert_eq!(failed(&g.run()), vec!["judge.gr.open"]);
        let mut g = GrFix::new();
        g.open(1).afs.pop();
        assert_eq!(failed(&g.run()), vec!["judge.gr.open"]);
        // The router without the capability: the lab tests nothing.
        let mut g = GrFix::new();
        for m in &mut g.c.msgs {
            if !m.from_speaker {
                m.kind = Kind::Open(None);
            }
        }
        assert!(failed(&g.run()).contains(&"judge.gr.open"));
    }

    /// RFC 4724 §4.2: without End-of-RIB the router keeps the withdrawn
    /// route stale, so the withdrawal is never delivered.
    #[test]
    fn a_missing_end_of_rib_fails_eor_and_leaves_the_withdrawal_undelivered() {
        let mut g = GrFix::new();
        g.drop_eor(1, Family::Ipv4);
        let r = g.run();
        assert_eq!(
            failed(&r),
            vec!["judge.gr.eor.ipv4", "judge.latency.wire.ipv4"],
            "{r:#?}"
        );
    }

    /// RFC 4724 §4.2: a new OPEN with the Forwarding State bit clear has the
    /// router remove the stale routes at once, so that OPEN, not End-of-RIB,
    /// takes away a route withdrawn in the outage (the replay released by
    /// its timeout, ADR-073's amendment, and no End-of-RIB, ADR-062).
    #[test]
    fn an_open_without_the_forwarding_state_bit_flushes_the_stale_routes() {
        let mut g = GrFix::new();
        g.replays[1].1 = "TimedOut".into();
        // The hold expired on purpose, as in `slow-replay`.
        g.margin = false;
        g.open(1).afs = vec![(1, 1, false), (2, 1, false)];
        g.drop_eor(1, Family::Ipv4);
        g.drop_eor(1, Family::Ipv6);
        let r = g.run();
        assert_eq!(
            failed(&r),
            vec!["judge.gr.eor.ipv4", "judge.gr.eor.ipv6"],
            "{r:#?}"
        );
        assert_eq!(
            r["judge.latency.session_end.ipv4"].detail["satisfied_by_session_end"],
            1
        );
        // With F set and no End-of-RIB, nothing takes it away.
        g.open(1).afs = vec![(1, 1, true), (2, 1, true)];
        g.replays[1].1 = "Released".into();
        assert!(failed(&g.run()).contains(&"judge.latency.wire.ipv4"));
    }

    /// ADR-062: never before `CompleteReplay`; RFC 4724 §4.1: after the
    /// initial update.
    #[test]
    fn an_early_end_of_rib_fails_eor() {
        let mut g = GrFix::new();
        g.replays[1].0 = 33.8;
        let f = g.run();
        assert!(
            f["judge.gr.eor.ipv4"]
                .reason
                .contains("before its process's CompleteReplay"),
            "{f:#?}"
        );
        assert!(!f["judge.gr.eor.ipv6"].pass);
        // End-of-RIB before a route of the table the session started with.
        let mut g = GrFix::new();
        for m in &mut g.c.msgs {
            if m.stream == 1 && matches!(m.kind, Kind::EndOfRib(Family::Ipv4)) {
                m.t = 33.55;
            }
        }
        g.c.msgs.sort_by(|a, b| a.t.total_cmp(&b.t));
        let r = g.run();
        assert_eq!(failed(&r), vec!["judge.gr.eor.ipv4"], "{r:#?}");
    }

    /// ADR-062: "End-of-RIB is never sent while any prefix whose latest
    /// change was accepted before `CompleteReplay` is unsent". The replay
    /// is the controller announcing its table again just before the call,
    /// and so less than a second before the session: those routes are the
    /// session's initial table all the same (Codex review of #605).
    #[test]
    fn an_end_of_rib_before_the_replayed_table_fails_eor() {
        let replayed = |g: &mut GrFix| {
            for p in ["198.18.0.1/32", "2001:db8:1::/48"] {
                g.c.ask(
                    32.8,
                    What::Announce {
                        prefix: n(p),
                        attrs: a(1),
                    },
                );
            }
        };
        let mut g = GrFix::new();
        replayed(&mut g);
        let r = g.run();
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        // The replayed IPv4 route goes only after End-of-RIB.
        let mut g = GrFix::new();
        replayed(&mut g);
        for m in &mut g.c.msgs {
            if m.stream == 1
                && m.t < 33.65
                && let Kind::Update { announced, .. } = &m.kind
                && announced.iter().any(|(p, _)| p.family() == Family::Ipv4)
            {
                m.t = 33.8;
            }
        }
        g.c.msgs.sort_by(|a, b| a.t.total_cmp(&b.t));
        let r = g.run();
        assert_eq!(failed(&r), vec!["judge.gr.eor.ipv4"], "{r:#?}");
    }

    /// RFC 4724 §4.2: End-of-RIB removes the routes "still marked as
    /// stale". A route the new session has already sent again is fresh, so
    /// End-of-RIB does not take it away and cannot stand in for its
    /// withdrawal (Codex review of #605).
    #[test]
    fn end_of_rib_does_not_stand_in_for_a_route_sent_again() {
        let mut g = GrFix::new();
        g.c.ask(
            33.65,
            What::Withdraw {
                prefix: n("198.18.0.1/32"),
            },
        );
        g.c.send(50.0, 1, "198.18.0.1/32", None);
        g.c.rib.get_mut(&Family::Ipv4).unwrap().routes.clear();
        let r = g.run();
        assert_eq!(failed(&r), vec!["judge.latency.wire.ipv4"], "{r:#?}");
        // Sent within the limit, it passes.
        let mut g = GrFix::new();
        g.c.ask(
            33.65,
            What::Withdraw {
                prefix: n("198.18.0.1/32"),
            },
        );
        g.c.send(34.0, 1, "198.18.0.1/32", None);
        g.c.rib.get_mut(&Family::Ipv4).unwrap().routes.clear();
        let r = g.run();
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
    }

    /// RFC 4724 §4.2: retained, all of it, marked stale; nothing stale at
    /// the end.
    #[test]
    fn what_the_router_held_during_the_outage_is_judged() {
        let mut g = GrFix::new();
        g.reads[0]
            .1
            .get_mut(&Family::Ipv4)
            .unwrap()
            .routes
            .remove(&n("198.18.0.2/32"));
        assert_eq!(failed(&g.run()), vec!["judge.gr.retained.ipv4"]);
        let mut g = GrFix::new();
        g.reads[0].1.get_mut(&Family::Ipv6).unwrap().stale.clear();
        assert_eq!(failed(&g.run()), vec!["judge.gr.retained.ipv6"]);
        let mut g = GrFix::new();
        g.c.rib
            .get_mut(&Family::Ipv4)
            .unwrap()
            .stale
            .insert(n("198.18.0.1/32"));
        assert_eq!(failed(&g.run()), vec!["judge.gr.retained.ipv4"]);
    }

    /// `rib` as FRR prints it (`show bgp <afi> unicast detail json`).
    fn as_frr_prints(rib: &Rib) -> String {
        let routes: serde_json::Map<String, serde_json::Value> = rib
            .routes
            .iter()
            .map(|(p, r)| {
                let path = json!([{
                    "aspath": {"string": r.as_path},
                    "origin": "IGP",
                    "metric": r.med,
                    "valid": true,
                    "bestpath": {"overall": true},
                    "stale": rib.stale.contains(p),
                    "community": {"list": r.communities.iter()
                        .map(|c| format!("{}:{}", c >> 16, c & 0xffff)).collect::<Vec<_>>()},
                    "largeCommunity": {"list": r.large.iter()
                        .map(|[a, b, c]| format!("{a}:{b}:{c}")).collect::<Vec<_>>()},
                    "nexthops": [{"ip": r.next_hop.to_string()}],
                    "peer": {"peerId": super::super::model::SPEAKER_V4.to_string()},
                }]);
                (p.to_string(), path)
            })
            .collect();
        json!({ "routes": routes }).to_string()
    }

    /// #614: what was read during the outage is saved with the run, and a
    /// re-judge from the saved files gives the verdicts of the run, passing or
    /// not. Without a saved read, or with one altered, they change.
    #[test]
    fn a_saved_outage_read_is_judged_again_as_it_was() {
        use super::super::{outage, router::Kind};
        use crate::evidence::RunDir;

        let retained = |g: &GrFix| -> BTreeMap<String, (bool, String, serde_json::Value)> {
            g.run()
                .into_iter()
                .filter(|(id, _)| id.starts_with("judge.gr.retained"))
                .map(|(id, c)| (id, (c.pass, c.reason, c.detail)))
                .collect()
        };
        let mut lost = GrFix::new();
        let v4 = lost.reads[0].1.get_mut(&Family::Ipv4).unwrap();
        v4.routes.remove(&n("198.18.0.2/32"));
        v4.stale.remove(&n("198.18.0.2/32"));
        for (case, g) in [("kept", GrFix::new()), ("lost", lost)] {
            let was = retained(&g);
            assert_eq!(was.len(), 2);
            let root = std::env::temp_dir().join(format!("judge-{case}-{}", std::process::id()));
            std::fs::create_dir_all(&root).unwrap();
            assert!(outage::recorded(&root, Kind::Frr).unwrap().is_none());
            let mut dir = RunDir::existing(&root);
            for (i, (_, ribs)) in g.reads.iter().enumerate() {
                for (f, rib) in ribs {
                    let file = |what| format!("router/{}-{what}-{}.json", outage::tag(i), f.name());
                    dir.write(&file("rib"), as_frr_prints(rib));
                    dir.write(&file("filtered"), "{}");
                }
            }
            outage::save_index(&mut dir, &g.reads);
            assert_eq!(dir.write_errors, Vec::<String>::new());

            let again = || {
                let (reads, problems) = outage::recorded(&root, Kind::Frr).unwrap().unwrap();
                let mut g = GrFix::new();
                g.reads = reads;
                (retained(&g), problems)
            };
            assert_eq!(again(), (was.clone(), vec![]));

            let saved = root.join("router/outage-1-rib-ipv4.json");
            let text = std::fs::read_to_string(&saved).unwrap();
            std::fs::write(&saved, text.replace("198.18.0.1/32", "198.18.0.9/32")).unwrap();
            assert_ne!(again().0, was, "an altered read");
            std::fs::remove_file(&saved).unwrap();
            let (now, problems) = again();
            assert!(!now["judge.gr.retained.ipv4"].0, "a missing table passes");
            assert_eq!(now["judge.gr.retained.ipv6"], was["judge.gr.retained.ipv6"]);
            assert_eq!(problems.len(), 1, "{problems:?}");
            std::fs::remove_dir_all(&root).unwrap();
        }
    }

    /// RFC 4724 §4 and RFC 8538 §4: a hold-timer expiry is a graceful end
    /// only once "N" was exchanged. Without it the router must flush, the
    /// close stands in for the withdrawal, and retained routes fail.
    #[test]
    fn a_hold_expiry_retains_only_with_the_n_bit() {
        let mut g = GrFix::new();
        g.reset = Reset::HoldExpiry;
        g.starts = vec![0.0];
        g.replays.truncate(1);
        g.open(1).restart = false;
        assert_eq!(failed(&g.run()), Vec::<&str>::new());
        for m in &mut g.c.msgs {
            if let Kind::Open(Some(c)) = &mut m.kind
                && !m.from_speaker
            {
                c.notification = false;
            }
        }
        let r = g.run();
        assert_eq!(
            failed(&r),
            vec!["judge.gr.retained.ipv4", "judge.gr.retained.ipv6"],
            "{r:#?}"
        );
        // Flushed, as RFC 4724 §4 requires without "N": passes.
        for rib in g.reads[0].1.values_mut() {
            *rib = Rib::default();
        }
        assert_eq!(failed(&g.run()), Vec::<&str>::new());
    }

    /// RFC 4724 §4.1: "Unless allowed via configuration, the "Forwarding
    /// State" bit ... can be set only if the forwarding state has indeed
    /// been preserved". Without `forwarding_state_after_crash = "replay"`
    /// (`retain-no-f`, `withdraw-stop`) a process's first session has F = 0,
    /// a `CompleteReplay` that released the hold notwithstanding; a
    /// re-established session still has F = 1 (RFC 8538 §4).
    #[test]
    fn without_the_replay_setting_a_first_session_has_no_forwarding_state_bit() {
        let mut g = GrFix::new();
        g.replay_f = false;
        // Both processes' first sessions sent F = 1 after a release.
        assert_eq!(failed(&g.run()), vec!["judge.gr.open"]);
        for s in [0, 1] {
            g.open(s).afs = vec![(1, 1, false), (2, 1, false)];
        }
        // F = 0 there, so the router flushed the stale routes at the OPEN
        // (§4.2) and the withdrawal made in the outage is taken then.
        let r = g.run();
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        // Only the restarted process's F out of place still fails.
        g.open(1).afs[1].2 = true;
        assert_eq!(failed(&g.run()), vec!["judge.gr.open"]);
        // A session re-established within one process: F = 1 all the same.
        let mut g = GrFix::new();
        g.replay_f = false;
        g.starts = vec![0.0];
        g.replays.truncate(1);
        g.open(0).afs = vec![(1, 1, false), (2, 1, false)];
        g.open(1).restart = false;
        assert_eq!(failed(&g.run()), Vec::<&str>::new());
        g.open(1).afs[0].2 = false;
        assert_eq!(failed(&g.run()), vec!["judge.gr.open"]);
    }

    /// RFC 8538 §3.2 and RFC 4724 §4: a `withdraw` stop ends the session
    /// with a Hard Reset (a Cease without "N"), so the router must hold
    /// nothing of the speaker's during the outage; routes it kept fail.
    #[test]
    fn a_withdraw_stop_must_leave_the_router_empty() {
        let mut g = GrFix::new();
        g.reset = Reset::SpeakerWithdraw;
        let r = g.run();
        assert_eq!(
            failed(&r),
            vec!["judge.gr.retained.ipv4", "judge.gr.retained.ipv6"],
            "{r:#?}"
        );
        for rib in g.reads[0].1.values_mut() {
            *rib = Rib::default();
        }
        let r = g.run();
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        // The session's end took the routes, so it stands in for the
        // withdrawal made while the speaker was down.
        assert_eq!(
            r["judge.latency.session_end.ipv4"].detail["satisfied_by_session_end"],
            1
        );
    }

    // ---- Survivors of cargo-mutants (#617): each test pins what a verdict
    // means, from the README's table or the RFC, from both sides. ----

    /// A message from the router on stream `stream`.
    fn from_router(t: f64, stream: u64, kind: Kind) -> Msg {
        Msg {
            t,
            stream,
            from_speaker: false,
            kind,
        }
    }

    /// The verdicts judge what the speaker sent. The router's own UPDATEs,
    /// End-of-RIB markers and connections are not the speaker's, and a
    /// ROUTE-REFRESH licenses a re-advertisement only from the side that
    /// receives it (RFC 2918 §4: "the BGP speaker shall re-advertise to
    /// that peer the Adj-RIB-Out"), so the speaker's own request licenses
    /// nothing the speaker sends.
    #[test]
    fn the_routers_messages_never_count_as_the_speakers() {
        // An UPDATE from the router, of a prefix the speaker never sent and
        // withdrawing one it did: the speaker's wire state is unchanged.
        let mut c = good();
        c.msgs.push(from_router(
            5.0,
            0,
            Kind::Update {
                withdrawn: vec![n("198.18.0.1/32")],
                announced: vec![(
                    n("198.18.0.9/32"),
                    Arc::new(super::super::model::peer_route(Family::Ipv4, &a(9))),
                )],
            },
        ));
        let r = c.run(1);
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");

        // A later connection the speaker refused (an OPEN each way and the
        // speaker's NOTIFICATION, no UPDATE): not the last session, whose
        // wire state the wire verdicts judge.
        let mut c = good();
        c.msgs.push(Msg {
            t: 30.0,
            stream: 1,
            from_speaker: true,
            kind: Kind::Open(None),
        });
        c.msgs.push(from_router(30.01, 1, Kind::Open(None)));
        c.msgs.push(Msg {
            t: 30.02,
            stream: 1,
            from_speaker: true,
            kind: Kind::Notification,
        });
        let r = c.run(1);
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");

        // The speaker's own ROUTE-REFRESH, then an unchanged copy from the
        // speaker: a duplicate. The router's ROUTE-REFRESH allows it once.
        for (refresh_from_speaker, churn_fails) in [(true, true), (false, false)] {
            let mut c = good();
            c.msgs.push(Msg {
                t: 25.0,
                stream: 0,
                from_speaker: refresh_from_speaker,
                kind: Kind::RouteRefresh(Some(Family::Ipv4)),
            });
            c.send(26.0, 0, "198.18.0.1/32", Some(&a(1)));
            let r = c.run(1);
            let want: Vec<&str> = if churn_fails {
                vec!["judge.churn.ipv4"]
            } else {
                vec![]
            };
            assert_eq!(failed(&r), want, "{r:#?}");
        }

        // With Graceful Restart: the speaker's End-of-RIB for IPv4 on the
        // second session is missing, and the router sent one of its own.
        // The session has none from the speaker (`judge.gr.eor.ipv4`), so
        // nothing takes the stale withdrawn route away in time either
        // (RFC 4724 §4.2: "Once the End-of-RIB marker for an address family
        // is received from the peer").
        let mut g = GrFix::new();
        g.drop_eor(1, Family::Ipv4);
        g.c.msgs
            .push(from_router(33.7, 1, Kind::EndOfRib(Family::Ipv4)));
        let r = g.run();
        assert_eq!(
            failed(&r),
            vec!["judge.gr.eor.ipv4", "judge.latency.wire.ipv4"],
            "{r:#?}"
        );
    }

    /// README: `judge.rib.set` fails on "one held but not selected", alone
    /// or beside a route missing.
    #[test]
    fn a_route_held_but_not_selected_fails_the_set_verdict() {
        let mut c = good();
        c.rib
            .get_mut(&Family::Ipv4)
            .unwrap()
            .routes
            .remove(&n("198.18.0.1/32"));
        c.rib
            .get_mut(&Family::Ipv4)
            .unwrap()
            .unselected
            .push("198.18.0.1/32".into());
        let r = c.run(1);
        assert_eq!(failed(&r), vec!["judge.rib.set.ipv4"], "{r:#?}");
        let mut c = good();
        c.rib
            .get_mut(&Family::Ipv4)
            .unwrap()
            .unselected
            .push("198.18.9.9/32".into());
        let r = c.run(1);
        assert_eq!(failed(&r), vec!["judge.rib.set.ipv4"], "{r:#?}");
    }

    /// README: `judge.refusal` fails when the routes the router's policy
    /// refused are not exactly those in the refused ranges, received as
    /// last asked for; it passes when they are.
    #[test]
    fn refused_routes_are_judged_as_received() {
        let refused_case = |held: u16| {
            let mut c = good();
            c.refusal = true;
            for p in ["198.18.255.7/32", "2001:db8:ff00::/48"] {
                c.ask(
                    2.0,
                    What::Announce {
                        prefix: n(p),
                        attrs: a(1),
                    },
                );
                c.send(2.1, 0, p, Some(&a(1)));
                let p = n(p);
                c.filtered.entry(p.family()).or_default().insert(
                    p,
                    super::super::model::peer_route(
                        p.family(),
                        &a(if p.family() == Family::Ipv4 { held } else { 1 }),
                    ),
                );
            }
            c.run(1)
        };
        let r = refused_case(1);
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        assert!(r.contains_key("judge.refusal.ipv4") && r.contains_key("judge.refusal.ipv6"));
        let r = refused_case(2);
        assert_eq!(failed(&r), vec!["judge.refusal.ipv4"], "{r:#?}");
        assert!(r["judge.refusal.ipv4"].reason.contains("as received"));
    }

    /// p50 and p99 are nearest-rank percentiles: the smallest value with at
    /// least that share of the values at or below it.
    #[test]
    fn percentiles_are_nearest_rank() {
        let v: Vec<f64> = (1..=10).map(f64::from).collect();
        assert_eq!(percentile(&v, 0.5), Some(5.0));
        assert_eq!(percentile(&v, 0.99), Some(10.0));
        assert_eq!(percentile(&v, 0.1), Some(1.0));
        assert_eq!(percentile(&v, 0.11), Some(2.0));
        assert_eq!(percentile(&[7.0], 0.5), Some(7.0));
        assert_eq!(percentile(&[1.0, 2.0, 3.0], 0.5), Some(2.0));
        assert_eq!(percentile(&[], 0.5), None);
    }

    /// README: `judge.sessions` fails when "the router heard nothing from
    /// the speaker on it for as long as its Hold Time": anywhere in the
    /// last session, not only at its end.
    #[test]
    fn a_silence_inside_the_last_session_fails_sessions() {
        let mut c = good();
        for sp in [true, false] {
            c.holds.insert((0, sp), 90);
        }
        // KEEPALIVEs at 45 and 120 (silences of 24.9 s and 75 s, under the
        // Hold Time), then nothing until 220 (100 s), then 220 to 223; the
        // router's every 20 s throughout. The longest silence is the last.
        c.keepalives(0, true, 45.0, 45.0, 1.0);
        c.keepalives(0, true, 120.0, 120.0, 1.0);
        c.keepalives(0, true, 220.0, 223.0, 1.0);
        c.keepalives(0, false, 25.0, 223.0, 20.0);
        let r = c.run(1);
        assert!(failed(&r).contains(&"judge.sessions"), "{r:#?}");
        assert!(
            r["judge.sessions"]
                .reason
                .contains("from 120.000 to 220.000"),
            "{r:#?}"
        );
        assert_eq!(
            r["judge.sessions"].detail["last_session_longest_silence_s"],
            100.0
        );
    }

    /// RFC 4271 §6.5: the speaker's Hold Timer expired, so "the
    /// NOTIFICATION message with the Hold Timer Expired Error Code is sent
    /// and the BGP connection is closed". `judge.timers` allows a crossing
    /// each way after the expiry (`CROSSING_S`) for what the speaker had
    /// already sent, and nothing but a NOTIFICATION after that.
    #[test]
    fn the_speakers_hold_timer_allows_a_crossing_each_way_and_no_more() {
        // The router silent from 10 (Hold Time 90: expiry at 100); the
        // speaker's KEEPALIVEs every 30 s, then `last` at `t`, then its
        // NOTIFICATION at 101.4.
        let case = |t: f64| {
            let mut c = Case::new();
            for sp in [true, false] {
                c.holds.insert((0, sp), 90);
            }
            c.ask(
                1.0,
                What::Announce {
                    prefix: n("198.18.0.1/32"),
                    attrs: a(1),
                },
            );
            c.send(1.1, 0, "198.18.0.1/32", Some(&a(1)));
            c.hold("198.18.0.1/32", &a(1));
            c.msgs.push(from_router(0.5, 0, Kind::Open(None)));
            c.msgs.push(from_router(10.0, 0, Kind::Keepalive));
            c.keepalives(0, true, 30.0, 90.0, 30.0);
            c.keepalives(0, true, t, t, 1.0);
            c.msgs.push(Msg {
                t: 101.4,
                stream: 0,
                from_speaker: true,
                kind: Kind::Notification,
            });
            c.run(1)
        };
        // Inside the crossing: 0.4 s and 0.9 s after the expiry.
        for t in [100.4, 100.9] {
            let r = case(t);
            assert_eq!(failed(&r), Vec::<&str>::new(), "{t}: {r:#?}");
            assert_eq!(r["judge.timers"].detail["speaker_hold_expiries_judged"], 1);
        }
        // Past it: 1.1 s and 2.6 s after.
        for t in [101.1, 102.6] {
            let r = case(t);
            assert_eq!(failed(&r), vec!["judge.timers"], "{t}: {r:#?}");
            assert!(
                r["judge.timers"].reason.contains("ran out by 100.000"),
                "{r:#?}"
            );
        }
    }

    /// RFC 4271 §4.2: the Hold Time "MUST be either zero or at least three
    /// seconds", and §4.4: "If the negotiated Hold Time interval is zero,
    /// then periodic KEEPALIVE messages MUST NOT be sent". A silent speaker
    /// on such a session is correct, and neither the timers nor the
    /// session's continuity may fail for it. Either OPEN's zero makes the
    /// negotiated value zero (the smaller of the two).
    #[test]
    fn a_hold_time_of_zero_runs_no_hold_timer() {
        for (speaker, router) in [(0, 0), (0, 90), (90, 0)] {
            let mut c = good();
            c.holds.insert((0, true), speaker);
            c.holds.insert((0, false), router);
            c.keepalives(0, false, 30.0, 300.0, 30.0);
            let r = c.run(1);
            assert_eq!(failed(&r), Vec::<&str>::new(), "{speaker}/{router}: {r:#?}");
            assert_eq!(r["judge.timers"].detail["sessions_with_hold_time"], 0);
        }
        // Control: with a Hold Time, the same silence fails both.
        let mut c = good();
        for sp in [true, false] {
            c.holds.insert((0, sp), 90);
        }
        c.keepalives(0, false, 30.0, 300.0, 30.0);
        let r = c.run(1);
        assert_eq!(failed(&r), vec!["judge.sessions", "judge.timers"], "{r:#?}");
    }

    /// RFC 4724 §4.2: stale routes go at the next End-of-RIB for the family
    /// or, if "the "Forwarding State" bit for a specific address family is
    /// not set in the newly received Graceful Restart Capability", at once,
    /// whichever comes first. Each case puts the other one past the
    /// withdrawal limit, so only the earlier one meets it.
    #[test]
    fn the_first_of_end_of_rib_and_a_flushing_open_takes_the_stale_route() {
        // End-of-RIB first (33.7, 2.7 s after the withdrawal at 31); a
        // later OPEN with F clear, from a third process, at 60.
        let mut g = GrFix::new();
        g.starts.push(59.0);
        // The third process's hold is not released (F clear).
        g.margin = false;
        g.c.msgs.push(Msg {
            t: 60.0,
            stream: 2,
            from_speaker: true,
            kind: Kind::Open(Some(gr_cap(true, true, false))),
        });
        g.c.msgs.push(from_router(
            60.0,
            2,
            Kind::Open(Some(gr_cap(false, true, false))),
        ));
        let r = g.run();
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        assert_eq!(
            r["judge.latency.session_end.ipv4"].detail["by"],
            json!({"End-of-RIB of the next session": 1})
        );
        // The flushing OPEN first (33.5, F clear after a replay that timed
        // out), End-of-RIB at 40, 9 s after the withdrawal.
        let mut g = GrFix::new();
        g.replays[1].1 = "TimedOut".into();
        // The hold expired on purpose, as in `slow-replay`.
        g.margin = false;
        g.open(1).afs = vec![(1, 1, false), (2, 1, false)];
        for m in &mut g.c.msgs {
            if m.stream == 1 && matches!(m.kind, Kind::EndOfRib(Family::Ipv4)) {
                m.t = 40.0;
            }
        }
        let r = g.run();
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        assert_eq!(
            r["judge.latency.session_end.ipv4"].detail["by"],
            json!({"next OPEN without the Forwarding State bit": 1})
        );
    }

    /// RFC 4724 §4.2: "if the \"Forwarding State\" bit for a specific
    /// address family is not set in the newly received Graceful Restart
    /// Capability ... the Receiving Speaker MUST immediately remove all the
    /// stale routes". With no close captured, the old session's end is dated
    /// by the next session's start, here the speaker's OPEN itself (33.5).
    /// That OPEN removes the stale routes at that instant (README:
    /// "or that session's OPEN if its Forwarding State bit for the family is
    /// clear"), 2.5 s after the withdrawal at 31, not the End-of-RIB at 40.
    #[test]
    fn a_flushing_open_that_dates_the_end_removes_the_stale_routes() {
        let mut g = GrFix::new();
        g.replays[1].1 = "TimedOut".into();
        // The hold expired on purpose, as in `slow-replay`.
        g.margin = false;
        g.open(1).afs = vec![(1, 1, false), (2, 1, false)];
        // End-of-RIB later, at 40, so the OPEN is first.
        for m in &mut g.c.msgs {
            if m.stream == 1 && matches!(m.kind, Kind::EndOfRib(_)) {
                m.t = 40.0;
            }
        }
        g.c.closes.clear();
        let r = g.run();
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        assert_eq!(
            r["judge.latency.session_end.ipv4"].detail["by"],
            json!({"next OPEN without the Forwarding State bit": 1}),
            "{r:#?}"
        );
    }

    /// The End-of-RIB that removes stale routes is the next session's
    /// (RFC 4724 §4.2; README: "the next session's End-of-RIB"). One the old
    /// session sent at the instant its close was captured (30.0) does not
    /// count: the routes stay until the next session's End-of-RIB at 33.7.
    #[test]
    fn an_end_of_rib_at_the_instant_of_the_close_is_the_old_sessions() {
        let mut g = GrFix::new();
        g.c.msgs.push(Msg {
            t: 30.0,
            stream: 0,
            from_speaker: true,
            kind: Kind::EndOfRib(Family::Ipv4),
        });
        // In capture order, before the next session's messages.
        g.c.msgs.sort_by(|a, b| a.t.total_cmp(&b.t));
        let r = g.run();
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        assert_eq!(
            r["judge.latency.session_end.ipv4"].detail["by"],
            json!({"End-of-RIB of the next session": 1}),
            "{r:#?}"
        );
        // Removed at 33.7, 2.7 s after the withdrawal at 31; not at 30.
        assert_eq!(
            r["judge.latency.session_end.ipv4"].detail["accepted_examples"],
            json!(["198.18.0.2/32 (withdrawal 3): End-of-RIB of the next session 2.700 s later"]),
            "{r:#?}"
        );
    }

    /// RFC 4724 §4.2: End-of-RIB removes the routes "still marked as
    /// stale". Only what the next session sent between the end and that
    /// End-of-RIB makes a route fresh: a later, requested re-announcement
    /// does not undo the removal. The withdrawal is then satisfied by the
    /// End-of-RIB, and judged where a session's end stands in: unconfirmed,
    /// because the re-announcement replaced it before the table was read.
    #[test]
    fn a_route_sent_again_after_end_of_rib_was_still_removed_by_it() {
        let mut g = GrFix::new();
        g.c.ask(
            40.0,
            What::Announce {
                prefix: n("198.18.0.2/32"),
                attrs: a(1),
            },
        );
        g.c.send(40.1, 1, "198.18.0.2/32", Some(&a(1)));
        g.c.hold("198.18.0.2/32", &a(1));
        let r = g.run();
        assert_eq!(failed(&r), vec!["judge.latency.session_end.ipv4"], "{r:#?}");
        assert!(
            r["judge.latency.session_end.ipv4"]
                .reason
                .contains("End-of-RIB of the next session 2.700 s later, unconfirmed"),
            "{r:#?}"
        );
    }

    /// Churn after a reset (README: "plus one resynchronisation per
    /// session"): a new session sends the state in force, not the history
    /// of the requests made while it was down, and never a state the
    /// controller had replaced more than a limit before the session began.
    #[test]
    fn a_new_session_sends_the_state_in_force_not_the_history() {
        // a(1) delivered on session 0, which ends at 30; a(2) to a(5) asked
        // at 41 to 47, 2 s apart (each replaced within the limit); the new
        // session begins at 50.
        let case = |history: bool| {
            let mut c = Case::new();
            c.ends_sessions = true;
            c.ask(
                1.0,
                What::Announce {
                    prefix: n("198.18.0.1/32"),
                    attrs: a(1),
                },
            );
            c.send(1.1, 0, "198.18.0.1/32", Some(&a(1)));
            c.closes.insert(0, 30.0);
            for (k, t) in [41.0, 43.0, 45.0, 47.0].iter().enumerate() {
                c.ask(
                    *t,
                    What::Announce {
                        prefix: n("198.18.0.1/32"),
                        attrs: a(u16::try_from(k).unwrap() + 2),
                    },
                );
            }
            c.msgs.push(Msg {
                t: 50.0,
                stream: 1,
                from_speaker: true,
                kind: Kind::Open(None),
            });
            if history {
                for (k, t) in [50.1, 50.2, 50.3].iter().enumerate() {
                    c.send(
                        *t,
                        1,
                        "198.18.0.1/32",
                        Some(&a(u16::try_from(k).unwrap() + 2)),
                    );
                }
            }
            c.send(50.4, 1, "198.18.0.1/32", Some(&a(5)));
            c.hold("198.18.0.1/32", &a(5));
            c.run(2)
        };
        let r = case(false);
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");
        let r = case(true);
        assert_eq!(failed(&r), vec!["judge.churn.ipv4"], "{r:#?}");
        assert!(r["judge.churn.ipv4"].reason.contains("excess"), "{r:#?}");

        // a(1) at 1, replaced by a(2) at 20, both delivered on session 0;
        // the new session at 100 sends a(1) again: a state replaced 80 s
        // before it began (the limit is 10 s).
        let mut c = Case::new();
        c.ends_sessions = true;
        for (t, k) in [(1.0, 1), (20.0, 2)] {
            c.ask(
                t,
                What::Announce {
                    prefix: n("198.18.0.1/32"),
                    attrs: a(k),
                },
            );
            c.send(t + 0.1, 0, "198.18.0.1/32", Some(&a(k)));
        }
        c.closes.insert(0, 30.0);
        c.send(100.1, 1, "198.18.0.1/32", Some(&a(1)));
        c.hold("198.18.0.1/32", &a(2));
        let r = c.run(2);
        assert!(!r["judge.churn.ipv4"].pass, "{r:#?}");
        assert!(
            r["judge.churn.ipv4"].reason.contains("unrequested"),
            "{r:#?}"
        );
    }

    /// `judge.gr.eor`'s initial table (README): every prefix whose last
    /// request came before the cutoff, "a second before the session's
    /// first message, or the process's last CompleteReplay before
    /// End-of-RIB if that is later", and none since, up to End-of-RIB.
    /// Each side of the cutoff, and a change after End-of-RIB, which
    /// excuses nothing.
    #[test]
    fn the_initial_table_ends_at_the_cutoff() {
        // Session 1 begins at 33.5; the replay at 32.0 is earlier than
        // 32.5, so the cutoff is 32.5. A route asked at `asked` and sent
        // only after End-of-RIB (33.7).
        let case = |asked: f64| {
            let mut g = GrFix::new();
            g.replays[1].0 = 32.0;
            g.c.ask(
                asked,
                What::Announce {
                    prefix: n("198.18.0.3/32"),
                    attrs: a(1),
                },
            );
            g.c.send(33.8, 1, "198.18.0.3/32", Some(&a(1)));
            g.c.hold("198.18.0.3/32", &a(1));
            g.run()
        };
        let r = case(32.3);
        assert_eq!(failed(&r), vec!["judge.gr.eor.ipv4"], "{r:#?}");
        let r = case(32.7);
        assert_eq!(failed(&r), Vec::<&str>::new(), "{r:#?}");

        // 198.18.0.1/32, in the table since 1.0, sent again only after
        // End-of-RIB; a withdrawal long after End-of-RIB does not make it
        // any less part of the initial table.
        let mut g = GrFix::new();
        for m in &mut g.c.msgs {
            if m.stream == 1
                && let Kind::Update { announced, .. } = &m.kind
                && announced.iter().any(|(p, _)| *p == n("198.18.0.1/32"))
            {
                m.t = 34.0;
            }
        }
        g.c.ask(
            50.0,
            What::Withdraw {
                prefix: n("198.18.0.1/32"),
            },
        );
        g.c.send(50.1, 1, "198.18.0.1/32", None);
        g.c.rib.get_mut(&Family::Ipv4).unwrap().routes.clear();
        let r = g.run();
        assert_eq!(failed(&r), vec!["judge.gr.eor.ipv4"], "{r:#?}");
    }
}
