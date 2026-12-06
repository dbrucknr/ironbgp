//! The probe judgement of [`crate::probe`], made live: the observe lab's
//! probe exporter (`pathvector-lab probe-exporter`, `lab/observe/README.md`).
//!
//! It reads the same two logs a run's report reads, the sender's (every
//! datagram sent: dst, seq, send time) and the sink's (every datagram
//! received), as they grow. Both reach it over a channel that is not the
//! probed path (files on a shared volume), so a probe lost in the network is
//! still in the sender's log: nothing about the sender's timeline is
//! inferred from the probes that arrive. The joining and the judging are
//! [`Join`], [`block_window`] and [`unblock_window`] themselves; this module
//! only decides *when* a window's result is final, and then reports exactly
//! what they return for it.
//!
//! The rules that make a result final are properties of the logs, not
//! tuned values:
//!
//! - A receipt is applied once the sender's log has a line sent at or after
//!   its receive time (or the sender has stopped), so the probe it is for is
//!   already in the join; one that is not was never sent (unexpected).
//! - A probe's fate is final once the sink's log has reached its send time
//!   plus `settle`. A receipt later than that is not applied: it is counted
//!   (`pv_lab_probe_late_receipts_total`), by [`offline`] too.
//! - A block window `[block t, unblock t)` is final once its unblock is
//!   marked, the sender's log has reached the unblock's t, and every probe of
//!   the window is final. Its block latency is `effective_within`, and its
//!   deliveries after the block `delivered_after_block`.
//! - An unblock's window ends at the next block mark. Its latency is final
//!   once its first delivered probe (in send order) and every probe before it
//!   are final and, if the next block is not marked yet, that probe's send
//!   time plus `settle` is behind the sink's log: a mark must be posted within
//!   `settle` of its t, and a later one is refused
//!   (`pv_lab_probe_late_marks_total`). With nothing delivered, it is
//!   unresolved once the next block is marked and every probe before it is
//!   final; until then it is pending.
//! - Nothing is guessed: if either log stops growing, results wait
//!   (`pv_lab_probe_pending`), and `pv_lab_probe_log_lag_seconds` shows how
//!   far behind each log is.
//!
//! Each rule is one function ([`applies`], [`late`], [`final_at`],
//! [`block_final`], [`unblock_final`]) that the live judgement and
//! [`offline`] both call, so the two cannot judge a log differently: a
//! snapshot of logs still being written is judged offline exactly as live
//! judges them at that point.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;

use serde::Serialize;

use crate::probe::{Join, Line, Probe, block_window, unblock_window};

/// Whether a sink line received at `recv_t` is applied: the sender's log has
/// reached `recv_t` (`send_clock`), or the sender has stopped. Until then it
/// is held.
#[must_use]
pub fn applies(recv_t: f64, send_clock: f64, sender_stopped: bool) -> bool {
    sender_stopped || recv_t <= send_clock
}

/// Whether a receipt at `recv_t` of a probe sent at `sent` is late: after
/// the probe's fate was final. A late receipt is counted, not applied.
#[must_use]
pub fn late(recv_t: f64, sent: f64, settle: f64) -> bool {
    recv_t - sent > settle
}

/// Whether the fate of a probe sent at `sent` is final: the sink's log has
/// reached (`recv_clock`: the latest receive time applied) `sent + settle`.
#[must_use]
pub fn final_at(sent: f64, settle: f64, recv_clock: f64) -> bool {
    sent + settle <= recv_clock
}

/// Whether a block window ending at the unblock mark `until` is final: the
/// sender's log has reached `until`, and every probe sent before it is final.
#[must_use]
pub fn block_final(until: f64, send_clock: f64, fin: impl Fn(f64) -> bool) -> bool {
    send_clock >= until && fin(until)
}

