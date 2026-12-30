//! The verdicts, each from the run's records alone and by the limits in its
//! plan. Anything that cannot be read or is not there is a failure of the
//! verdict that needs it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{BufRead, BufReader};
use std::net::IpAddr;
use std::path::Path;

use serde::Serialize;

use super::growth::{Growth, Point, Trend, growth, median};
use super::latency::{During, Matcher, Summary, percentile, place, summarise};
use super::logs::{Count, LINES_LOST, reviewed};
use super::model::{HELD, HELD_CONTROL, IN_LOAD_MAX, TOGGLE, TOGGLE_CONTROL, locate, net};
use super::performed;
use super::plan::{Limits, Params, Plan};
use super::records::{
    self as rec, Ask, Checkpoint, End, Phase, PhaseKind, ProcessEvent, Request, RouterRead, Sample,
    Set, longest_gap,
};
use super::wire::{self, Event};
use crate::live::{Live, Op, Row};
use crate::router::{SessionIdentity, check_continuity};
use crate::verdict::{self, AssertionResult, Outcome, Verdict};

pub const ROUTES: &str = "soak.routes";
pub const BLOCKING: &str = "soak.blocking";
pub const LATENCY: &str = "soak.latency";
pub const SESSIONS: &str = "soak.sessions";
pub const MEMORY: &str = "soak.memory";
pub const RESOURCES: &str = "soak.resources";
pub const LOGS: &str = "soak.logs";
pub const PROCESS: &str = "soak.process";
pub const MONITOR: &str = "soak.monitor";
pub const COMPLETE: &str = "soak.complete";

/// Every verdict, in the report's order.
pub const ALL: [&str; 10] = [
    ROUTES, BLOCKING, LATENCY, SESSIONS, MEMORY, RESOURCES, LOGS, PROCESS, MONITOR, COMPLETE,
];

/// The checkpoint after the last cycle, and the one after every route has been
/// withdrawn.
pub const FINAL: &str = "final";
pub const EMPTY: &str = "withdrawn";

/// What each verdict requires, for the report written before the run.
#[must_use]
pub fn requires(id: &str, p: &Params, l: &Limits) -> String {
    match id {
        ROUTES => format!(
            "The router's table equals the controller's list, route by route with attributes, at the end of every cycle, at the end, and after everything is withdrawn; read at least {} s after the last request. No difference is allowed.",
            p.settle
        ),
        BLOCKING => format!(
            "No probe reaches an address that is blocked, through loads and bursts too; a block or unblock made at rest takes effect on traffic within {} s, and one made while a load is being sent takes effect before it is ended; no control probe is lost.",
            l.traffic_secs
        ),
        LATENCY => format!(
            "Request to the UPDATE at the router, for single blocks and unblocks: p99 at most {} ms at rest and {} ms while the full table is being sent, over the whole run and in every interval of at least {} changes. Every change arrives, and nothing that was not asked for.",
            l.rest_p99_ms, l.load_p99_ms, l.latency_samples
        ),
        SESSIONS => "One BGP session for the whole run, by ironbgpd's counters, by the router's own record and on the wire.".into(),
        MEMORY => format!(
            "RSS grows at most {} % between the first and the last third of the cycles after warm-up (the first quarter), at rest and at its peak; a significant steady rise, projected over {} days, stays within {} times the first third's.",
            l.rss_growth_pct, l.operating_days, l.rss_budget_factor
        ),
        RESOURCES => format!(
            "Between the same thirds, open descriptors grow by at most {} and threads by at most {}, and the shared attribute sets at rest by at most {} (when the build publishes them). Nothing is left to send at the end of a quiet phase. No origination is refused. The state directory stays under {} bytes.",
            l.fd_growth, l.thread_growth, l.structure_growth, l.state_bytes
        ),
        LOGS => "Every WARN and ERROR type is on the reviewed list, within its count; no line was lost; every line can be read.".into(),
        PROCESS => "ironbgpd starts once, never panics, loses no task, and exits 0 when stopped at the end.".into(),
        MONITOR => format!(
            "No gap over {} s in the samples, {} s in the capture, {} s in the probes or {} s in the router's reads; no packet missing from the capture; the clock never moves by over {} ms between samples.",
            l.sample_gap, l.capture_gap, l.probe_gap, l.router_gap, l.clock_step_ms
        ),
        _ => format!(
            "Cycles for {} s, each phase and checkpoint of each recorded, every request answered without an error, and no early stop.",
            p.duration
        ),
    }
}

/// One thing judged: what was measured, and why it fails, if it does.
#[derive(Clone, Debug, Serialize)]
pub struct Finding {
    pub verdict: &'static str,
    pub what: String,
    pub measured: String,
    pub problem: Option<String>,
}

/// Per cycle, what the growth verdicts are taken from.
#[derive(Clone, Debug, Default, Serialize)]
pub struct CycleRow {
    pub cycle: usize,
    pub rest_rss: Option<f64>,
    pub peak_rss: Option<f64>,
    pub fds: Option<f64>,
    pub threads: Option<f64>,
    /// `ironbgpd_rib_shared_attribute_sets` at rest, when the build has it.
    pub shared_sets: Option<f64>,
    /// `ironbgpd_rib_attribute_records` at rest, when the build has it.
    pub attribute_records: Option<f64>,
    /// `ironbgpd_rib_peer_slots` at rest, in use plus allocated, when the
    /// build has it.
    pub peer_slots: Option<f64>,
    /// CPU seconds per second in the steady phase.
    pub steady_cpu: Option<f64>,
    /// The oldest change waiting to be sent, worst in the cycle, in seconds.
    pub oldest_pending: f64,
}

/// How far the latency measurement itself can be off.
#[derive(Clone, Debug, Default, Serialize)]
pub struct MeasurementError {
    /// From a mark's own time to its time in the capture.
    pub capture_p50_ms: f64,
    pub capture_p99_ms: f64,
    pub capture_worst_ms: f64,
    pub clock_step_ms: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Judged {
    pub passed: bool,
    /// The run did not get to its end: whatever else holds, it did not pass.
    pub incomplete: bool,
    pub failures: Vec<verdict::Failure>,
    pub findings: Vec<Finding>,
    pub latency: Vec<Summary>,
    pub latency_error: MeasurementError,
    pub cycles: Vec<CycleRow>,
    pub growth: BTreeMap<String, Growth>,
    pub log: Count,
    pub notes: Vec<String>,
}

/// A check that read no sample found nothing, which is not the same as
/// finding nothing wrong.
fn unseen(samples: &[&Sample]) -> Vec<String> {
    if samples.is_empty() {
        vec!["no samples".into()]
    } else {
        vec![]
    }
}

#[derive(Default)]
struct Out {
    findings: Vec<Finding>,
    notes: Vec<String>,
}

impl Out {
    /// Records one check: it fails with `problems`, if there are any.
    fn check(
        &mut self,
        verdict: &'static str,
        what: &str,
        measured: impl Into<String>,
        problems: &[String],
    ) {
        let problem = (!problems.is_empty()).then(|| {
            let first: Vec<&str> = problems.iter().take(5).map(String::as_str).collect();
            let more = problems.len().saturating_sub(5);
            format!(
                "{}{}",
                first.join("; "),
                if more > 0 {
                    format!("; and {more} more")
                } else {
                    String::new()
                }
            )
        });
        self.findings.push(Finding {
            verdict,
            what: what.to_owned(),
            measured: measured.into(),
            problem,
        });
    }

