//! `judge.wire.coverage.<family>`: no UPDATE leaves an address uncovered at
//! the router that the controller's table kept covered (#673, ADR-101).
//!
//! The other verdicts judge end states, so a block lifted for a moment during
//! a change passes them. This one folds the speaker's UPDATEs as the router
//! receives them and asks, after each one that removes a route, whether some
//! address lost its last covering prefix although ironbgpd had no reason to
//! let it go. It is derived from ADR-101 and the API's promise
//! (`proto/ironbgp/v1/management.proto`, `OriginateRoute`), never from the
//! daemon's code:
//!
//! > An UPDATE never leaves an address uncovered at a peer unless the routes
//! > this daemon had for that peer left it uncovered at some moment since
//! > the newest route the peer held for it was made.
//!
//! "Covered" is ADR-101's: some prefix the router holds contains the
//! address, whatever that route does with traffic. The two cases ADR-101
//! leaves open are about what a route does, not whether one is there, so
//! neither excuses a gap and neither is judged here: the order of two
//! announcements or of two withdrawals (an exemption inside a block may
//! arrive before or after the block, and leave before or after it), and new
//! attributes held back by `advertisement_interval` (the peer keeps the older
//! version, so the address stays covered; labs do not set it). A route the
//! peer is not sent replaces nothing, and a lost session or a daemon restart
//! starts over (below).
//!
//! **What the judge knows.** Not when ironbgpd applied a change, only when
//! the controller asked (the ledger's time) and when the answer came
//! (`What::Answered`). So it uses only what follows from those for certain:
//!
//! - A prefix is *in the table* from the answer to the request that put it
//!   there until the next request that takes it out was made: a withdrawal,
//!   or the export policy turning to reject. Before the answer, or after that
//!   request, it may or may not be. An earlier removal still unanswered when
//!   the announcement was made could be applied after it, so then the
//!   announcement proves nothing. A daemon start empties the table (until
//!   `CompleteReplay` ADR-101 promises nothing), so presence ends at the next
//!   start.
//! - The route the router holds was made by one of the announcements of its
//!   prefix that could have produced it: made before it arrived, in the
//!   process that sent it, and after as many removals of the prefix as the
//!   router has seen withdrawals of it on this session, plus those answered
//!   before the session began. The judge takes the earliest such moment,
//!   the request, which only lengthens what has to stay covered.
//!
//! An UPDATE fails when, for some address it uncovered and some route it
//! withdrew there, every announcement that could have made that route leaves
//! the address covered by the table from its request (the route itself is in
//! the table from when it was made) to the UPDATE. So a pass may hide a gap
//! the judge cannot date; a failure is never one ADR-101 allows. In
//! particular a withdrawal requested before the routes that replace it were
//! answered may go first: the controller made that gap itself.
//!
//! Sessions are folded separately, each from empty. Routes a router keeps
//! stale across a session's end are not modelled, so a gap that End-of-RIB
//! makes (ADR-101's cause 4) is not judged.
//!
//! Everything works on address ranges, never on single addresses, so a
//! withdrawn /8 costs as much as the prefixes that overlap it, not 2^24.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use serde_json::{Value, json};

use super::checks::Check;
use super::model::{Entry, Family, Net, What};
use super::wire::{Capture, Kind};

/// The verdict, per family: `judge.wire.coverage.<family>`.
pub const NAME: &str = "wire.coverage";

/// The verdict's id for `f`.
#[must_use]
pub fn id(f: Family) -> String {
    format!("judge.{NAME}.{}", f.name())
}

const EXAMPLES: usize = 10;

/// Sorted, disjoint, inclusive address ranges.
type Ranges = Vec<(u128, u128)>;