/// What applying a sink line did ([`apply_recv_line`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    /// The first receipt of a probe the sender sent: joined.
    First,
    /// A receipt after its probe's fate was final ([`late`]): counted, not
    /// applied.
    Late,
    /// A second receipt: the first one's time stands.
    Duplicate,
    /// Any other sink line (start, stop, an unexpected datagram): joined.
    Other,
}

/// Applies a sink line to `join`, as both judgements do. `forgotten` says
/// whether a probe the join no longer holds was sent (its receipt is then
/// late, not unexpected).
///
/// # Errors
///
/// If it is not a sink record ([`Join::recv`]).
pub fn apply_recv_line(
    join: &mut Join,
    l: &Line,
    settle: f64,
    forgotten: impl Fn(&str, u64) -> bool,
) -> Result<Applied, String> {
    if l.event == "recv"
        && let (Some(dst), Some(seq)) = (&l.dst, l.seq)
    {
        match join.probe(dst, seq) {
            Some(p) if late(l.t, p.sent, settle) => return Ok(Applied::Late),
            Some(p) if p.received.is_some() => return Ok(Applied::Duplicate),
            Some(_) => {
                join.recv(l)?;
                return Ok(Applied::First);
            }
            None if forgotten(dst, seq) => return Ok(Applied::Late),
            None => {}
        }
    }
    join.recv(l)?;
    Ok(Applied::Other)
}

/// The latency of the unblock at `t` whose window ends at the next block
/// mark `next` (None: not marked yet), once final: `Some(None)` is final and
/// unresolved; None, not final yet. `fin` is [`final_at`] at the current
/// state of the logs.
#[must_use]
pub fn unblock_final(
    probes: &[Probe],
    t: f64,
    next: Option<f64>,
    send_clock: f64,
    fin: impl Fn(f64) -> bool,
) -> Option<Option<f64>> {
    let end = next.unwrap_or(f64::INFINITY);
    for p in probes.iter().filter(|p| p.sent >= t && p.sent < end) {
        if p.received.is_some() {
            // Final once nothing before it can still arrive (checked below,
            // in order) and no block mark can still end the window before
            // it.
            if next.is_some() || fin(p.sent) {
                return Some(unblock_window(probes, t, end).restored_within);
            }
            return None;
        }
        if !fin(p.sent) {
            return None;
        }
    }
    // Nothing delivered: unresolved once the window is closed and every
    // probe of it is in the sender's log and final.
    match next {
        Some(n) if block_final(n, send_clock, fin) => Some(None),
        _ => None,
    }
}

/// Upper bounds of the latency histograms' buckets, in seconds.
pub const BUCKETS: [f64; 21] = [
    0.001, 0.002, 0.003, 0.005, 0.0075, 0.01, 0.015, 0.02, 0.03, 0.05, 0.075, 0.1, 0.15, 0.2, 0.3,
    0.5, 0.75, 1.0, 2.0, 5.0, 10.0,
];

/// One judged mark, as `/cycles` returns it. `latency` is None for an
/// unresolved one.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Row {
    pub dst: String,
    pub op: &'static str,
    pub t: f64,
    pub latency: Option<f64>,
}

#[derive(Debug, Default, Clone)]
struct Histogram {
    counts: [u64; BUCKETS.len()],
    count: u64,
    sum: f64,
}

impl Histogram {
    fn observe(&mut self, v: f64) {
        self.count += 1;
        self.sum += v;
        for (c, b) in self.counts.iter_mut().zip(BUCKETS) {
            if v <= b {
                *c += 1;
            }
        }
    }