    /// The records of `verdict`, or a failure of it.
    fn need<T>(&mut self, verdict: &'static str, r: Result<T, String>) -> Option<T> {
        match r {
            Ok(v) => Some(v),
            Err(e) => {
                self.check(verdict, "its record", "nothing", &[e]);
                None
            }
        }
    }
}

/// Judges the run recorded in `dir`.
///
/// # Errors
///
/// When there is no plan to judge by.
pub fn judge(dir: &Path) -> Result<Judged, String> {
    let plan: Plan = rec::read_one(dir, rec::PLAN)?;
    if plan.schema != super::plan::SCHEMA {
        return Err(format!("plan.json: schema {:?}", plan.schema));
    }
    let (p, l) = (&plan.params, &plan.limits);
    let mut out = Out::default();
    if *l != Limits::agreed(p) {
        out.notes.push(
            "The limits are not the agreed ones (#286): this run is no evidence for them.".into(),
        );
    }
    if let Some(f) = &plan.fault {
        out.notes.push(format!(
            "A fault was injected on purpose: {f}. It must fail."
        ));
    }

    let phases = out
        .need(COMPLETE, rec::read::<Phase>(dir, rec::PHASES))
        .unwrap_or_default();
    let samples = out
        .need(MONITOR, rec::read::<Sample>(dir, rec::SAMPLES))
        .unwrap_or_default();
    let requests = out
        .need(COMPLETE, rec::read::<Request>(dir, rec::REQUESTS))
        .unwrap_or_default();
    let end = out.need(COMPLETE, rec::read_one::<End>(dir, rec::END));
    let incomplete = end.as_ref().is_none_or(|e| e.stopped.is_some());
    // Without its end, what there is of the run is judged.
    let end = end.unwrap_or_else(|| End {
        from: samples.first().map_or(plan.started, |s| s.t),
        until: samples.last().map_or(plan.started, |s| s.t),
        cycles: phases.iter().map(|p| p.cycle + 1).max().unwrap_or(0),
        stopped: None,
    });
    let asks: Vec<Ask> = requests
        .iter()
        .filter_map(|r| match r {
            Request::Ask(a) => Some(a.clone()),
            Request::Answer { .. } => None,
        })
        .collect();
    let inside: Vec<&Sample> = samples
        .iter()
        .filter(|s| s.t >= end.from && s.t <= end.until)
        .collect();

    complete(&mut out, p, &end, &phases, &requests);
    routes(&mut out, dir, p, &end);
    blocking(&mut out, dir, &plan, &asks, &phases, &end);
    let scan = capture(&mut out, dir, &plan, &asks, &phases, &end);
    let latency = latency(&mut out, l, &scan, &phases);
    sessions(&mut out, dir, &inside, &scan, l, &end);
    let cycles = cycles(&phases, &inside);
    let growth = grow(&mut out, l, &cycles, &phases);
    resources(&mut out, l, &cycles, &phases, &inside);
    let log = log(&mut out, dir, &inside);
    process(&mut out, dir, &inside, &log, &end);
    let step = samples_gap(&mut out, l, &inside, &end);

    let mut verdict = Verdict::new();
    for id in ALL {
        verdict.declare(id);
    }
    for f in &out.findings {
        verdict.record(AssertionResult {
            id: f.verdict.to_owned(),
            context: f.what.clone(),
            outcome: f.problem.clone().map_or(Outcome::Pass, Outcome::Fail),
            decided_at: end.until,
            evidence: vec![],
        });
    }
    let report = verdict.finish();
    Ok(Judged {
        passed: report.passed && !incomplete,
        incomplete,
        failures: report.failures,
        findings: out.findings,
        latency,
        latency_error: MeasurementError {
            clock_step_ms: step,
            ..scan.error
        },
        cycles,
        growth,
        log,
        notes: out.notes,
    })
}

fn complete(out: &mut Out, p: &Params, end: &End, phases: &[Phase], requests: &[Request]) {
    let mut bad = Vec::new();
    if let Some(why) = &end.stopped {
        bad.push(format!("stopped early: {why}"));
    }
    let spent = match (phases.first(), phases.last()) {
        (Some(a), Some(b)) => b.end - a.start,
        _ => 0.0,
    };
    if !phases
        .first()
        .zip(phases.last())
        .is_some_and(|(a, b)| p.long_enough(a.start, b.end))
    {
        bad.push(format!("cycles ran for {spent:.3} s of {} s", p.duration));
    }
    let want = (0..end.cycles).flat_map(|c| {
        [
            PhaseKind::Load,
            PhaseKind::Steady,
            PhaseKind::Burst,
            PhaseKind::Quiet,
        ]
        .map(|k| (c, k))
    });
    if !phases.iter().map(|p| (p.cycle, p.kind)).eq(want) {
        bad.push(format!(
            "the phases recorded are not {} whole cycles",
            end.cycles
        ));
    }
    out.check(
        COMPLETE,
        "cycles",
        format!("{} cycles in {spent:.0} s", end.cycles),
        &bad,
    );

    let mut open = BTreeSet::new();
    let (mut n, mut bad) = (0, Vec::new());
    // Requests refused with `ABORTED` and sent again: a cost the summary
    // shows, not a failure. One never accepted has an error.
    let (mut resent, mut refusals, mut most) = (0, 0, 0);
    for r in requests {
        match r {
            Request::Ask(a) => {
                n += 1;
                open.insert(a.seq);
            }
            Request::Answer {
                seq,
                error,
                refused,
                ..
            } => {
                open.remove(seq);
                if *refused > 0 {
                    resent += 1;
                    refusals += refused;
                    most = most.max(*refused);
                }
                if let Some(e) = error {
                    bad.push(format!("request {seq}: {e}"));
                }
            }
        }
    }
    if n == 0 {
        bad.push("no requests".into());
    }
    if !open.is_empty() {
        bad.push(format!("{} request(s) without an answer", open.len()));
    }
    let summary = if resent == 0 {
        format!("{n} requests")
    } else {
        format!(
            "{n} requests; {resent} refused and sent again ({refusals} refusals, at most {most} for one)"
        )
    };
    out.check(COMPLETE, "requests", summary, &bad);
    let done = performed::check(p, phases, requests);
    out.check(COMPLETE, "workload", done.summary, &done.problems);
}

fn routes(out: &mut Out, dir: &Path, p: &Params, end: &End) {
    let Some(all) = out.need(ROUTES, rec::read::<Checkpoint>(dir, rec::CHECKPOINTS)) else {
        return;
    };
    let mut want: Vec<String> = (0..end.cycles).map(|c| format!("cycle {c}")).collect();
    want.extend([FINAL.to_owned(), EMPTY.to_owned()]);
    let have: BTreeSet<&str> = all.iter().map(|c| c.label.as_str()).collect();
    let missing: Vec<String> = want
        .iter()
        .filter(|w| !have.contains(w.as_str()))
        .map(|w| format!("no checkpoint {w}"))
        .collect();
    out.check(
        ROUTES,
        "checkpoints",
        format!("{} taken", all.len()),
        &missing,
    );
    for c in &all {
        let mut bad = c.problems();
        if c.settled < p.settle {
            bad.push(format!(
                "read {:.1} s after the last request, not {} s",
                c.settled, p.settle
            ));
        }
        // What was asked for is never nothing until the end.
        if (c.expected == 0) != (c.label == EMPTY) {
            bad.push(format!("the list held {} routes", c.expected));
        }
        out.check(
            ROUTES,
            &c.label,
            format!("{} routes held, {} on the list", c.held, c.expected),
            &bad,
        );
    }
}

/// What the probe logs say.
pub(super) struct Probes {
    pub live: Live,
    /// Every judged change of the run.
    pub rows: Vec<Row>,
    /// When a probe was sent, and when one arrived, by address.
    pub sent: BTreeMap<String, Vec<f64>>,
    pub received: BTreeMap<String, Vec<f64>>,
}

/// The probe address `i` that is blocked while a load is being sent.
fn in_load(i: usize) -> String {
    net(Set::InLoad, i).addr.to_string()
}

/// Feeds the probe logs to the live probe judgement (`crate::live`) in the order of their
/// times, each mark before the probes sent after it.
pub(super) fn probes(dir: &Path, asks: &[Ask], settle: f64) -> Result<Probes, String> {
    let mut pairs = vec![
        (HELD.to_string(), HELD_CONTROL.to_string()),
        (TOGGLE.to_string(), TOGGLE_CONTROL.to_string()),
    ];
    pairs.extend((0..IN_LOAD_MAX).map(|i| (in_load(i), TOGGLE_CONTROL.to_string())));
    let mut live = Live::new(&pairs, settle);
    let open = |rel: &str| {
        std::fs::File::open(dir.join(rel))
            .map(|f| BufReader::new(f).lines())
            .map_err(|e| format!("{rel}: {e}"))
    };
    let (sent, mut recv) = (open(rec::SENT)?, open(rec::RECV)?.peekable());
    let mut marks = asks
        .iter()
        .filter_map(|a| match a.set {
            Set::Held => Some((HELD.to_string(), a)),
            Set::Toggle => Some((TOGGLE.to_string(), a)),
            Set::InLoad => Some((in_load(a.first), a)),
            _ => None,
        })
        .peekable();
    let line = |raw: &str| crate::probe::Join::line(raw);
    let mut out: [BTreeMap<String, Vec<f64>>; 2] = Default::default();
    let mut note = |side: usize, event: &str, l: &crate::probe::Line| {
        if l.event == event
            && let Some(dst) = &l.dst
        {
            match out[side].get_mut(dst) {
                Some(v) => v.push(l.t),
                None => drop(out[side].insert(dst.clone(), vec![l.t])),
            }
        }
    };
    let mut rows = Vec::new();
    for (n, raw) in sent.enumerate() {
        let raw = raw.map_err(|e| format!("{}: {e}", rec::SENT))?;
        let l = line(&raw).map_err(|e| format!("{} line {}: {e}", rec::SENT, n + 1))?;
        while let Some((dst, a)) = marks.next_if(|(_, a)| a.t <= l.t) {
            let op = if a.announce { Op::Block } else { Op::Unblock };
            live.mark(&dst, op, a.t)
                .map_err(|e| format!("{dst} {op:?} at {}: {e:?}", a.t))?;
        }
        live.sent_line(&raw)?;
        note(0, "sent", &l);
        while let Some(Ok(r)) =
            recv.next_if(|r| r.as_ref().is_ok_and(|r| line(r).is_ok_and(|r| r.t <= l.t)))
        {
            live.recv_line(&r)?;
            note(1, "recv", &line(&r)?);
        }
        if n % 1000 == 0 {
            live.advance();
            rows.extend(live.take_rows());
        }
    }
    for r in recv {
        let r = r.map_err(|e| format!("{}: {e}", rec::RECV))?;
        live.recv_line(&r)?;
        note(1, "recv", &line(&r)?);
    }
    live.advance();
    rows.extend(live.take_rows());
    if let Some((dst, a)) = marks.next() {
        return Err(format!("no probe was sent after {dst}'s change at {}", a.t));
    }
    let [sent, received] = out;
    Ok(Probes {
        live,
        rows,
        sent,
        received,
    })
}

/// The longest time without one of `times[dst]` in the run.
fn gap_of(times: &BTreeMap<String, Vec<f64>>, dst: &str, end: &End) -> (f64, f64) {
    let times = times.get(dst).map(Vec::as_slice).unwrap_or_default();
    longest_gap(times.iter().copied(), end.from, end.until)
}

/// Whether the probe logs are whole: the monitor's part.
fn probe_logs(out: &mut Out, p: &Probes, l: &Limits, blocks: usize, end: &End) {
    let mut bad = Vec::new();
    let mut worst = 0.0_f64;
    let to = [HELD, HELD_CONTROL, TOGGLE, TOGGLE_CONTROL].map(|a| a.to_string());
    for dst in to.into_iter().chain((0..blocks).map(in_load)) {
        let (gap, at) = gap_of(&p.sent, &dst, end);
        worst = worst.max(gap);
        if gap > l.probe_gap {
            bad.push(format!(
                "no probe sent to {dst} for {gap:.2} s from {at:.3}"
            ));
        }
    }
    let live = &p.live;
    if live.bad_lines() + live.held_receipts() > 0 {
        bad.push(format!(
            "{} unreadable and {} unmatched lines in the probe logs",
            live.bad_lines(),
            live.held_receipts()
        ));
    }
    if live.late_receipts() > 0 {
        bad.push(format!(
            "{} probes over {SETTLE} s late",
            live.late_receipts()
        ));
    }
    out.check(
        MONITOR,
        "probes",
        format!(
            "{} sent, longest gap {worst:.2} s",
            p.sent.values().map(Vec::len).sum::<usize>()
        ),
        &bad,
    );
}

/// Seconds after its send a probe counts as lost: the exporter's default.
pub(super) const SETTLE: f64 = 5.0;

fn blocking(out: &mut Out, dir: &Path, plan: &Plan, asks: &[Ask], phases: &[Phase], end: &End) {
    let (l, blocks) = (&plan.limits, plan.params.in_load);
    let Some(p) = out.need(BLOCKING, probes(dir, asks, SETTLE)) else {
        return;
    };
    probe_logs(out, &p, l, blocks, end);
    if blocks > 0 {
        in_a_load(out, &p, l, blocks, phases);
    }
    let Probes {
        live,
        rows,
        received,
        ..
    } = p;
    for (dst, control, name) in [
        (HELD, HELD_CONTROL, "the address blocked throughout"),
        (TOGGLE, TOGGLE_CONTROL, "the address toggled"),
    ] {
        let dst = dst.to_string();
        let mut bad = Vec::new();
        // A control that never arrived has lost nothing by the count below:
        // the path must be seen to work all along.
        let (gap, at) = gap_of(&received, &control.to_string(), end);
        if gap > l.probe_gap {
            bad.push(format!(
                "no control probe arrived for {gap:.2} s from {at:.3}"
            ));
        }
        let leaked = live.delivered_after_block(&dst);
        if leaked > 0 {
            bad.push(format!("{leaked} probe(s) delivered through a block"));
        }
        if live.control_lost(&dst) > 0 {
            bad.push(format!(
                "{} control probe(s) lost: the path itself failed",
                live.control_lost(&dst)
            ));
        }
        let mine: Vec<_> = rows.iter().filter(|r| r.dst == dst).collect();
        if mine.iter().all(|r| r.op != "block") {
            bad.push("no block of it was judged".into());
        }
        for (op, n) in live.pending().iter().filter(|(k, _)| k.0 == dst) {
            if *n > 0 {
                bad.push(format!("{n} {}(s) never decided", op.1));
            }
        }
        for r in &mine {
            match r.latency {
                None => bad.push(format!("the {} at {:.3} had no effect", r.op, r.t)),
                // Under a load or a burst the router applies what it has
                // received in its own time: reported, not limited.
                Some(s) if s > l.traffic_secs && at_rest(r.t, phases) => bad.push(format!(
                    "the {} at {:.3} took {s:.2} s to affect traffic",
                    r.op, r.t
                )),
                Some(_) => {}
            }
        }
        let worst = |op: &str| {
            mine.iter()
                .filter(|r| r.op == op)
                .filter_map(|r| r.latency)
                .fold(0.0, f64::max)
        };
        out.check(
            BLOCKING,
            name,
            format!(
                "{} changes; effect on traffic within {:.0} ms (blocks) and {:.0} ms (unblocks); {leaked} leaked",
                mine.len(),
                worst("block") * 1000.0,
                worst("unblock") * 1000.0
            ),
            &bad,
        );
    }
}

/// The blocks made while a load was being sent. How soon they take effect is
/// the router's doing as well, and is reported, not limited; that each does,
/// and then holds, is judged. Their unblocks are made once the router has
/// caught up, so they have the limit of any change at rest.
fn in_a_load(out: &mut Out, p: &Probes, l: &Limits, blocks: usize, phases: &[Phase]) {
    let mut bad = Vec::new();
    let (mut first, mut later) = (Vec::new(), Vec::new());
    let mut leaked = 0;
    for dst in (0..blocks).map(in_load) {
        leaked += p.live.delivered_after_block(&dst);
        for (op, n) in p.live.pending().iter().filter(|(k, _)| k.0 == dst) {
            if *n > 0 {
                bad.push(format!("{n} {}(s) of {dst} never decided", op.1));
            }
        }
        for r in p.rows.iter().filter(|r| r.dst == dst) {
            let Some(s) = r.latency else {
                bad.push(format!("the {} of {dst} at {:.3} had no effect", r.op, r.t));
                continue;
            };
            if r.op == "block" {
                let cycle = phases.iter().find(|p| p.start <= r.t && r.t < p.end);
                match cycle.map(|p| p.cycle) {
                    Some(0) => first.push(s * 1000.0),
                    _ => later.push(s * 1000.0),
                }
            } else if s > l.traffic_secs && at_rest(r.t, phases) {
                bad.push(format!(
                    "the {} of {dst} at {:.3} took {s:.2} s to affect traffic",
                    r.op, r.t
                ));
            }
        }
    }
    if leaked > 0 {
        bad.push(format!("{leaked} probe(s) delivered through a block"));
    }
    if first.is_empty() && later.is_empty() {
        bad.push("no block during a load was judged".into());
    }
    let of = |v: &mut Vec<f64>| {
        v.sort_by(f64::total_cmp);
        match v.last() {
            None => "none".to_owned(),
            Some(worst) => format!(
                "{} blocks, median {:.0} ms, worst {worst:.0} ms",
                v.len(),
                super::latency::percentile(v, 0.5)
            ),
        }
    };
    let said = format!(
        "effect on traffic (no limit): first load {}; later loads {}; {leaked} leaked",
        of(&mut first),
        of(&mut later)
    );
    out.check(BLOCKING, "blocked while a load is sent", said, &bad);
}

/// Outside every load and burst.
fn at_rest(t: f64, phases: &[Phase]) -> bool {
    !phases
        .iter()
        .any(|p| matches!(p.kind, PhaseKind::Load | PhaseKind::Burst) && p.start <= t && t < p.end)
}

/// What one pass over the capture gives the verdicts.
#[derive(Default)]
struct Scan {
    changes: Vec<super::latency::Change>,
    unasked: Vec<String>,
    /// Per cycle, when the last route of its load arrived.
    loads: BTreeMap<usize, f64>,
    session: Vec<(f64, String)>,
    error: MeasurementError,
    read: bool,
}

fn capture(
    out: &mut Out,
    dir: &Path,
    plan: &Plan,
    asks: &[Ask],
    phases: &[Phase],
    end: &End,
) -> Scan {
    let l = &plan.limits;
    let mut scan = Scan::default();
    let mut matcher = Matcher::new(asks.iter().cloned(), plan.params.pool);
    let mut marks: Vec<(f64, f64)> = Vec::new();
    // Each cycle's load, and when its bursts begin: until then a route of the
    // table that arrives for the first time in the cycle is the load's, even
    // after the controller has finished sending it.
    let loads: Vec<(usize, f64, f64)> = phases
        .iter()
        .filter(|p| p.kind == PhaseKind::Load)
        .map(|p| {
            let steady = phases
                .iter()
                .find(|s| s.cycle == p.cycle && s.kind == PhaseKind::Steady);
            (p.cycle, p.start, steady.map_or(p.end, |s| s.end))
        })
        .collect();
    // The last cycle, counted from 1, that each route was seen in: one sent
    // again does not make the load longer.
    let mut seen = vec![0usize; plan.params.routes];
    let read = std::fs::File::open(dir.join(rec::CAPTURE))
        .map_err(|e| format!("{}: {e}", rec::CAPTURE))
        .and_then(|f| {
            wire::read(BufReader::with_capacity(1 << 20, f), |e| match e {
                Event::Route {
                    t,
                    addr,
                    len,
                    announce,
                } => match locate(addr, len) {
                    Some((Set::Pool, i)) => matcher.arrived(i, announce, t),
                    Some((Set::Bulk, i)) if announce => {
                        let k = loads.partition_point(|l| l.1 <= t);
                        if let Some((cycle, _, until)) = k.checked_sub(1).map(|k| loads[k])
                            && t < until
                            && let Some(last) = seen.get_mut(i)
                            && *last != cycle + 1
                        {
                            *last = cycle + 1;
                            scan.loads.insert(cycle, t);
                        }
                    }
                    _ => {}
                },
                Event::Session { t, what } => scan.session.push((t, what)),
                Event::Mark { t, sent } => marks.push((t, sent)),
            })
        });
    let Some(stats) = out.need(MONITOR, read) else {
        return scan;
    };
    scan.read = true;
    let (gap, at) = longest_gap(marks.iter().map(|m| m.0), end.from, end.until);
    let mut bad = stats.problems.clone();
    if gap > l.capture_gap {
        bad.push(format!("no mark for {gap:.1} s from {at:.3}"));
    }
    let drops = std::fs::read_to_string(dir.join(rec::TCPDUMP))
        .ok()
        .and_then(|s| tcpdump_drops(&s));
    match drops {
        Some(0) => {}
        Some(n) => bad.push(format!("tcpdump dropped {n} packets")),
        None => bad.push("tcpdump never said how many packets it dropped".into()),
    }
    out.check(
        MONITOR,
        "capture",
        format!(
            "{} packets, {} octets, longest gap between marks {gap:.1} s",
            stats.packets, stats.octets
        ),
        &bad,
    );
    let mut delay: Vec<f64> = marks.iter().map(|(t, sent)| (t - sent) * 1000.0).collect();
    delay.sort_by(f64::total_cmp);
    scan.error = MeasurementError {
        capture_p50_ms: percentile(&delay, 0.5),
        capture_p99_ms: percentile(&delay, 0.99),
        capture_worst_ms: percentile(&delay, 1.0),
        clock_step_ms: 0.0,
    };
    (scan.changes, scan.unasked) = matcher.finish();
    scan
}

/// "N packets dropped by kernel", which tcpdump prints when it is stopped.
#[must_use]
pub fn tcpdump_drops(stderr: &str) -> Option<u64> {
    stderr.lines().find_map(|l| {
        l.trim()
            .strip_suffix(" packets dropped by kernel")
            .or_else(|| l.trim().strip_suffix(" packet dropped by kernel"))?
            .parse()
            .ok()
    })
}

fn latency(out: &mut Out, l: &Limits, scan: &Scan, phases: &[Phase]) -> Vec<Summary> {
    if !scan.read {
        out.check(LATENCY, "the capture", "nothing", &["there is none".into()]);
        return Vec::new();
    }
    out.check(
        LATENCY,
        "arrivals nobody asked for",
        scan.unasked.len().to_string(),
        &scan.unasked,
    );
    let placed: Vec<_> = scan
        .changes
        .iter()
        .filter_map(|c| place(c.asked, phases, &scan.loads).map(|(cycle, d)| (cycle, d, *c)))
        .collect();
    let summaries = summarise(&placed, l.latency_samples);
    for (during, limit) in [
        (During::Rest, l.rest_p99_ms),
        (During::Load, l.load_p99_ms),
        (During::Burst, f64::INFINITY),
    ] {
        let mine: Vec<&Summary> = summaries
            .iter()
            .filter(|s| s.during == during && s.kind == "all")
            .collect();
        let whole = mine.iter().find(|s| s.cycles.is_none());
        let mut bad = Vec::new();
        if let Some(w) = whole {
            if w.lost > 0 {
                bad.push(format!("{} change(s) never arrived", w.lost));
            }
            if w.changes < l.latency_samples && during != During::Burst {
                bad.push(format!(
                    "{} changes, {} needed for a p99",
                    w.changes, l.latency_samples
                ));
            }
        }
        for s in &mine {
            if s.p99_ms > limit {
                bad.push(format!(
                    "p99 {:.1} ms over {limit} ms {}",
                    s.p99_ms,
                    s.cycles.map_or("in the whole run".into(), |(a, b)| format!(
                        "in cycles {a} to {b}"
                    ))
                ));
            }
        }
        out.check(
            LATENCY,
            match during {
                During::Rest => "at rest",
                During::Load => "during a full load",
                During::Burst => "during bursts (no limit)",
            },
            whole.map_or_else(
                || "nothing".into(),
                |w| {
                    format!(
                        "{} changes: p50 {:.2}, p99 {:.2}, worst {:.2} ms",
                        w.changes, w.p50_ms, w.p99_ms, w.worst_ms
                    )
                },
            ),
            &bad,
        );
    }
    summaries
}

/// What one sample says is wrong with the session; also used while the run
/// goes on.
#[must_use]
pub fn session_problems(s: &Sample) -> Vec<String> {
    let get = |k: &str| s.daemon.get(k).copied();
    let mut bad = Vec::new();
    if get("ironbgpd_bgp_session_up").is_some_and(|v| v < 1.0) {
        bad.push(format!("ironbgpd's session was down at {:.3}", s.t));
    }
    for (k, most) in [
        ("ironbgpd_bgp_sessions_established_total", 1.0),
        ("ironbgpd_bgp_sessions_terminated_total", 0.0),
    ] {
        if let Some(v) = get(k).filter(|v| *v > most) {
            bad.push(format!("{k} was {v} at {:.3}", s.t));
        }
    }
    bad
}

fn sessions(out: &mut Out, dir: &Path, samples: &[&Sample], scan: &Scan, l: &Limits, end: &End) {
    let mut bad = unseen(samples);
    bad.extend(samples.iter().flat_map(|s| session_problems(s)));
    out.check(
        SESSIONS,
        "by ironbgpd",
        format!("{} samples", samples.len()),
        &bad,
    );

    if let Some(reads) = out.need(SESSIONS, rec::read::<RouterRead>(dir, rec::ROUTER)) {
        let good: Vec<&RouterRead> = reads
            .iter()
            .filter(|r| r.error.is_none() && r.t >= end.from && r.t <= end.until)
            .collect();
        let id = |r: &RouterRead| SessionIdentity {
            state: r.state.clone(),
            established_count: r.established_count,
            local_port: r.local_port,
            remote_port: r.remote_port,
            uptime_secs: r.uptime_secs,
        };
        let mut bad: Vec<String> = good
            .windows(2)
            .filter_map(|w| {
                check_continuity(&id(w[0]), &id(w[1]), |s| s == "Established")
                    .err()
                    .map(|e| format!("by {:.3}: {e}", w[1].t))
            })
            .collect();
        if good.len() < 2 {
            bad.push(format!("{} read(s) of the router", good.len()));
        }
        out.check(
            SESSIONS,
            "by the router",
            format!("{} reads", good.len()),
            &bad,
        );
        let (gap, at) = longest_gap(good.iter().map(|r| r.t), end.from, end.until);
        let bad = if gap > l.router_gap {
            vec![format!("no read for {gap:.1} s from {at:.3}")]
        } else {
            vec![]
        };
        out.check(
            MONITOR,
            "router reads",
            format!("{} reads, longest gap {gap:.1} s", good.len()),
            &bad,
        );
    }

    let mut bad: Vec<String> = scan
        .session
        .iter()
        .filter(|(t, _)| *t >= end.from && *t <= end.until)
        .map(|(t, what)| format!("{what} at {t:.3}"))
        .collect();
    if !scan
        .session
        .iter()
        .any(|(t, w)| *t < end.from && w.starts_with("OPEN"))
    {
        bad.push("the session's start is not in the capture".into());
    }
    out.check(
        SESSIONS,
        "on the wire",
        "opens, closes and NOTIFICATIONs",
        &bad,
    );
}

fn cycles(phases: &[Phase], samples: &[&Sample]) -> Vec<CycleRow> {
    let values = |from: f64, until: f64, k: &str| -> Vec<f64> {
        samples
            .iter()
            .filter(|s| s.t >= from && s.t <= until)
            .filter_map(|s| s.process.get(k).or_else(|| s.daemon.get(k)).copied())
            .collect()
    };
    let mut out: BTreeMap<usize, CycleRow> = BTreeMap::new();
    for p in phases {
        let row = out.entry(p.cycle).or_insert_with(|| CycleRow {
            cycle: p.cycle,
            ..CycleRow::default()
        });
        let oldest = values(
            p.start,
            p.end,
            "ironbgpd_bgp_outbound_oldest_pending_seconds",
        );
        row.oldest_pending = oldest.into_iter().fold(row.oldest_pending, f64::max);
        if p.kind == PhaseKind::Quiet {
            // The second half: what the last burst left has been returned.
            let from = f64::midpoint(p.start, p.end);
            row.rest_rss = median(&values(from, p.end, rec::RSS));
            row.fds = median(&values(from, p.end, rec::FDS));
            row.threads = median(&values(from, p.end, rec::THREADS));
            row.shared_sets = median(&values(from, p.end, rec::SHARED_SETS));
            row.attribute_records = median(&values(from, p.end, rec::ATTRIBUTE_RECORDS));
            row.peer_slots = median(&values(from, p.end, rec::PEER_SLOTS));
        } else {
            let peak = values(p.start, p.end, rec::RSS)
                .into_iter()
                .fold(f64::NEG_INFINITY, f64::max);
            if peak.is_finite() {
                row.peak_rss = Some(row.peak_rss.map_or(peak, |r| r.max(peak)));
            }
        }
        if p.kind == PhaseKind::Steady {
            let mut cpu = samples
                .iter()
                .filter(|s| s.t >= p.start && s.t <= p.end)
                .filter_map(|s| s.process.get(rec::CPU).map(|c| (s.t, *c)));
            if let Some(a) = cpu.next()
                && let Some(b) = cpu.next_back()
            {
                row.steady_cpu = Some((b.1 - a.1) / (b.0 - a.0));
            }
        }
    }
    out.into_values().collect()
}

/// The growth of one column, its time the start of the cycle's quiet phase.
fn column(
    cycles: &[CycleRow],
    phases: &[Phase],
    value: impl Fn(&CycleRow) -> Option<f64>,
) -> Result<Growth, String> {
    let points = cycles
        .iter()
        .filter_map(|c| {
            let t = phases
                .iter()
                .find(|p| p.cycle == c.cycle && p.kind == PhaseKind::Quiet)?
                .start;
            Some(
                value(c)
                    .map(|v| (t, v))
                    .ok_or_else(|| format!("no sample in cycle {}", c.cycle)),
            )
        })
        .collect::<Result<Vec<Point>, String>>()?;
    growth(&points)
}

type Pick = fn(&CycleRow) -> Option<f64>;

/// Structure counts the daemon publishes, when its build has them: at rest the
/// table is the same in every cycle, and so must they be.
const STRUCTURES: [(&str, &str, Pick); 3] = [
    ("shared attribute sets", rec::SHARED_SETS, |c| c.shared_sets),
    ("attribute records", rec::ATTRIBUTE_RECORDS, |c| {
        c.attribute_records
    }),
    ("Loc-RIB peer slots", rec::PEER_SLOTS, |c| c.peer_slots),
];

fn grow(
    out: &mut Out,
    l: &Limits,
    cycles: &[CycleRow],
    phases: &[Phase],
) -> BTreeMap<String, Growth> {
    const MIB: f64 = 1024.0 * 1024.0;
    let mut all = BTreeMap::new();
    let rss: [(&str, Pick); 2] = [
        ("RSS at rest", |c| c.rest_rss),
        ("peak RSS", |c| c.peak_rss),
    ];
    for (what, pick) in rss {
        let Some(g) = out.need(MEMORY, column(cycles, phases, pick)) else {
            continue;
        };
        let mut bad = Vec::new();
        if g.growth_pct > l.rss_growth_pct {
            bad.push(format!(
                "grew {:.2} %, over {} %",
                g.growth_pct, l.rss_growth_pct
            ));
        }
        let trend = match g.trend {
            Trend::NotJudged { hours } => {
                format!("trend not judged ({hours:.1} h of cycles)")
            }
            Trend::None => "no significant trend".into(),
            Trend::Rising { per_day } => {
                let then = g.last + per_day * l.operating_days;
                if then > l.rss_budget_factor * g.first {
                    bad.push(format!(
                        "rises steadily by {:.1} MiB a day: {:.0} MiB after {} days, over {} times {:.0} MiB",
                        per_day / MIB,
                        then / MIB,
                        l.operating_days,
                        l.rss_budget_factor,
                        g.first / MIB
                    ));
                }
                format!("rises steadily by {:.2} MiB a day", per_day / MIB)
            }
        };
        out.check(
            MEMORY,
            what,
            format!(
                "{:.1} to {:.1} MiB, {:+.2} %; {trend}",
                g.first / MIB,
                g.last / MIB,
                g.growth_pct
            ),
            &bad,
        );
        all.insert(what.to_owned(), g);
    }
    let counts: [(&str, Pick, f64); 2] = [
        ("open descriptors", |c| c.fds, l.fd_growth),
        ("threads", |c| c.threads, l.thread_growth),
    ];
    for (what, pick, limit) in counts {
        let Some(g) = out.need(RESOURCES, column(cycles, phases, pick)) else {
            continue;
        };
        let bad = if g.growth > limit {
            vec![format!("grew by {}, over {limit}", g.growth)]
        } else {
            vec![]
        };
        out.check(RESOURCES, what, format!("{} to {}", g.first, g.last), &bad);
        all.insert(what.to_owned(), g);
    }
    for (what, metric, pick) in STRUCTURES {
        if cycles.iter().all(|c| pick(c).is_none()) {
            out.notes.push(format!(
                "Not judged: {what} (`{metric}`), which this build does not publish."
            ));
            continue;
        }
        let Some(g) = out.need(RESOURCES, column(cycles, phases, pick)) else {
            continue;
        };
        let limit = l.structure_growth;
        let bad = if g.growth > limit {
            vec![format!("grew by {}, over {limit}", g.growth)]
        } else {
            vec![]
        };
        out.check(RESOURCES, what, format!("{} to {}", g.first, g.last), &bad);
        all.insert(what.to_owned(), g);
    }
    if all
        .values()
        .any(|g| matches!(g.trend, Trend::NotJudged { .. }))
    {
        out.notes.push(format!(
            "The run is too short to judge a slow trend (it takes {} h and {} cycles after warm-up): a leak too slow for the growth limit would not show.",
            super::growth::TREND_HOURS,
            super::growth::TREND_CYCLES
        ));
    }
    all
}

fn resources(
    out: &mut Out,
    l: &Limits,
    cycles: &[CycleRow],
    phases: &[Phase],
    samples: &[&Sample],
) {
    let mut bad = unseen(samples);
    // What is left to send; unknown unless both were read.
    let left = |s: &Sample| -> Option<f64> {
        let get = |k: &str| s.daemon.get(k).copied();
        Some(
            get("ironbgpd_bgp_outbound_pending_prefixes")?
                + get("ironbgpd_bgp_outbound_walk_prefixes_remaining")?,
        )
    };
    for p in phases.iter().filter(|p| p.kind == PhaseKind::Quiet) {
        let last = samples
            .iter()
            .rev()
            .filter(|s| s.t >= p.start && s.t <= p.end && p.end - s.t <= l.sample_gap)
            .find_map(|s| left(s));
        match last {
            None => bad.push(format!(
                "the queue was not read in the last {} s of cycle {}'s quiet phase",
                l.sample_gap, p.cycle
            )),
            Some(n) if n > 0.0 => bad.push(format!(
                "{n} prefixes still to send at the end of cycle {}",
                p.cycle
            )),
            Some(_) => {}
        }
    }
    let oldest = cycles.iter().map(|c| c.oldest_pending).fold(0.0, f64::max);
    out.check(
        RESOURCES,
        "outbound queue",
        format!("oldest change waited {oldest:.2} s in a sample"),
        &bad,
    );

    let most = samples.iter().filter_map(|s| s.state_bytes).max();
    let mut bad = Vec::new();
    match most {
        None => bad.push("never read".into()),
        Some(n) if n > l.state_bytes => bad.push(format!("{n} bytes, over {}", l.state_bytes)),
        Some(_) => {}
    }
    out.check(
        RESOURCES,
        "state directory",
        format!("at most {} bytes", most.unwrap_or(0)),
        &bad,
    );

    let mut bad = unseen(samples);
    let refused = samples
        .iter()
        .filter_map(|s| s.daemon.get("ironbgpd_originated_routes_refused_total"))
        .fold(0.0, |a: f64, b| a.max(*b));
    if refused > 0.0 {
        bad.push(format!("{refused} originations refused at the limit"));
    }
    out.check(RESOURCES, "originations refused", "by counter", &bad);
}

/// Reads a log into a [`Count`].
///
/// # Errors
///
/// When it cannot be read.
pub fn read_log(path: &Path) -> Result<Count, String> {
    let text = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut c = Count::default();
    for l in String::from_utf8_lossy(&text).lines() {
        c.line(l);
    }
    Ok(c)
}

fn log(out: &mut Out, dir: &Path, samples: &[&Sample]) -> Count {
    let Some(count) = out.need(LOGS, read_log(&dir.join(rec::LOG))) else {
        return Count::default();
    };
    let list = std::fs::read_to_string(dir.join(rec::REVIEWED))
        .map_err(|e| format!("{}: {e}", rec::REVIEWED))
        .and_then(|t| reviewed(&t));
    if let Some(list) = out.need(LOGS, list) {
        let n: u64 = count.types.values().map(|v| v.0).sum();
        out.check(
            LOGS,
            "WARN and ERROR lines",
            format!(
                "{n} of {} types in {} lines",
                count.types.len(),
                count.lines
            ),
            &count.unexplained(&list),
        );
    }
    let mut bad = count.unreadable.clone();
    if count.lines == 0 {
        bad.push("an empty log".into());
    }
    out.check(
        LOGS,
        "lines that can be read",
        count.lines.to_string(),
        &bad,
    );
    let mut bad = unseen(samples);
    let lost = count
        .types
        .iter()
        .filter(|(k, _)| k.message.contains(LINES_LOST));
    bad.extend(lost.map(|(_, v)| v.1.clone()));
    let dropped = samples
        .iter()
        .filter_map(|s| s.daemon.get("ironbgpd_log_lines_dropped_total"))
        .fold(0.0, |a: f64, b| a.max(*b));
    if dropped > 0.0 {
        bad.push(format!("ironbgpd counted {dropped} dropped lines"));
    }
    out.check(LOGS, "lost lines", dropped.to_string(), &bad);
    count
}

/// What one sample says is wrong with the process; also used while the run
/// goes on.
#[must_use]
pub fn process_problems(s: &Sample) -> Vec<String> {
    let mut bad = Vec::new();
    if let Some(n) = s
        .process
        .get(rec::FOUND)
        .filter(|n| (**n - 1.0).abs() > 0.5)
    {
        bad.push(format!("{n} ironbgpd processes at {:.3}", s.t));
    }
    for k in ["ironbgpd_panics_total", "ironbgpd_task_failures_total"] {
        if let Some(v) = s.daemon.get(k).filter(|v| **v > 0.0) {
            bad.push(format!("{k} was {v} at {:.3}", s.t));
        }
    }
    bad
}

fn process(out: &mut Out, dir: &Path, samples: &[&Sample], log: &Count, end: &End) {
    if let Some(ev) = out.need(PROCESS, rec::read::<ProcessEvent>(dir, rec::PROCESS)) {
        let mut bad = Vec::new();
        let starts = ev.iter().filter(|e| e.event == "start").count();
        if starts != 1 {
            bad.push(format!("{starts} starts"));
        }
        let exits: Vec<&ProcessEvent> = ev.iter().filter(|e| e.event == "exit").collect();
        match exits[..] {
            [e] if e.t < end.until => bad.push(format!(
                "exited with {:?} at {:.3}, before it was stopped",
                e.status, e.t
            )),
            [e] if e.status != Some(0) => {
                bad.push(format!("exited with {:?} when stopped", e.status));
            }
            [_] => {}
            _ => bad.push(format!("{} exits", exits.len())),
        }
        out.check(
            PROCESS,
            "starts and exits",
            format!("{starts} start(s), {} exit(s)", exits.len()),
            &bad,
        );
    }
    let mut bad = unseen(samples);
    bad.extend(samples.iter().flat_map(|s| process_problems(s)));
    bad.extend(log.panics.iter().cloned());
    let counted = samples
        .iter()
        .any(|s| s.daemon.contains_key("ironbgpd_panics_total"));
    out.check(
        PROCESS,
        "panics and lost tasks",
        if counted {
            "by log and counter"
        } else {
            "by log; this build has no panic counter"
        },
        &bad,
    );
}

/// The samples' completeness and the clock's steps. Returns the worst step.
fn samples_gap(out: &mut Out, l: &Limits, samples: &[&Sample], end: &End) -> f64 {
    let good: Vec<&&Sample> = samples.iter().filter(|s| s.complete()).collect();
    let (gap, at) = longest_gap(good.iter().map(|s| s.t), end.from, end.until);
    let mut bad = unseen(samples);
    if gap > l.sample_gap {
        let why = samples
            .iter()
            .filter(|s| s.t >= at && s.t <= at + gap)
            .flat_map(|s| &s.errors)
            .next();
        bad.push(format!(
            "no complete sample for {gap:.1} s from {at:.3}{}",
            why.map_or(String::new(), |w| format!(" ({w})"))
        ));
    }
    out.check(
        MONITOR,
        "samples",
        format!(
            "{} complete of {}, longest gap {gap:.1} s",
            good.len(),
            samples.len()
        ),
        &bad,
    );
    let step = samples
        .windows(2)
        .map(|w| (((w[1].t - w[0].t) - (w[1].mono - w[0].mono)) * 1000.0).abs())
        .fold(0.0, f64::max);
    let mut bad = unseen(samples);
    if step > l.clock_step_ms {
        bad.push(format!("moved {step:.1} ms between two samples"));
    }
    out.check(MONITOR, "clock", format!("at most {step:.2} ms"), &bad);
    step
}

/// The plan's half of the report: what will be judged, and by what.
#[must_use]
pub fn render_plan(plan: &Plan) -> String {
    let (p, l) = (&plan.params, &plan.limits);
    let paced = if p.load_rate > 0.0 {
        format!(" at up to {} routes/s", p.load_rate)
    } else {
        String::new()
    };
    let by = if p.urgent { " by the urgent calls" } else { "" };
    let mut o = String::from("# Origination soak\n\n");
    let _ = writeln!(
        o,
        "{} IPv4 routes; cycles for {} s, each a full load{}, {} s of {} single changes a second{}, {} s of bursts of {:?}, and {} s of quiet. Seed {}.\n",
        p.routes, p.duration, paced, p.steady, p.rate, by, p.burst, p.burst_sizes, p.quiet, p.seed
    );
    let _ = writeln!(
        o,
        "```json\n{}\n```\n",
        serde_json::to_string_pretty(&plan.facts).unwrap_or_default()
    );
    o.push_str("## Limits, written before the run\n\n");
    for id in ALL {
        let _ = writeln!(o, "- **{id}**: {}", requires(id, p, l));
    }
    o.push_str("\n## Disk expected\n\n");
    for d in &plan.disk {
        let _ = writeln!(o, "- {}: {:.1} MiB", d.what, mib(d.bytes));
    }
    let _ = writeln!(
        o,
        "- the run stops, incomplete, above {:.1} MiB",
        mib(plan.disk_limit)
    );
    o
}

#[allow(clippy::cast_precision_loss)]
fn mib(b: u64) -> f64 {
    b as f64 / 1024.0 / 1024.0
}

/// The whole report.
#[must_use]
pub fn render(plan: &Plan, j: &Judged) -> String {
    let mut o = render_plan(plan);
    let word = match (j.passed, j.incomplete) {
        (_, true) => "INCOMPLETE: not a pass",
        (true, _) => "PASS",
        _ => "FAIL",
    };
    let _ = writeln!(o, "\n## Result: {word}\n");
    for n in &j.notes {
        let _ = writeln!(o, "> {n}\n");
    }
    o.push_str("| Verdict | What | Measured | Result |\n|---|---|---|---|\n");
    for id in ALL {
        let mine: Vec<&Finding> = j.findings.iter().filter(|f| f.verdict == id).collect();
        if mine.is_empty() {
            let _ = writeln!(o, "| {id} | | nothing | **FAIL**: never judged |");
        }
        for f in mine {
            let _ = writeln!(
                o,
                "| {id} | {} | {} | {} |",
                f.what,
                f.measured.replace('|', "\\|"),
                f.problem.as_ref().map_or("pass".into(), |p| format!(
                    "**FAIL**: {}",
                    p.replace('|', "\\|")
                ))
            );
        }
    }
    o.push_str("\n## Latency, request to router (ms)\n\n| During | Changes | Cycles | Number | Never arrived | p50 | p99 | Worst |\n|---|---|---|---|---|---|---|---|\n");
    for s in &j.latency {
        let _ = writeln!(
            o,
            "| {:?} | {} | {} | {} | {} | {:.2} | {:.2} | {:.2} |",
            s.during,
            s.kind,
            s.cycles
                .map_or("all".into(), |(a, b)| format!("{a} to {b}")),
            s.changes,
            s.lost,
            s.p50_ms,
            s.p99_ms,
            s.worst_ms
        );
    }
    let e = &j.latency_error;
    let _ = writeln!(
        o,
        "\nThe measurement's own error: a datagram stamped and sent like a request reached the capture {:.3} ms later at the median, {:.3} ms at p99 and {:.3} ms at worst, and the clock moved by at most {:.2} ms between samples. The figures include the controller's client and are not corrected.",
        e.capture_p50_ms, e.capture_p99_ms, e.capture_worst_ms, e.clock_step_ms
    );
    o.push_str("\n## By cycle\n\n| Cycle | RSS at rest (MiB) | Peak RSS (MiB) | Descriptors | Threads | Steady CPU (cores) | Oldest waiting (s) |\n|---|---|---|---|---|---|---|\n");
    let cell = |v: Option<f64>, div: f64| v.map_or("none".into(), |v| format!("{:.2}", v / div));
    for c in &j.cycles {
        let _ = writeln!(
            o,
            "| {} | {} | {} | {} | {} | {} | {:.3} |",
            c.cycle,
            cell(c.rest_rss, 1_048_576.0),
            cell(c.peak_rss, 1_048_576.0),
            cell(c.fds, 1.0),
            cell(c.threads, 1.0),
            cell(c.steady_cpu, 1.0),
            c.oldest_pending
        );
    }
    if let Some(g) = j.growth.values().next() {
        let _ = writeln!(
            o,
            "\nThe first {} cycle(s) are warm-up: shown, not judged.",
            g.warm_up
        );
    }
    o.push_str("\n## WARN and ERROR lines by type\n\n");
    if j.log.types.is_empty() {
        o.push_str("None.\n");
    }
    for (k, (n, _)) in &j.log.types {
        let _ = writeln!(o, "- {n} of {} `{}`: {}", k.level, k.target, k.message);
    }
    o
}

/// The router's peer, the speaker.
#[must_use]
pub fn speaker() -> IpAddr {
    IpAddr::V4(crate::judge::model::SPEAKER_V4)
}