fn normalize(mut v: Ranges) -> Ranges {
    v.sort_unstable();
    let mut out: Ranges = Vec::with_capacity(v.len());
    for (a, b) in v {
        match out.last_mut() {
            Some(last) if a <= last.1.saturating_add(1) => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

fn intersect(a: &Ranges, b: &Ranges) -> Ranges {
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    while i < a.len() && j < b.len() {
        let lo = a[i].0.max(b[j].0);
        let hi = a[i].1.min(b[j].1);
        if lo <= hi {
            out.push((lo, hi));
        }
        if a[i].1 < b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

fn subtract(a: &Ranges, b: &Ranges) -> Ranges {
    let mut out = Vec::new();
    let mut j = 0;
    for &(mut lo, hi) in a {
        while j < b.len() && b[j].1 < lo {
            j += 1;
        }
        let mut k = j;
        let mut done = false;
        while k < b.len() && b[k].0 <= hi {
            if b[k].0 > lo {
                out.push((lo, b[k].0 - 1));
            }
            if b[k].1 >= hi {
                done = true;
                break;
            }
            lo = b[k].1 + 1;
            k += 1;
        }
        if !done {
            out.push((lo, hi));
        }
    }
    out
}

fn addr(f: Family, v: u128) -> IpAddr {
    match f {
        #[allow(clippy::cast_possible_truncation)]
        Family::Ipv4 => IpAddr::V4(Ipv4Addr::from(v as u32)),
        Family::Ipv6 => IpAddr::V6(Ipv6Addr::from(v)),
    }
}

/// A range as text: a prefix when it is one, else `first-last`.
fn show_range(f: Family, (lo, hi): (u128, u128)) -> String {
    let width = match f {
        Family::Ipv4 => 32,
        Family::Ipv6 => 128,
    };
    let span = hi - lo;
    if span & span.wrapping_add(1) == 0 && lo & span == 0 {
        let host = (span.count_ones()).min(width);
        #[allow(clippy::cast_possible_truncation)]
        let len = (width - host) as u8;
        return format!("{}/{len}", addr(f, lo));
    }
    format!("{}-{}", addr(f, lo), addr(f, hi))
}

/// When each request was answered: the first `ok` answer (the request was
/// in the table by then) and the last answer of any kind (the call was over,
/// applied or not).
#[derive(Debug, Default)]
pub struct Answers {
    ok: HashMap<u64, f64>,
    last: HashMap<u64, f64>,
    /// No `What::Answered` in the ledger: inferred (`answers`).
    pub inferred: bool,
}

/// The answers the ledger records. A ledger written before they were
/// recorded has none; then each request counts as answered, `ok`, at the
/// next request recorded later in time that is not a note or a link mark.
/// That holds because the driver waits for each answer before it records the
/// next request, and only notes come between a cancelled call and the
/// unrecorded resend that completes it (`Driver::apply_cut`).
#[must_use]
pub fn answers(entries: &[Entry]) -> Answers {
    let mut a = Answers::default();
    for e in entries {
        if let What::Answered { seqs, ok } = &e.what {
            for r in seqs {
                for s in r[0]..=r[1] {
                    a.last
                        .entry(s)
                        .and_modify(|t| *t = t.max(e.t))
                        .or_insert(e.t);
                    if *ok {
                        a.ok.entry(s).and_modify(|t| *t = t.min(e.t)).or_insert(e.t);
                    }
                }
            }
        }
    }
    if !a.last.is_empty() {
        return a;
    }
    a.inferred = true;
    let mut sorted: Vec<&Entry> = entries.iter().collect();
    sorted.sort_by_key(|e| e.seq);
    let request = |e: &Entry| {
        matches!(
            e.what,
            What::Announce { .. } | What::Withdraw { .. } | What::ExportPolicy { .. }
        )
    };
    for (i, e) in sorted.iter().enumerate() {
        if !request(e) {
            continue;
        }
        if let Some(next) = sorted[i + 1..].iter().find(|n| request(n) && n.t > e.t) {
            a.ok.insert(e.seq, next.t);
            a.last.insert(e.seq, next.t);
        }
    }
    a
}

/// One request that changed whether a prefix is in the table.
#[derive(Debug, Clone)]
struct Intent {
    seq: u64,
    req: f64,
    /// Puts the prefix in the table (an announcement, or the export policy
    /// accepting again), or takes it out.
    add: bool,
    ok: Option<f64>,
    last: Option<f64>,
}

/// Daemon starts, in order.
struct Starts<'a>(&'a [f64]);

impl Starts<'_> {
    /// The start of the process running at `t`.
    fn at(&self, t: f64) -> f64 {
        self.0
            .iter()
            .copied()
            .filter(|s| *s <= t)
            .fold(f64::NEG_INFINITY, f64::max)
    }

    /// The first start after `t`.
    fn after(&self, t: f64) -> f64 {
        self.0
            .iter()
            .copied()
            .filter(|s| *s > t)
            .fold(f64::INFINITY, f64::min)
    }
}

#[derive(Debug, Default)]
struct History {
    intents: Vec<Intent>,
    /// When the prefix was certainly in the table: `[from, to)`.
    present: Vec<(f64, f64)>,
}

impl History {
    /// When removal `r`'s call was certainly over: its last answer, else the
    /// next daemon start (a removal decided while the daemon was down is in
    /// force once the new one starts empty), else never.
    fn removal_over(r: &Intent, starts: &Starts) -> f64 {
        r.last.unwrap_or_else(|| starts.after(r.req))
    }

    /// The request of the first removal after intent `i`, or infinity.
    fn next_removal(&self, i: usize) -> f64 {
        self.intents[i + 1..]
            .iter()
            .find(|x| !x.add)
            .map_or(f64::INFINITY, |x| x.req)
    }

    /// Whether every removal before intent `i` was over before it was made,
    /// so that `i` was applied after them.
    fn ordered(&self, i: usize, starts: &Starts) -> bool {
        let req = self.intents[i].req;
        self.intents[..i]
            .iter()
            .filter(|x| !x.add)
            .all(|r| Self::removal_over(r, starts) <= req)
    }

    fn build(&mut self, starts: &Starts) {
        self.present.clear();
        for i in 0..self.intents.len() {
            let x = &self.intents[i];
            let Some(ok) = x.ok.filter(|_| x.add) else {
                continue;
            };
            if !self.ordered(i, starts) {
                continue;
            }
            let to = self.next_removal(i).min(starts.after(ok));
            if ok < to {
                self.present.push((ok, to));
            }
        }
    }
}

/// The table's history per prefix, from the ledger.
struct Table {
    hist: BTreeMap<Net, History>,
    /// Every prefix of the ledger, by family, keyed by (first address,
    /// length): those inside a prefix are one contiguous run of keys.
    index: BTreeMap<Family, BTreeMap<(u128, u8), Net>>,
}

impl Table {
    fn new(entries: &[Entry], answers: &Answers, starts: &Starts) -> Self {
        let mut sorted: Vec<&Entry> = entries.iter().collect();
        sorted.sort_by_key(|e| e.seq);
        let mut hist: BTreeMap<Net, History> = BTreeMap::new();
        let mut asked: BTreeMap<Net, bool> = BTreeMap::new();
        let mut accept = true;
        let intent = |e: &Entry, add: bool| Intent {
            seq: e.seq,
            req: e.t,
            add,
            ok: answers.ok.get(&e.seq).copied(),
            last: answers.last.get(&e.seq).copied(),
        };
        for e in sorted {
            match &e.what {
                What::Announce { prefix, .. } => {
                    asked.insert(*prefix, true);
                    let h = hist.entry(*prefix).or_default();
                    if accept {
                        h.intents.push(intent(e, true));
                    }
                }
                What::Withdraw { prefix } => {
                    asked.insert(*prefix, false);
                    hist.entry(*prefix)
                        .or_default()
                        .intents
                        .push(intent(e, false));
                }
                What::ExportPolicy { accept: a } => {
                    if *a == accept {
                        continue;
                    }
                    accept = *a;
                    for (p, wanted) in &asked {
                        if *wanted {
                            hist.entry(*p).or_default().intents.push(intent(e, accept));
                        }
                    }
                }
                // `Paused` only dates a wait: the replay after it is asked for,
                // and answered, in entries of its own.
                What::Note { .. }
                | What::Link { .. }
                | What::Answered { .. }
                | What::Untold { .. }
                | What::Paused { .. } => {}
            }
        }
        let mut index: BTreeMap<Family, BTreeMap<(u128, u8), Net>> = BTreeMap::new();
        for (p, h) in &mut hist {
            h.build(starts);
            index
                .entry(p.family())
                .or_default()
                .insert((p.range().0, p.len), *p);
        }
        Table { hist, index }
    }
}

/// The prefixes of `map` that overlap `h`: those around it, then those
/// inside it.
fn overlapping<V>(map: &BTreeMap<(u128, u8), V>, h: &Net) -> Vec<(u128, u8)> {
    let (lo, hi) = h.range();
    let mut out = Vec::new();
    for len in 0..h.len {
        let around = Net { addr: h.addr, len };
        let key = (around.range().0, len);
        if map.contains_key(&key) {
            out.push(key);
        }
    }
    out.extend(
        map.range((lo, h.len)..=(hi, u8::MAX))
            .map(|(k, _)| *k)
            .filter(|(_, len)| *len >= h.len),
    );
    out
}

fn key_net(f: Family, (start, len): (u128, u8)) -> Net {
    Net {
        addr: addr(f, start),
        len,
    }
}

fn key_range(f: Family, k: (u128, u8)) -> (u128, u128) {
    key_net(f, k).range()
}

/// The addresses of `x` that `intervals` (a range, `[from, to)`) cover at
/// every moment of `[lo, hi]`. Coverage falls only where an interval ends,
/// so it is enough to look at `lo` and at each end inside `(lo, hi]`.
fn covered_throughout(
    x: &Ranges,
    intervals: &[((u128, u128), f64, f64)],
    lo: f64,
    hi: f64,
) -> Ranges {
    let mut points = vec![lo];
    points.extend(
        intervals
            .iter()
            .map(|(_, _, to)| *to)
            .filter(|to| *to > lo && *to <= hi),
    );
    points.sort_by(f64::total_cmp);
    points.dedup();
    let mut left = x.clone();
    for t in points {
        let cov = normalize(
            intervals
                .iter()
                .filter(|(_, from, to)| *from <= t && t < *to)
                .map(|(r, _, _)| *r)
                .collect(),
        );
        left = intersect(&left, &cov);
        if left.is_empty() {
            break;
        }
    }
    left
}

/// A route the router held, as the fold saw it arrive.
#[derive(Debug, Clone, Copy)]
struct Held {
    net: Net,
    /// When the announcement it holds arrived.
    at: f64,
    /// Withdrawals of the prefix the router had received on this session
    /// before that.
    withdrawals_before: usize,
}

#[derive(Debug, Default)]
struct Stream {
    start: f64,
    held: BTreeMap<Family, BTreeMap<(u128, u8), Held>>,
    withdrawals: HashMap<Net, usize>,
}

#[derive(Debug, Default)]
struct Tally {
    updates: usize,
    /// Withdrawals that left some address without a covering route.
    uncovering: usize,
    /// Of those, the ones whose route the ledger could not account for.
    unjudged: usize,
    violations: Vec<Value>,
    violating_updates: usize,
    /// Removals requested while a route that covers the same addresses,
    /// answered before them, had not yet reached the router.
    replacements_pending: usize,
    replacement_examples: Vec<String>,
}

/// The verdicts, one per family. `starts` are the daemon's start times
/// (host clock, like the ledger and the capture). `needs_replacement`: the
/// scenario exists to exercise this verdict (`replace`), so a run in which no
/// removal was requested while its replacement was still on its way to the
/// router tested nothing, and fails.
#[must_use]
pub fn checks(
    entries: &[Entry],
    cap: &Capture,
    starts: &[f64],
    needs_replacement: bool,
) -> Vec<Check> {
    let answers = answers(entries);
    let starts = Starts(starts);
    let table = Table::new(entries, &answers, &starts);
    let mut tally: BTreeMap<Family, Tally> = BTreeMap::new();
    fold(&table, &starts, cap, &mut tally);
    replacements(&table, cap, &mut tally);
    Family::ALL
        .iter()
        .map(|f| {
            report(
                *f,
                &tally.remove(f).unwrap_or_default(),
                needs_replacement,
                answers.inferred,
            )
        })
        .collect()
}

/// Folds each session's UPDATEs and judges every withdrawal that leaves an
/// address without a route.
fn fold(table: &Table, starts: &Starts, cap: &Capture, tally: &mut BTreeMap<Family, Tally>) {
    let mut streams: BTreeMap<u64, Stream> = BTreeMap::new();
    let mut first_seen: BTreeMap<u64, f64> = BTreeMap::new();
    for m in &cap.msgs {
        first_seen.entry(m.stream).or_insert(m.t);
    }
    for m in &cap.msgs {
        let Kind::Update {
            withdrawn,
            announced,
        } = &m.kind
        else {
            continue;
        };
        if !m.from_speaker {
            continue;
        }
        let st = streams.entry(m.stream).or_insert_with(|| Stream {
            start: first_seen[&m.stream],
            ..Stream::default()
        });
        let mut gone: Vec<Held> = Vec::new();
        for p in withdrawn {
            let f = p.family();
            if let Some(h) = st.held.entry(f).or_default().remove(&(p.range().0, p.len)) {
                *st.withdrawals.entry(*p).or_default() += 1;
                gone.push(h);
            }
        }
        for (p, _) in announced {
            let held = Held {
                net: *p,
                at: m.t,
                withdrawals_before: st.withdrawals.get(p).copied().unwrap_or(0),
            };
            st.held
                .entry(p.family())
                .or_default()
                .insert((p.range().0, p.len), held);
        }
        let mut fams: Vec<Family> = withdrawn
            .iter()
            .chain(announced.iter().map(|(p, _)| p))
            .map(Net::family)
            .collect();
        fams.sort();
        fams.dedup();
        for f in &fams {
            tally.entry(*f).or_default().updates += 1;
        }
        let mut violated: BTreeMap<Family, bool> = BTreeMap::new();
        for h in gone {
            let f = h.net.family();
            let held = st.held.entry(f).or_default();
            if held.contains_key(&(h.net.range().0, h.net.len)) {
                continue;
            }
            let still: Ranges = normalize(
                overlapping(held, &h.net)
                    .into_iter()
                    .map(|k| key_range(f, k))
                    .collect(),
            );
            let x = subtract(&vec![h.net.range()], &still);
            if x.is_empty() {
                continue;
            }
            let t = tally.entry(f).or_default();
            t.uncovering += 1;
            match judge_one(table, starts, st.start, m.t, &h, &x) {
                Outcome::Unjudged => t.unjudged += 1,
                Outcome::Allowed => {}
                Outcome::Gap(v) => {
                    if t.violations.len() < EXAMPLES {
                        t.violations.push(v.with(m.stream, m.t));
                    }
                    violated.insert(f, true);
                }
            }
        }
        for f in violated.keys() {
            tally.entry(*f).or_default().violating_updates += 1;
        }
    }
}

fn report(f: Family, t: &Tally, needs_replacement: bool, inferred: bool) -> Check {
    let mut problems = t
        .violations
        .iter()
        .map(|v| v["summary"].as_str().unwrap_or_default().to_owned())
        .collect::<Vec<_>>();
    let mut total = t.violating_updates;
    if needs_replacement && t.replacements_pending == 0 {
        problems.insert(
            0,
            "no removal was requested while a route replacing it was still on its way to the \
                     router: the run had no backlog, so it tested nothing"
                .to_owned(),
        );
        total += 1;
    }
    Check {
        id: id(f),
        pass: total == 0,
        reason: if total == 0 {
            String::new()
        } else {
            format!(
                "{total} problem(s); first: {}",
                problems
                    .iter()
                    .take(3)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("; ")
            )
        },
        detail: json!({
            "updates": t.updates,
            "withdrawals_uncovering": t.uncovering,
            "unjudged": t.unjudged,
            "violating_updates": t.violating_updates,
            "violations": t.violations,
            "replacements_with_pieces_pending": t.replacements_pending,
            "replacement_examples": t.replacement_examples,
            "answers": if inferred {
                "inferred from the order of requests (the ledger predates recorded answers)"
            } else {
                "recorded in the ledger"
            },
        }),
    }
}

/// What `judge_one` found.
enum Outcome {
    /// The ledger cannot account for the route the router held.
    Unjudged,
    /// The table may have left the address uncovered: no promise was broken.
    Allowed,
    Gap(Violation),
}

/// A violation, before it is placed in the capture.
struct Violation {
    detail: Value,
    summary: String,
}

impl Violation {
    fn with(self, stream: u64, t: f64) -> Value {
        let mut d = self.detail;
        d["stream"] = json!(stream);
        d["update_at"] = json!(t);
        d["summary"] = json!(format!(
            "UPDATE at {t:.6} (stream {stream}): {}",
            self.summary
        ));
        d
    }
}

/// Judges one withdrawn route `h` that left addresses `x` uncovered, at an
/// UPDATE that arrived at `at` on a session that began at `session`.
fn judge_one(
    table: &Table,
    starts: &Starts,
    session: f64,
    at: f64,
    h: &Held,
    x: &Ranges,
) -> Outcome {
    let f = h.net.family();
    let Some(hist) = table.hist.get(&h.net) else {
        return Outcome::Unjudged;
    };
    let process = starts.at(at);
    let candidates = candidates(hist, starts, session, process, h);
    if candidates.is_empty() {
        return Outcome::Unjudged;
    }
    // Every prefix of the ledger that overlaps `h`, with when it was in the
    // table during this process.
    let keys = table
        .index
        .get(&f)
        .map(|m| overlapping(m, &h.net))
        .unwrap_or_default();
    let mut intervals: Vec<((u128, u128), f64, f64)> = Vec::new();
    for k in &keys {
        let n = key_net(f, *k);
        if let Some(hn) = table.hist.get(&n) {
            for (from, to) in &hn.present {
                if *to > process {
                    intervals.push((n.range(), from.max(process), *to));
                }
            }
        }
    }
    let mut left = x.clone();
    let mut earliest = f64::INFINITY;
    for &i in &candidates {
        let a = &hist.intents[i];
        let lo = a.req.max(process);
        earliest = earliest.min(lo);
        let mut iv = intervals.clone();
        // The route itself is in the table from when it was made, which is
        // no earlier than its request, until the next removal is made; unless
        // an earlier removal could still be applied after it.
        if hist.ordered(i, starts) {
            iv.push((h.net.range(), lo, hist.next_removal(i)));
        }
        left = covered_throughout(&left, &iv, lo, at);
        if left.is_empty() {
            return Outcome::Allowed;
        }
    }
    let made: Vec<u64> = candidates.iter().map(|i| hist.intents[*i].seq).collect();
    Outcome::Gap(describe(table, hist, &keys, at, h, &left, &made, earliest))
}

/// The announcements of `h`'s prefix that could have made the route the
/// router held, by index into its intents.
fn candidates(hist: &History, starts: &Starts, session: f64, process: f64, h: &Held) -> Vec<usize> {
    // Removals of the prefix whose calls were over before the session began,
    // counted from the first (they are applied in order).
    let before = hist
        .intents
        .iter()
        .filter(|i| !i.add)
        .take_while(|r| History::removal_over(r, starts) <= session)
        .count();
    let after_removal = before + h.withdrawals_before;
    // The announcements that could have made the route the router held.
    let mut removals = 0;
    let mut candidates = Vec::new();
    for (i, x) in hist.intents.iter().enumerate() {
        if !x.add {
            removals += 1;
            continue;
        }
        let applied_here = x.last.is_some_and(|l| l >= process);
        if removals >= after_removal && x.req < h.at && applied_here {
            candidates.push(i);
        }
    }
    candidates
}

/// A gap, with the intents involved: the announcements that could have made
/// the route, the removal that took it out, and what covered the first
/// address at the UPDATE.
#[allow(clippy::too_many_arguments)]
fn describe(
    table: &Table,
    hist: &History,
    keys: &[(u128, u8)],
    at: f64,
    h: &Held,
    left: &Ranges,
    made: &[u64],
    earliest: f64,
) -> Violation {
    let f = h.net.family();
    let first = left[0];
    let removal: Option<u64> = hist
        .intents
        .iter()
        .filter(|i| !i.add && i.req < at)
        .map(|i| i.seq)
        .next_back();
    let mut covering = Vec::new();
    for k in keys {
        let n = key_net(f, *k);
        let (lo, hi) = n.range();
        if lo > first.0 || hi < first.0 || n == h.net {
            continue;
        }
        if let Some(hn) = table.hist.get(&n) {
            for (i, x) in hn.intents.iter().enumerate() {
                let to = hn.next_removal(i);
                if x.add && x.ok.is_some_and(|ok| ok <= at) && to > at {
                    covering.push(json!({"prefix": n.to_string(), "seq": x.seq, "requested": x.req, "answered": x.ok}));
                }
            }
        }
    }
    let shown = show_range(f, first);
    let summary = format!(
        "{shown} left without a route by the withdrawal of {} (made by request seq {made:?}, withdrawn by seq {}), \
         though the table covered it from {earliest:.6} on (covering requests {})",
        h.net,
        removal.map_or_else(|| "none".to_owned(), |s| s.to_string()),
        covering
            .iter()
            .map(|c| format!(
                "{} seq {}",
                c["prefix"].as_str().unwrap_or_default(),
                c["seq"]
            ))
            .collect::<Vec<_>>()
            .join(", ")
    );
    Violation {
        detail: json!({
            "uncovered": left.iter().take(EXAMPLES).map(|r| show_range(f, *r)).collect::<Vec<_>>(),
            "uncovered_ranges": left.len(),
            "withdrawn": h.net.to_string(),
            "held_since": h.at,
            "made_by": made,
            "withdrawn_by": removal,
            "covered_from": earliest,
            "covering": covering,
        }),
        summary,
    }
}

/// Counts, per family, removals made while a route that replaces them was
/// still on its way: a `Withdraw` of `h` requested after an announcement of
/// another prefix overlapping `h` was answered, and while that prefix was in
/// the table, but before the router received it; and the router held `h`
/// when the withdrawal was asked for and later received its withdrawal on
/// the same session. Only then could a withdrawal overtake its replacement
/// (#673): a block the router never got, or got only after, tests nothing.
fn replacements(table: &Table, cap: &Capture, tally: &mut BTreeMap<Family, Tally>) {
    let mut arrivals: HashMap<Net, Vec<f64>> = HashMap::new();
    // Each prefix's UPDATEs from the speaker, in order: (time, stream,
    // announced).
    let mut events: HashMap<Net, Vec<(f64, u64, bool)>> = HashMap::new();
    for m in &cap.msgs {
        if let Kind::Update {
            withdrawn,
            announced,
        } = &m.kind
            && m.from_speaker
        {
            for p in withdrawn {
                events.entry(*p).or_default().push((m.t, m.stream, false));
            }
            for (p, _) in announced {
                arrivals.entry(*p).or_default().push(m.t);
                events.entry(*p).or_default().push((m.t, m.stream, true));
            }
        }
    }
    // The router held `h` at `t` (its last UPDATE before `t` announced it)
    // and then received a withdrawal of it on that session.
    let held_then_withdrawn = |h: &Net, t: f64| {
        let Some(ev) = events.get(h) else {
            return false;
        };
        let Some(&(_, stream, true)) = ev.iter().rev().find(|e| e.0 < t) else {
            return false;
        };
        ev.iter().any(|e| e.0 >= t && e.1 == stream && !e.2)
    };
    for (h, hist) in &table.hist {
        let f = h.family();
        let Some(index) = table.index.get(&f) else {
            continue;
        };
        for w in hist
            .intents
            .iter()
            .filter(|i| !i.add && held_then_withdrawn(h, i.req))
        {
            let pending = overlapping(index, h)
                .into_iter()
                .map(|k| key_net(f, k))
                .find(|n| {
                    if n == h {
                        return false;
                    }
                    let Some(hn) = table.hist.get(n) else {
                        return false;
                    };
                    hn.intents.iter().enumerate().any(|(i, a)| {
                        a.add
                            && a.ok.is_some_and(|ok| ok < w.req)
                            && hn.next_removal(i) > w.req
                            && arrivals.get(n).is_some_and(|ts| {
                                ts.iter().any(|t| *t > w.req)
                                    && !ts.iter().any(|t| *t >= a.req && *t <= w.req)
                            })
                    })
                });
            if let Some(n) = pending {
                let t = tally.entry(f).or_default();
                t.replacements_pending += 1;
                if t.replacement_examples.len() < EXAMPLES {
                    t.replacement_examples.push(format!(
                        "withdrawal of {h} (seq {}) while {n} was on its way",
                        w.seq
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    //! Each case is a ledger and the UPDATEs the router received, with the
    //! verdict worked out by hand from ADR-101's promise, not from the code.
    use std::sync::Arc;

    use super::*;
    use crate::judge::model::{Attrs, peer_route};
    use crate::judge::wire::Msg;

    fn net(s: &str) -> Net {
        Net::parse(s).unwrap()
    }

    /// A ledger built request by request: each `ask` is one call, answered
    /// at `answer`.
    #[derive(Default)]
    struct Ledger {
        entries: Vec<Entry>,
    }

    impl Ledger {
        fn push(&mut self, t: f64, what: What) -> u64 {
            let seq = self.entries.len() as u64;
            self.entries.push(Entry {
                seq,
                t,
                phase: "test".into(),
                what,
            });
            seq
        }

        fn call(&mut self, t: f64, answer: Option<f64>, whats: Vec<What>) {
            let seqs: Vec<u64> = whats.into_iter().map(|w| self.push(t, w)).collect();
            if let Some(a) = answer {
                self.push(
                    a,
                    What::Answered {
                        seqs: vec![[seqs[0], *seqs.last().unwrap()]],
                        ok: true,
                    },
                );
            }
        }

        fn announce(&mut self, t: f64, answer: f64, ps: &[&str]) {
            let whats = ps
                .iter()
                .map(|p| What::Announce {
                    prefix: net(p),
                    attrs: Attrs::plain(),
                })
                .collect();
            self.call(t, Some(answer), whats);
        }

        fn withdraw(&mut self, t: f64, answer: f64, ps: &[&str]) {
            let whats = ps
                .iter()
                .map(|p| What::Withdraw { prefix: net(p) })
                .collect();
            self.call(t, Some(answer), whats);
        }
    }

    /// The UPDATEs, in order: `(time, withdrawn, announced)`, one session.
    fn capture(updates: &[(f64, &[&str], &[&str])]) -> Capture {
        let mut cap = Capture::default();
        for (t, w, a) in updates {
            cap.msgs.push(Msg {
                t: *t,
                stream: 0,
                from_speaker: true,
                kind: Kind::Update {
                    withdrawn: w.iter().map(|p| net(p)).collect(),
                    announced: a
                        .iter()
                        .map(|p| {
                            let n = net(p);
                            (n, Arc::new(peer_route(n.family(), &Attrs::plain())))
                        })
                        .collect(),
                },
            });
        }
        cap
    }

    fn verdict(l: &Ledger, cap: &Capture, f: Family) -> Check {
        checks(&l.entries, cap, &[0.0], false)
            .into_iter()
            .find(|c| c.id == id(f))
            .unwrap()
    }

    /// #673 itself: the /25s were answered (10.1) before the /24's
    /// withdrawal was asked for (20), so every address of the /24 was in the
    /// table throughout, and the withdrawal arriving first leaves the whole
    /// /24 uncovered until the /25s come.
    #[test]
    fn a_withdrawal_ahead_of_its_replacement_is_a_gap() {
        let mut l = Ledger::default();
        l.announce(0.0, 0.1, &["198.18.1.0/24"]);
        l.announce(10.0, 10.1, &["198.18.1.0/25", "198.18.1.128/25"]);
        l.withdraw(20.0, 20.1, &["198.18.1.0/24"]);
        let cap = capture(&[
            (1.0, &[], &["198.18.1.0/24"]),
            (21.0, &["198.18.1.0/24"], &[]),
            (22.0, &[], &["198.18.1.0/25", "198.18.1.128/25"]),
        ]);
        let c = verdict(&l, &cap, Family::Ipv4);
        assert!(!c.pass, "{c:?}");
        assert_eq!(c.detail["violating_updates"], 1);
        let v = &c.detail["violations"][0];
        assert_eq!(v["update_at"], 21.0);
        assert_eq!(v["uncovered"][0], "198.18.1.0/24");
        assert_eq!(v["made_by"], json!([0]));
        assert_eq!(v["withdrawn_by"], json!(5));
        assert_eq!(v["covering"].as_array().unwrap().len(), 1, "{v}");
        // The other family saw nothing and passes.
        assert!(verdict(&l, &cap, Family::Ipv6).pass);
    }

    /// The same changes in the promised order leave no gap; and only one
    /// /25 arriving first leaves the other half uncovered, which is still a
    /// gap, of that half only.
    #[test]
    fn the_replacement_first_is_no_gap_and_half_of_it_is_half_a_gap() {
        let mut l = Ledger::default();
        l.announce(0.0, 0.1, &["198.18.1.0/24"]);
        l.announce(10.0, 10.1, &["198.18.1.0/25", "198.18.1.128/25"]);
        l.withdraw(20.0, 20.1, &["198.18.1.0/24"]);
        let good = capture(&[
            (1.0, &[], &["198.18.1.0/24"]),
            (21.0, &[], &["198.18.1.0/25", "198.18.1.128/25"]),
            (21.5, &["198.18.1.0/24"], &[]),
        ]);
        assert!(verdict(&l, &good, Family::Ipv4).pass);
        let half = capture(&[
            (1.0, &[], &["198.18.1.0/24"]),
            (21.0, &[], &["198.18.1.0/25"]),
            (21.5, &["198.18.1.0/24"], &[]),
            (22.0, &[], &["198.18.1.128/25"]),
        ]);
        let c = verdict(&l, &half, Family::Ipv4);
        assert!(!c.pass);
        assert_eq!(c.detail["violations"][0]["uncovered"][0], "198.18.1.128/25");
    }

    /// The boundary of "answered before": a withdrawal asked for before the
    /// replacement's answer may go first (the controller did not wait, so
    /// the table may have had a gap); asked for after it, it may not.
    #[test]
    fn only_a_withdrawal_asked_for_after_the_answer_must_wait() {
        let run = |answer: f64| {
            let mut l = Ledger::default();
            l.announce(0.0, 0.1, &["2001:db8:1001::/48"]);
            l.announce(
                10.0,
                answer,
                &["2001:db8:1001::/49", "2001:db8:1001:8000::/49"],
            );
            l.withdraw(20.0, 20.1, &["2001:db8:1001::/48"]);
            let cap = capture(&[
                (1.0, &[], &["2001:db8:1001::/48"]),
                (21.0, &["2001:db8:1001::/48"], &[]),
                (
                    22.0,
                    &[],
                    &["2001:db8:1001::/49", "2001:db8:1001:8000::/49"],
                ),
            ]);
            verdict(&l, &cap, Family::Ipv6).pass
        };
        assert!(
            run(20.5),
            "answered after the withdrawal was asked for: allowed"
        );
        assert!(!run(19.9), "answered before: a gap");
    }

    /// The cases ADR-101 leaves open: an exemption inside a block. The
    /// controller announces the block, then the exemption, then withdraws
    /// the exemption, then the block. The router gets the exemption before
    /// the block and the block's withdrawal before the exemption's: neither
    /// order is promised, and neither leaves an address the table covered
    /// without a route. A controller that withdraws the block first makes
    /// its own gap.
    #[test]
    fn an_exemption_in_any_order_and_a_withdrawal_first_pass() {
        let mut l = Ledger::default();
        l.announce(0.0, 0.1, &["198.18.2.0/24"]);
        l.announce(1.0, 1.1, &["198.18.2.7/32"]);
        l.withdraw(10.0, 10.1, &["198.18.2.7/32"]);
        l.withdraw(11.0, 11.1, &["198.18.2.0/24"]);
        let cap = capture(&[
            (1.5, &[], &["198.18.2.7/32"]),
            (1.6, &[], &["198.18.2.0/24"]),
            (12.0, &["198.18.2.0/24"], &[]),
            (12.1, &["198.18.2.7/32"], &[]),
        ]);
        let c = verdict(&l, &cap, Family::Ipv4);
        assert!(c.pass, "{c:?}");
        assert_eq!(c.detail["withdrawals_uncovering"], 2);
        assert_eq!(c.detail["unjudged"], 0);

        let mut l = Ledger::default();
        l.announce(0.0, 0.1, &["198.18.3.0/24"]);
        l.withdraw(10.0, 10.1, &["198.18.3.0/24"]);
        l.announce(11.0, 11.1, &["198.18.3.0/25", "198.18.3.128/25"]);
        let cap = capture(&[
            (1.0, &[], &["198.18.3.0/24"]),
            (10.5, &["198.18.3.0/24"], &[]),
            (11.5, &[], &["198.18.3.0/25", "198.18.3.128/25"]),
        ]);
        assert!(verdict(&l, &cap, Family::Ipv4).pass);
    }

    /// Nested: a /24 split into /25s, then the /25s into /26s, all answered
    /// before each withdrawal. The /25s' withdrawal reaching the router
    /// before the /26s leaves a gap although the /24's withdrawal came in
    /// order; and back again in order passes.
    #[test]
    fn a_nested_chain_is_judged_at_each_step() {
        let mut l = Ledger::default();
        l.announce(0.0, 0.1, &["198.18.4.0/24"]);
        l.announce(1.0, 1.1, &["198.18.4.0/25", "198.18.4.128/25"]);
        l.withdraw(2.0, 2.1, &["198.18.4.0/24"]);
        l.announce(
            3.0,
            3.1,
            &[
                "198.18.4.0/26",
                "198.18.4.64/26",
                "198.18.4.128/26",
                "198.18.4.192/26",
            ],
        );
        l.withdraw(4.0, 4.1, &["198.18.4.0/25", "198.18.4.128/25"]);
        let bad = capture(&[
            (0.5, &[], &["198.18.4.0/24"]),
            (2.5, &[], &["198.18.4.0/25", "198.18.4.128/25"]),
            (2.6, &["198.18.4.0/24"], &[]),
            (4.5, &["198.18.4.0/25", "198.18.4.128/25"], &[]),
            (
                4.6,
                &[],
                &[
                    "198.18.4.0/26",
                    "198.18.4.64/26",
                    "198.18.4.128/26",
                    "198.18.4.192/26",
                ],
            ),
        ]);
        let c = verdict(&l, &bad, Family::Ipv4);
        assert!(!c.pass);
        assert_eq!(c.detail["violating_updates"], 1);
        let v = &c.detail["violations"];
        assert_eq!(v[0]["update_at"], 4.5);
        assert_eq!(v[0]["uncovered"][0], "198.18.4.0/25");
        assert_eq!(v[1]["uncovered"][0], "198.18.4.128/25");
        let good = capture(&[
            (0.5, &[], &["198.18.4.0/24"]),
            (2.5, &[], &["198.18.4.0/25", "198.18.4.128/25"]),
            (2.6, &["198.18.4.0/24"], &[]),
            (
                4.4,
                &[],
                &[
                    "198.18.4.0/26",
                    "198.18.4.64/26",
                    "198.18.4.128/26",
                    "198.18.4.192/26",
                ],
            ),
            (4.5, &["198.18.4.0/25", "198.18.4.128/25"], &[]),
        ]);
        assert!(verdict(&l, &good, Family::Ipv4).pass);
    }

    /// ADR-101 counts from when the route the peer holds was made. The
    /// controller withdrew the /24 (the table had a gap) and announced it
    /// again. A router that never got that withdrawal holds the first copy,
    /// made before the gap, so a later gap is allowed; one that got the
    /// withdrawal and the second copy is judged from the second.
    #[test]
    fn the_held_route_is_dated_by_the_removals_the_router_saw() {
        let mut l = Ledger::default();
        l.announce(0.0, 0.1, &["198.18.5.0/24"]);
        l.withdraw(5.0, 5.1, &["198.18.5.0/24"]);
        l.announce(6.0, 6.1, &["198.18.5.0/24"]);
        l.announce(10.0, 10.1, &["198.18.5.0/25", "198.18.5.128/25"]);
        l.withdraw(20.0, 20.1, &["198.18.5.0/24"]);
        // The router's copy arrived before the second announcement was made.
        let kept = capture(&[
            (1.0, &[], &["198.18.5.0/24"]),
            (21.0, &["198.18.5.0/24"], &[]),
            (22.0, &[], &["198.18.5.0/25", "198.18.5.128/25"]),
        ]);
        assert!(verdict(&l, &kept, Family::Ipv4).pass);
        // The router saw the first withdrawal, so its copy is the second.
        let renewed = capture(&[
            (1.0, &[], &["198.18.5.0/24"]),
            (5.5, &["198.18.5.0/24"], &[]),
            (6.5, &[], &["198.18.5.0/24"]),
            (21.0, &["198.18.5.0/24"], &[]),
            (22.0, &[], &["198.18.5.0/25", "198.18.5.128/25"]),
        ]);
        assert!(!verdict(&l, &renewed, Family::Ipv4).pass);
    }

    /// A removal still unanswered when the prefix was announced again may be
    /// applied after it: the controller's calls overlapped, so the table may
    /// have lost the /24 at 8 and kept it lost. The gap until the /25s were
    /// answered is then the table's own.
    #[test]
    fn an_announcement_made_before_an_earlier_removal_was_answered_proves_nothing() {
        let mut l = Ledger::default();
        l.announce(0.0, 0.1, &["198.18.9.0/24"]);
        l.withdraw(5.0, 8.0, &["198.18.9.0/24"]);
        l.announce(6.0, 6.1, &["198.18.9.0/24"]);
        l.announce(10.0, 10.1, &["198.18.9.0/25", "198.18.9.128/25"]);
        l.withdraw(20.0, 20.1, &["198.18.9.0/24"]);
        let cap = capture(&[
            (1.0, &[], &["198.18.9.0/24"]),
            (5.5, &["198.18.9.0/24"], &[]),
            (6.5, &[], &["198.18.9.0/24"]),
            (21.0, &["198.18.9.0/24"], &[]),
            (22.0, &[], &["198.18.9.0/25", "198.18.9.128/25"]),
        ]);
        assert!(verdict(&l, &cap, Family::Ipv4).pass);
    }

    /// A daemon start empties the table: a replacement answered by the old
    /// process proves nothing about the new one.
    #[test]
    fn a_restart_starts_the_table_again() {
        let mut l = Ledger::default();
        l.announce(0.0, 0.1, &["198.18.6.0/25", "198.18.6.128/25"]);
        l.announce(31.0, 31.1, &["198.18.6.0/24"]);
        l.withdraw(40.0, 40.1, &["198.18.6.0/24"]);
        let cap = capture(&[
            (31.5, &[], &["198.18.6.0/24"]),
            (41.0, &["198.18.6.0/24"], &[]),
            (42.0, &[], &["198.18.6.0/25", "198.18.6.128/25"]),
        ]);
        let judged = |starts: &[f64]| {
            checks(&l.entries, &cap, starts, false)
                .into_iter()
                .find(|c| c.id == id(Family::Ipv4))
                .unwrap()
                .pass
        };
        assert!(!judged(&[0.0]), "one process: the /25s were in its table");
        assert!(judged(&[0.0, 30.0]), "restarted at 30: they were not");
    }

    /// Ledgers recorded before answers were: each request is answered at
    /// the next request recorded later, notes aside.
    #[test]
    fn answers_are_inferred_from_an_old_ledger() {
        let mut l = Ledger::default();
        l.push(
            0.0,
            What::Announce {
                prefix: net("198.18.7.0/24"),
                attrs: Attrs::plain(),
            },
        );
        l.push(
            0.0,
            What::Announce {
                prefix: net("198.18.8.0/24"),
                attrs: Attrs::plain(),
            },
        );
        l.push(
            3.0,
            What::Note {
                text: "disconnect".into(),
            },
        );
        l.push(
            4.0,
            What::Withdraw {
                prefix: net("198.18.7.0/24"),
            },
        );
        let a = answers(&l.entries);
        assert!(a.inferred);
        assert_eq!(a.ok.get(&0), Some(&4.0));
        assert_eq!(a.ok.get(&1), Some(&4.0));
        assert_eq!(a.ok.get(&3), None);
    }

    /// The `replace` precondition: a removal made while its replacement was
    /// still on its way to the router is counted; without one, a run that
    /// needs it fails.
    #[test]
    fn a_replacement_run_without_a_backlog_tested_nothing() {
        let mut l = Ledger::default();
        l.announce(0.0, 0.1, &["198.18.1.0/24"]);
        l.announce(10.0, 10.1, &["198.18.1.0/25", "198.18.1.128/25"]);
        l.withdraw(20.0, 20.1, &["198.18.1.0/24"]);
        let idle = capture(&[
            (1.0, &[], &["198.18.1.0/24"]),
            (11.0, &[], &["198.18.1.0/25", "198.18.1.128/25"]),
            (21.0, &["198.18.1.0/24"], &[]),
        ]);
        let busy = capture(&[
            (1.0, &[], &["198.18.1.0/24"]),
            (21.0, &[], &["198.18.1.0/25", "198.18.1.128/25"]),
            (21.5, &["198.18.1.0/24"], &[]),
        ]);
        let one = |cap: &Capture| {
            checks(&l.entries, cap, &[0.0], true)
                .into_iter()
                .find(|c| c.id == id(Family::Ipv4))
                .unwrap()
        };
        let c = one(&idle);
        assert!(!c.pass && c.reason.contains("tested nothing"), "{c:?}");
        let c = one(&busy);
        assert!(c.pass, "{c:?}");
        assert_eq!(c.detail["replacements_with_pieces_pending"], 1);
        // The block never reached the router (its announcement merged away
        // before it was sent): the /24's withdrawal had nothing to overtake,
        // so the run tested nothing. Likewise when the router got the block
        // only after the withdrawal was asked for, or never got the
        // withdrawal.
        let never = capture(&[(21.0, &[], &["198.18.1.0/25", "198.18.1.128/25"])]);
        let late = capture(&[
            (20.5, &[], &["198.18.1.0/24"]),
            (21.0, &[], &["198.18.1.0/25", "198.18.1.128/25"]),
            (21.5, &["198.18.1.0/24"], &[]),
        ]);
        let kept = capture(&[
            (1.0, &[], &["198.18.1.0/24"]),
            (21.0, &[], &["198.18.1.0/25", "198.18.1.128/25"]),
        ]);
        for cap in [&never, &late, &kept] {
            let c = one(cap);
            assert!(!c.pass && c.reason.contains("tested nothing"), "{c:?}");
        }
    }

    #[test]
    fn range_operations() {
        let a = vec![(0, 9), (20, 29)];
        let b = vec![(5, 24)];
        assert_eq!(subtract(&a, &b), vec![(0, 4), (25, 29)]);
        assert_eq!(intersect(&a, &b), vec![(5, 9), (20, 24)]);
        assert_eq!(
            normalize(vec![(5, 9), (0, 4), (11, 12)]),
            vec![(0, 9), (11, 12)]
        );
        assert_eq!(
            subtract(&vec![(0, u128::MAX)], &vec![(0, u128::MAX)]),
            vec![]
        );
        assert_eq!(
            show_range(Family::Ipv4, net("198.18.1.128/25").range()),
            "198.18.1.128/25"
        );
        assert_eq!(show_range(Family::Ipv6, net("::/0").range()), "::/0");
        assert_eq!(show_range(Family::Ipv4, (1, 2)), "0.0.0.1-0.0.0.2");
    }
}