    fn render(&self, name: &str, labels: &str, out: &mut String) {
        for (b, c) in BUCKETS.iter().zip(self.counts) {
            let _ = writeln!(out, "{name}_bucket{{{labels},le=\"{b}\"}} {c}");
        }
        let _ = writeln!(out, "{name}_bucket{{{labels},le=\"+Inf\"}} {}", self.count);
        let _ = writeln!(out, "{name}_sum{{{labels}}} {:.9}", self.sum);
        let _ = writeln!(out, "{name}_count{{{labels}}} {}", self.count);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Op {
    Block,
    Unblock,
}

impl Op {
    fn name(self) -> &'static str {
        match self {
            Op::Block => "block",
            Op::Unblock => "unblock",
        }
    }
}

/// Why a mark was refused.
#[derive(Debug, PartialEq)]
pub enum MarkError {
    NotATarget,
    /// Posted more than `settle` after its t: results it could change may be
    /// final already.
    Late,
}

#[derive(Debug, Default)]
struct Target {
    control: String,
    /// Blocks not judged yet: (block t, unblock t once marked).
    blocks: Vec<(f64, Option<f64>)>,
    /// Unblocks not judged yet: (unblock t, next block t once marked).
    unblocks: Vec<(f64, Option<f64>)>,
    hist: BTreeMap<Op, Histogram>,
    last: BTreeMap<Op, f64>,
    marks: BTreeMap<Op, u64>,
    unresolved: BTreeMap<Op, u64>,
    delivered_after_block: usize,
    received: u64,
    received_control: u64,
    control_lost: u64,
    /// Control probes sent before this have had their fate counted.
    control_judged: f64,
    /// Whether a judged control probe was received.
    control_up: bool,
}

/// The live judgement of one sender's and one sink's logs.
#[derive(Debug)]
pub struct Live {
    settle: f64,
    /// Seconds of final probes kept in memory, behind the sink's log.
    keep: f64,
    join: Join,
    targets: BTreeMap<String, Target>,
    /// The latest send time in the sender's log.
    send_clock: f64,
    /// The latest receive time applied from the sink's log.
    recv_clock: f64,
    /// Sink lines waiting for the sender's log to reach them.
    held: VecDeque<Line>,
    /// Per dst, the highest seq forgotten (`keep`), to tell a very late
    /// receipt from an unexpected one.
    forgotten: BTreeMap<String, u64>,
    late_receipts: u64,
    late_marks: u64,
    rows: VecDeque<Row>,
}

const ROWS_KEPT: usize = 10_000;

impl Live {
    /// `pairs`: (target, control) destinations. `settle`: seconds after its
    /// send a probe's fate is final.
    #[must_use]
    pub fn new(pairs: &[(String, String)], settle: f64) -> Self {
        let targets = pairs
            .iter()
            .map(|(t, c)| {
                (
                    t.clone(),
                    Target {
                        control: c.clone(),
                        control_judged: f64::NEG_INFINITY,
                        ..Target::default()
                    },
                )
            })
            .collect();
        Live {
            settle,
            keep: (4.0 * settle).max(60.0),
            join: Join::default(),
            targets,
            send_clock: f64::NEG_INFINITY,
            recv_clock: f64::NEG_INFINITY,
            held: VecDeque::new(),
            forgotten: BTreeMap::new(),
            late_receipts: 0,
            late_marks: 0,
            rows: VecDeque::new(),
        }
    }

    /// Adds a line of the sender's log.
    ///
    /// # Errors
    ///
    /// If it is not a sender record.
    pub fn sent_line(&mut self, raw: &str) -> Result<(), String> {
        let l = Join::line(raw)?;
        self.join.sent(&l)?;
        self.send_clock = self.send_clock.max(l.t);
        self.apply_held()
    }

    /// Adds a line of the sink's log. It is applied once the sender's log
    /// reaches it.
    ///
    /// # Errors
    ///
    /// If it is not a sink record.
    pub fn recv_line(&mut self, raw: &str) -> Result<(), String> {
        self.held.push_back(Join::line(raw)?);
        self.apply_held()
    }

    fn apply_held(&mut self) -> Result<(), String> {
        let all = self.join.streams.sender_stopped;
        while self
            .held
            .front()
            .is_some_and(|l| applies(l.t, self.send_clock, all))
        {
            let l = self.held.pop_front().expect("front");
            self.apply_recv(&l)?;
        }
        Ok(())
    }

    fn apply_recv(&mut self, l: &Line) -> Result<(), String> {
        self.recv_clock = self.recv_clock.max(l.t);
        let forgotten = &self.forgotten;
        let applied = apply_recv_line(&mut self.join, l, self.settle, |dst, seq| {
            forgotten.get(dst).is_some_and(|&f| seq <= f)
        })?;
        match (applied, &l.dst) {
            (Applied::Late, _) => self.late_receipts += 1,
            (Applied::First, Some(dst)) => {
                if let Some(t) = self.targets.get_mut(dst) {
                    t.received += 1;
                } else if let Some(t) = self.targets.values_mut().find(|t| t.control == *dst) {
                    t.received_control += 1;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Whether a mark of `dst` at `t` would be accepted now, without applying
    /// it ([`Live::mark`] with nothing in between accepts it). A late mark of a
    /// target is counted.
    ///
    /// # Errors
    ///
    /// If `dst` is not a target, or the mark is late (see the module doc).
    pub fn admit_mark(&mut self, dst: &str, t: f64) -> Result<(), MarkError> {
        if t + self.settle <= self.recv_clock {
            if self.targets.contains_key(dst) {
                self.late_marks += 1;
            }
            return Err(MarkError::Late);
        }
        if self.targets.contains_key(dst) {
            Ok(())
        } else {
            Err(MarkError::NotATarget)
        }
    }

    /// Marks a block or unblock of `dst` requested at `t`.
    ///
    /// # Errors
    ///
    /// As [`Live::admit_mark`].
    ///
    /// # Panics
    ///
    /// Never: `dst` was looked up first.
    pub fn mark(&mut self, dst: &str, op: Op, t: f64) -> Result<(), MarkError> {
        self.admit_mark(dst, t)?;
        let tg = self.targets.get_mut(dst).expect("a target");
        *tg.marks.entry(op).or_default() += 1;
        match op {
            Op::Block => {
                // A block with no unblock has no window (as in a run's
                // report): it is replaced by this one, unresolved.
                let open: Vec<f64> = tg
                    .blocks
                    .iter()
                    .filter(|b| b.1.is_none())
                    .map(|b| b.0)
                    .collect();
                tg.blocks.retain(|b| b.1.is_some());
                for b in open {
                    self.record(dst, Op::Block, b, None);
                }
                let tg = self.targets.get_mut(dst).expect("a target");
                for u in &mut tg.unblocks {
                    u.1.get_or_insert(t);
                }
                tg.blocks.push((t, None));
            }
            Op::Unblock => {
                for b in &mut tg.blocks {
                    b.1.get_or_insert(t);
                }
                tg.unblocks.push((t, None));
            }
        }
        Ok(())
    }

    fn final_at(&self, sent: f64) -> bool {
        final_at(sent, self.settle, self.recv_clock)
    }

    /// Judges every window whose result is final, and forgets probes no
    /// longer needed.
    pub fn advance(&mut self) {
        let names: Vec<String> = self.targets.keys().cloned().collect();
        for dst in &names {
            self.advance_target(dst);
        }
        self.forget();
    }

    fn record(&mut self, dst: &str, op: Op, t: f64, latency: Option<f64>) {
        let tg = self.targets.get_mut(dst).expect("a target");
        match latency {
            Some(v) => {
                tg.hist.entry(op).or_default().observe(v);
                tg.last.insert(op, v);
            }
            None => *tg.unresolved.entry(op).or_default() += 1,
        }
        self.rows.push_back(Row {
            dst: dst.to_string(),
            op: op.name(),
            t,
            latency,
        });
        while self.rows.len() > ROWS_KEPT {
            self.rows.pop_front();
        }
    }

    fn advance_target(&mut self, dst: &str) {
        let empty = Vec::new();
        let probes: &[Probe] = self.join.streams.by_dst.get(dst).unwrap_or(&empty);
        let mut done = Vec::new();
        for &(t, until) in &self.targets[dst].blocks {
            let Some(until) = until else { continue };
            if block_final(until, self.send_clock, |s| self.final_at(s)) {
                done.push((t, block_window(probes, t, until)));
            }
        }
        let mut unblocks = Vec::new();
        for &(t, next) in &self.targets[dst].unblocks {
            if let Some(latency) =
                unblock_final(probes, t, next, self.send_clock, |s| self.final_at(s))
            {
                unblocks.push((t, latency));
            }
        }
        for (t, w) in done {
            let tg = self.targets.get_mut(dst).expect("a target");
            tg.blocks.retain(|b| b.0.to_bits() != t.to_bits());
            tg.delivered_after_block += w.delivered_after_block;
            self.record(dst, Op::Block, t, w.effective_within);
        }
        for (t, latency) in unblocks {
            self.targets
                .get_mut(dst)
                .expect("a target")
                .unblocks
                .retain(|u| u.0.to_bits() != t.to_bits());
            self.record(dst, Op::Unblock, t, latency);
        }

        // Control probes whose fate is final: lost unless received, once
        // one sent before has been (the path was up: the probes the sender
        // sent before the sink or the route was there are not losses).
        let control = self.targets[dst].control.clone();
        let cprobes: &[Probe] = self.join.streams.by_dst.get(&control).unwrap_or(&empty);
        let from = self.targets[dst].control_judged;
        let (mut lost, mut judged, mut up) = (0, from, self.targets[dst].control_up);
        for p in cprobes.iter().filter(|p| p.sent > from) {
            if !self.final_at(p.sent) {
                break;
            }
            up |= p.received.is_some();
            lost += u64::from(up && p.received.is_none());
            judged = p.sent;
        }
        let tg = self.targets.get_mut(dst).expect("a target");
        tg.control_lost += lost;
        tg.control_judged = judged;
        tg.control_up = up;
    }

    fn forget(&mut self) {
        let horizon = self.recv_clock - self.keep;
        let dsts: Vec<String> = self.join.streams.by_dst.keys().cloned().collect();
        for dst in dsts {
            let mut before = horizon;
            if let Some(tg) = self.targets.get(&dst) {
                for &(t, _) in tg.blocks.iter().chain(&tg.unblocks) {
                    before = before.min(t);
                }
            }
            if let Some(tg) = self.targets.values().find(|t| t.control == dst) {
                before = before.min(tg.control_judged);
            }
            let v = &self.join.streams.by_dst[&dst];
            if let Some(last) = v.iter().take_while(|p| p.sent < before).last() {
                self.forgotten.insert(dst.clone(), last.seq);
                self.join.drop_before(&dst, before);
            }
        }
    }

    /// The judged marks made at or after `since`, oldest first (`latency`
    /// null: unresolved).
    #[must_use]
    pub fn cycles(&self, since: f64) -> Vec<&Row> {
        let mut rows: Vec<&Row> = self.rows.iter().filter(|r| r.t >= since).collect();
        rows.sort_by(|a, b| a.t.total_cmp(&b.t));
        rows
    }

    /// Every judged mark, unresolved ones included, in judgement order.
    #[must_use]
    pub fn rows(&self) -> Vec<Row> {
        self.rows.iter().cloned().collect()
    }

    /// Marks not judged yet, per target and op.
    #[must_use]
    pub fn pending(&self) -> BTreeMap<(String, &'static str), usize> {
        let mut out = BTreeMap::new();
        for (dst, tg) in &self.targets {
            out.insert((dst.clone(), "block"), tg.blocks.len());
            out.insert((dst.clone(), "unblock"), tg.unblocks.len());
        }
        out
    }

    /// Deliveries after the block over every judged window of `dst`.
    #[must_use]
    pub fn delivered_after_block(&self, dst: &str) -> usize {
        self.targets.get(dst).map_or(0, |t| t.delivered_after_block)
    }

    /// Control probes of `dst`'s pair judged lost.
    #[must_use]
    pub fn control_lost(&self, dst: &str) -> u64 {
        self.targets.get(dst).map_or(0, |t| t.control_lost)
    }

    #[must_use]
    pub fn late_receipts(&self) -> u64 {
        self.late_receipts
    }

    #[must_use]
    pub fn late_marks(&self) -> u64 {
        self.late_marks
    }

    /// Probes held in memory, over every destination.
    #[must_use]
    pub fn kept(&self) -> usize {
        self.join.streams.by_dst.values().map(Vec::len).sum()
    }

    /// The Prometheus text exposition, at wall-clock time `now`.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn render(&self, now: f64) -> String {
        let mut o = String::new();
        let ops = [Op::Block, Op::Unblock];
        for (op, help) in [
            (
                Op::Block,
                "First lost target probe's send time minus the block RPC time (probe.rs block_window effective_within).",
            ),
            (
                Op::Unblock,
                "First delivered target probe's receive time minus the unblock RPC time (probe.rs unblock_window restored_within).",
            ),
        ] {
            let name = format!("pv_lab_probe_{}_seconds", op.name());
            let _ = writeln!(o, "# HELP {name} {help}");
            let _ = writeln!(o, "# TYPE {name} histogram");
            for (dst, tg) in &self.targets {
                tg.hist.get(&op).cloned().unwrap_or_default().render(
                    &name,
                    &format!("dst=\"{dst}\""),
                    &mut o,
                );
            }
        }
        let mut family = |name: &str, kind: &str, help: &str, rows: Vec<(String, String)>| {
            let _ = writeln!(o, "# HELP {name} {help}");
            let _ = writeln!(o, "# TYPE {name} {kind}");
            for (labels, v) in rows {
                if labels.is_empty() {
                    let _ = writeln!(o, "{name} {v}");
                } else {
                    let _ = writeln!(o, "{name}{{{labels}}} {v}");
                }
            }
        };
        let per_op = |f: &dyn Fn(&Target, Op) -> String| -> Vec<(String, String)> {
            self.targets
                .iter()
                .flat_map(|(dst, tg)| {
                    ops.iter()
                        .map(move |&op| (format!("dst=\"{dst}\",op=\"{}\"", op.name()), f(tg, op)))
                })
                .collect()
        };
        family(
            "pv_lab_probe_last_seconds",
            "gauge",
            "The latest judged latency of each kind.",
            per_op(&|tg, op| tg.last.get(&op).map_or("NaN".into(), f64::to_string)),
        );
        family(
            "pv_lab_probe_marks_total",
            "counter",
            "Blocks and unblocks marked by the driver.",
            per_op(&|tg, op| tg.marks.get(&op).copied().unwrap_or(0).to_string()),
        );
        family(
            "pv_lab_probe_unresolved_total",
            "counter",
            "Marks judged with no latency: a block with nothing lost in its window (or no unblock), an unblock with nothing delivered before the next block.",
            per_op(&|tg, op| tg.unresolved.get(&op).copied().unwrap_or(0).to_string()),
        );
        family(
            "pv_lab_probe_pending",
            "gauge",
            "Marks not judged yet: their windows are not final (see pv_lab_probe_log_lag_seconds).",
            per_op(&|tg, op| {
                match op {
                    Op::Block => tg.blocks.len(),
                    Op::Unblock => tg.unblocks.len(),
                }
                .to_string()
            }),
        );
        let mut received = Vec::new();
        for (dst, tg) in &self.targets {
            received.push((
                format!("dst=\"{dst}\",role=\"target\""),
                tg.received.to_string(),
            ));
            received.push((
                format!("dst=\"{}\",role=\"control\"", tg.control),
                tg.received_control.to_string(),
            ));
        }
        family(
            "pv_lab_probe_received_total",
            "counter",
            "Probes the sink received (each probe once; receipts later than --settle excluded).",
            received,
        );
        family(
            "pv_lab_probe_control_lost_total",
            "counter",
            "Control probes in the sender's log never received within --settle, after the first that was (must stay 0).",
            self.targets
                .values()
                .map(|tg| {
                    (
                        format!("dst=\"{}\"", tg.control),
                        tg.control_lost.to_string(),
                    )
                })
                .collect(),
        );
        family(
            "pv_lab_probe_delivered_after_block",
            "gauge",
            "Target probes of a block window delivered after its first lost one (probe.rs block_window), over every judged window. Must stay 0.",
            self.targets
                .iter()
                .map(|(dst, tg)| {
                    (
                        format!("dst=\"{dst}\""),
                        tg.delivered_after_block.to_string(),
                    )
                })
                .collect(),
        );
        family(
            "pv_lab_probe_late_receipts_total",
            "counter",
            "Receipts more than --settle after their send: not applied, so live results may differ from a report of the same logs. Must stay 0.",
            vec![(String::new(), self.late_receipts.to_string())],
        );
        family(
            "pv_lab_probe_late_marks_total",
            "counter",
            "Marks refused because they were posted more than --settle after their t. Must stay 0.",
            vec![(String::new(), self.late_marks.to_string())],
        );
        family(
            "pv_lab_probe_unexpected_total",
            "counter",
            "Datagrams the sink could not decode, or for a (dst, seq) the sender never logged.",
            vec![(String::new(), self.join.streams.unexpected.to_string())],
        );
        let s = &self.join.streams;
        family(
            "pv_lab_probe_sink_up",
            "gauge",
            "1 while the sink's log says it runs.",
            vec![(
                String::new(),
                u8::from(s.sink_started && !s.sink_stopped).to_string(),
            )],
        );
        let lag = |c: f64| {
            if c.is_finite() {
                (now - c).to_string()
            } else {
                "NaN".into()
            }
        };
        family(
            "pv_lab_probe_log_lag_seconds",
            "gauge",
            "Wall-clock time minus the latest time in each log (sent: send times; recv: receive times applied). Results wait while it grows.",
            vec![
                ("log=\"sent\"".into(), lag(self.send_clock)),
                ("log=\"recv\"".into(), lag(self.recv_clock)),
            ],
        );
        family(
            "pv_lab_probe_held_receipts",
            "gauge",
            "Sink lines waiting for the sender's log to reach their time.",
            vec![(String::new(), self.held.len().to_string())],
        );
        o
    }
}

/// A run's judgement from its logs as they are now (whole, or a snapshot
/// taken while they were written), by the same rules as the live judgement
/// ([`applies`], [`late`], [`final_at`], [`block_final`], [`unblock_final`],
/// [`apply_recv_line`]) and with windows judged by [`block_window`] and
/// [`unblock_window`] directly: the reference the live judgement is tested
/// against, and the `probe-judge` subcommand's output.
///
/// It does not share the live judgement's incremental state (when each
/// window is looked at, what is forgotten): it applies the rules once, to the
/// logs as they stand. Marks are `(dst, op, t)` in the order they were made.
/// A block's window is up to the next unblock (a block followed by another
/// block is unresolved; one with no mark after it is pending); an unblock's,
/// up to the next block. A probe whose fate is not final yet is counted in
/// `not_final`, never as lost; a mark whose result is not, in `pending`.
#[must_use]
pub fn offline(
    sent_log: &str,
    recv_log: &str,
    marks: &[(String, Op, f64)],
    settle: f64,
) -> Offline {
    let mut join = Join::default();
    let mut bad_lines = 0;
    let mut send_clock = f64::NEG_INFINITY;
    for raw in sent_log.lines().filter(|l| !l.trim().is_empty()) {
        match Join::line(raw).and_then(|l| join.sent(&l).map(|()| l.t)) {
            Ok(t) => send_clock = send_clock.max(t),
            Err(_) => bad_lines += 1,
        }
    }
    // Sink lines in order, as the live judgement holds and applies them.
    let stopped = join.streams.sender_stopped;
    let (mut recv_clock, mut late_receipts, mut held) = (f64::NEG_INFINITY, 0, 0);
    for raw in recv_log.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(l) = Join::line(raw) else {
            bad_lines += 1;
            continue;
        };
        if held > 0 || !applies(l.t, send_clock, stopped) {
            held += 1;
            continue;
        }
        recv_clock = recv_clock.max(l.t);
        match apply_recv_line(&mut join, &l, settle, |_, _| false) {
            Ok(Applied::Late) => late_receipts += 1,
            Ok(_) => {}
            Err(_) => bad_lines += 1,
        }
    }
    let streams = join.streams;
    let fin = |sent: f64| final_at(sent, settle, recv_clock);
    let empty = Vec::new();
    let (mut rows, mut after, mut pending) = (Vec::new(), BTreeMap::new(), 0);
    let mut dsts: Vec<&String> = marks.iter().map(|m| &m.0).collect();
    dsts.sort();
    dsts.dedup();
    for dst in dsts {
        let probes = streams.by_dst.get(dst).unwrap_or(&empty);
        let mine: Vec<(Op, f64)> = marks
            .iter()
            .filter(|m| &m.0 == dst)
            .map(|m| (m.1, m.2))
            .collect();
        for (i, &(op, t)) in mine.iter().enumerate() {
            let judged = match (op, mine.get(i + 1)) {
                (Op::Block, Some(&(Op::Unblock, until))) => block_final(until, send_clock, fin)
                    .then(|| {
                        let w = block_window(probes, t, until);
                        *after.entry(dst.clone()).or_default() += w.delivered_after_block;
                        w.effective_within
                    }),
                (Op::Block, Some(&(Op::Block, _))) => Some(None),
                (Op::Block, None) => None,
                (Op::Unblock, _) => {
                    let next = mine[i + 1..].iter().find(|m| m.0 == Op::Block).map(|m| m.1);
                    unblock_final(probes, t, next, send_clock, fin)
                }
            };
            match judged {
                Some(latency) => rows.push(Row {
                    dst: dst.clone(),
                    op: op.name(),
                    t,
                    latency,
                }),
                None => pending += 1,
            }
        }
    }
    let (mut lost, mut not_final) = (BTreeMap::new(), BTreeMap::new());
    for (d, v) in &streams.by_dst {
        // In send order, the probes whose fate is final; lost once the path
        // was up (a probe sent before it had been received).
        let done: Vec<&Probe> = v.iter().take_while(|p| fin(p.sent)).collect();
        let up = done.iter().skip_while(|p| p.received.is_none());
        lost.insert(d.clone(), up.filter(|p| p.received.is_none()).count());
        not_final.insert(d.clone(), v.len() - done.len());
    }
    Offline {
        rows,
        after,
        lost,
        not_final,
        pending,
        late_receipts,
        held,
        unexpected: streams.unexpected,
        bad_lines,
    }
}

/// A run's judgement from its logs: see [`offline`].
#[derive(Debug, Serialize)]
pub struct Offline {
    /// Every judged mark, in mark order per target; `latency` None:
    /// unresolved.
    pub rows: Vec<Row>,
    /// Deliveries after the block over each target's judged block windows.
    pub after: BTreeMap<String, usize>,
    /// Probes whose fate is final and that were not received, per
    /// destination, after the first one that was (before it, the path was
    /// not up yet).
    pub lost: BTreeMap<String, usize>,
    /// Probes whose fate is not final yet, per destination: sent less than
    /// `settle` before the sink's log ends.
    pub not_final: BTreeMap<String, usize>,
    /// Marks whose result is not final yet.
    pub pending: usize,
    /// Receipts later than `settle` after their send: counted, not applied.
    pub late_receipts: usize,
    /// Sink lines past the end of the sender's log: not applied.
    pub held: usize,
    /// Datagrams the sink received that no sender line accounts for.
    pub unexpected: usize,
    /// Lines of either log that are not records: skipped.
    pub bad_lines: usize,
}
