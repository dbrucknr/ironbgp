//! One daemon, one receiver and the client's record of what it asked for, and
//! the checks every scenario makes of them.

use std::{
    net::{IpAddr, SocketAddr},
    ops::Range,
    path::Path,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use ironbgp_client::IronbgpClient;

use crate::{
    Options,
    client::{self, Sending, community},
    daemon::{self, Daemon, LOCAL_IPV6},
    host::Guard,
    ledger::{Difference, Found, Ledger, Outcome, Request, Set, Want},
    receiver::{self, Faults, Reading, Receiver, SessionChange, Target},
    report::{Blame, Check, Evidence, Watch, blame},
    urgent::{self, Latency, Plan, Sample, Urgent, latency},
    wire,
    workload::cidr,
};

/// Attribute variants in use: 0 for the base set and the urgent blocks, the
/// rest for changes.
pub const VARIANTS: u8 = 64;
/// How long the receiver's table must stay as it is once it is right. A change
/// that comes after the last one asked for shows here.
const QUIET: Duration = Duration::from_secs(1);
/// Urgent blocks are judged over at least this long, so that a phase that takes
/// milliseconds still has some.
const MIN_SPAN: Duration = Duration::from_secs(1);
/// How often a wait looks at the daemon and the memory guard.
const LOOK: Duration = Duration::from_millis(250);

pub const RECEIVER_ASN: u32 = 65_101;

pub struct Rig<'a> {
    pub options: &'a Options,
    pub daemon: Daemon,
    pub receiver: Arc<Receiver>,
    pub connections: Vec<IronbgpClient>,
    guard: &'a Guard,
    ledger: Ledger,
    /// Requests not yet in the ledger, and where the last `send` starts.
    log: Vec<Request>,
    last: usize,
    urgent: Option<Urgent>,
    urgent_next: u32,
    samples: Vec<Sample>,
    /// Sessions the scenario itself ended, or expects to be ended.
    pub ends_allowed: usize,
    /// New routes in requests the client was told were refused.
    refused: u64,
    pub checks: Vec<Check>,
    /// An error the scenario makes ironbgpd log: part of such a line.
    pub explained: Option<&'static str>,
    /// What the blame for a failure rests on.
    watch: Watch,
    /// Routes the receiver held at the last comparison.
    pub held: usize,
}

/// What a scenario does with the rig besides the plan: the negative controls.
#[derive(Clone, Copy, Default)]
pub struct Sabotage {
    pub faults: Faults,
    /// Urgent blocks held back this long at the client.
    pub hold_back: Option<Duration>,
    /// Leaves the route limit out of the daemon's configuration.
    pub no_limit: bool,
    /// Adds an error to the daemon's log.
    pub log_error: bool,
    /// Records refusals as if the daemon had applied the request.
    pub hide_refusals: bool,
}

impl<'a> Rig<'a> {
    /// Starts a receiver and a daemon with no routes, and waits for their
    /// session.
    pub async fn start(
        options: &'a Options,
        guard: &'a Guard,
        dir: &Path,
        limit: Option<u32>,
        memory_cap_mib: Option<u32>,
        sabotage: Sabotage,
    ) -> Result<Self, String> {
        Self::start_beside(options, guard, dir, limit, memory_cap_mib, sabotage, None).await
    }

    /// The same, with a second peer in the daemon's configuration: the caller's
    /// own receiver, which listens there already.
    pub async fn start_beside(
        options: &'a Options,
        guard: &'a Guard,
        dir: &Path,
        limit: Option<u32>,
        memory_cap_mib: Option<u32>,
        sabotage: Sabotage,
        second: Option<SocketAddr>,
    ) -> Result<Self, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let dir = std::fs::canonicalize(dir).map_err(|e| e.to_string())?;
        let address = receiver::loopback(2, 1791);
        let config = receiver::Config {
            address,
            asn: RECEIVER_ASN,
            afi: options.family,
            hold_secs: options.hold_secs,
            receive_buffer: options.receive_buffer,
            faults: sabotage.faults,
        };
        let receiver = Arc::new(Receiver::start(config).await?);
        let settings = daemon::Settings {
            binary: &options.ironbgpd_bin,
            afi: options.family,
            peer: address,
            peer_asn: RECEIVER_ASN,
            second,
            limit: limit.filter(|_| !sabotage.no_limit),
            memory_cap_mib,
            extra: &options.daemon_setting,
            dir: &dir,
        };
        let daemon = Daemon::start(&settings).await?;
        guard.dut_pid.store(daemon.pid(), Ordering::Relaxed);
        daemon::complete_replay().await?;
        let mut rig = Self {
            options,
            daemon,
            receiver,
            connections: vec![daemon::connect()?],
            guard,
            ledger: Ledger::new(options.family),
            log: Vec::new(),
            last: 0,
            urgent: None,
            urgent_next: 0,
            samples: Vec::new(),
            ends_allowed: 0,
            refused: 0,
            checks: Vec::new(),
            explained: None,
            watch: Watch::new(Instant::now(), Duration::ZERO),
            held: 0,
        };
        rig.established(0).await?;
        rig.prove_delivery().await?;
        rig.start_urgent(sabotage.hold_back)?;
        Ok(rig)
    }

    /// Sends one route and takes it back. If it does not arrive, the setup is
    /// at fault, and no verdict on the daemon would mean anything.
    async fn prove_delivery(&mut self) -> Result<(), String> {
        let limit = Duration::from_secs(20);
        let p = Set::Base.prefix(self.options.family, 0);
        for want in [Some(0), None] {
            let seen = self.receiver.next(p, want.is_some());
            let outcome = client::change(&mut self.connections[0], p, want, limit).await;
            if outcome != Outcome::Applied {
                return Err(format!("the first route: {outcome:?}"));
            }
            if tokio::time::timeout(limit, seen).await.is_err() {
                return Err(format!(
                    "setup: the first route's change did not arrive within {limit:?}. IPv4 routes \
                     are originated with next hop {}, which must resolve in this host's routing \
                     table; a default route is enough",
                    client::NEXT_HOP
                ));
            }
        }
        Ok(())
    }

    /// Waits, with the urgent blocks going on, until the receiver holds about
    /// `routes` routes (if it is known how many it should) and [`MIN_SPAN`] has passed since `from`, or the settling
    /// time is up. Returns when it held them and when the wait ended. "About", because some urgent blocks are among them.
    pub async fn until_about(
        &mut self,
        routes: Option<u32>,
        from: Instant,
    ) -> Result<(Option<Instant>, Instant), String> {
        const URGENT: usize = 100;
        let mut full = None;
        if let Some(routes) = routes {
            let routes = routes as usize;
            let deadline = Instant::now() + self.options.settle();
            let about = routes..=routes + URGENT;
            self.wait(deadline, |s| {
                let there = about.contains(&s.table.len());
                full = s.changed.filter(|_| there);
                there
            })
            .await?;
        }
        let busy = self.receiver.state().counters.busy;
        self.watch.delivered(Instant::now(), busy);
        tokio::time::sleep_until((from + MIN_SPAN).into()).await;
        Ok((full, Instant::now()))
    }

    /// Starts making urgent blocks.
    pub fn start_urgent(&mut self, hold_back: Option<Duration>) -> Result<(), String> {
        let plan = Plan {
            afi: self.options.family,
            every: Duration::from_millis(self.options.urgent_interval_ms),
            deadline: self.options.settle(),
            hold_back,
        };
        self.urgent = Some(Urgent::start(
            plan,
            daemon::connect()?,
            Arc::clone(&self.receiver),
            self.urgent_next,
        ));
        Ok(())
    }

    /// Stops the urgent blocks and waits until the last is gone again.
    pub async fn stop_urgent(&mut self) {
        if let Some(u) = self.urgent.take() {
            let (samples, next) = u.finish().await;
            let (pass, detail) = urgent::answers(&samples);
            self.samples.extend(samples);
            self.urgent_next = next;
            self.check("urgent-requests", "urgent blocks", pass, detail);
        }
    }

    /// Stops them where they are, after a case that could not go on.
    pub async fn abandon_urgent(&mut self) {
        if let Some(u) = self.urgent.take() {
            u.abandon().await;
        }
    }

    /// Waits for a session after `earlier` of them were established.
    pub async fn established(&mut self, earlier: usize) -> Result<Instant, String> {
        let up = |s: &receiver::State| {
            let mut ups = s
                .sessions
                .iter()
                .filter(|e| e.change == SessionChange::Established);
            ups.nth(earlier).map(|e| e.at)
        };
        let deadline = Instant::now() + self.options.settle();
        let receiver = Arc::clone(&self.receiver);
        if self.wait(deadline, |s| up(s).is_some()).await? {
            Ok(up(&receiver.state()).expect("just seen"))
        } else {
            Err(format!("no session within {:?}", self.options.settle()))
        }
    }

    pub fn sessions_established(&self) -> usize {
        let s = self.receiver.state();
        let ups = s.sessions.iter();
        ups.filter(|e| e.change == SessionChange::Established)
            .count()
    }

    /// Waits until `ok`, or `deadline`. Fails as soon as the daemon is gone.
    pub async fn wait(
        &mut self,
        deadline: Instant,
        mut ok: impl FnMut(&receiver::State) -> bool,
    ) -> Result<bool, String> {
        loop {
            self.alive()?;
            let slice = deadline.min(Instant::now() + LOOK);
            if self.receiver.until(slice, &mut ok).await {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
        }
    }

    /// The least memory the host has had available since the harness started.
    pub fn least_free_kib(&self) -> u64 {
        self.guard.min_avail_kib.load(Ordering::Relaxed).into()
    }

    /// Fails if the daemon or the receiver is gone.
    pub fn alive(&mut self) -> Result<(), String> {
        self.guard.check()?;
        if let Some(how) = self.daemon.exit() {
            return Err(format!("ironbgpd exited ({how})"));
        }
        if !self.receiver.is_alive() {
            return Err("the receiver's thread ended".into());
        }
        Ok(())
    }

    pub fn sending(&self) -> Sending {
        Sending {
            afi: self.options.family,
            batch: self.options.batch,
            limit: self.options.settle(),
        }
    }

    /// Sends on the first connection, and waits for every answer.
    pub async fn send(&mut self, set: Set, range: Range<u32>, want: Want) {
        let how = self.sending();
        let sent = client::send(&mut self.connections[0], how, set, range, want).await;
        self.last = self.log.len();
        self.record(sent);
    }

    /// What became of each request of the last [`send`](Self::send).
    pub fn last_outcomes(&self) -> impl Iterator<Item = &Outcome> {
        self.log[self.last..].iter().map(|r| &r.outcome)
    }

    pub fn record(&mut self, requests: Vec<Request>) {
        self.log.extend(requests);
    }

    /// For the negative control: what was refused is recorded as applied.
    pub fn hide_refusals(&mut self) {
        for r in &mut self.log {
            if matches!(r.outcome, Outcome::Refused(_)) {
                r.outcome = Outcome::Applied;
            }
        }
    }

    pub fn check(&mut self, name: &'static str, phase: &str, pass: bool, detail: String) {
        if !pass {
            let of_phase = self.samples.iter().filter(|s| s.due >= self.watch.from());
            let late = of_phase.map(|s| s.sent.saturating_duration_since(s.due));
            let late = late.max().unwrap_or_default();
            let busy = self.receiver.state().counters.busy;
            self.watch.failed(phase, Instant::now(), busy, late);
        }
        self.checks.push(Check {
            name,
            phase: phase.into(),
            pass,
            detail,
        });
    }

    /// Takes every request so far into the ledger and checks that each was
    /// answered in a way that says whether it was applied.
    fn take_requests(&mut self, phase: &str) {
        let log = std::mem::take(&mut self.log);
        let mut unknown = Vec::new();
        let mut refusals = 0;
        for r in &log {
            match &r.outcome {
                Outcome::Applied => {}
                Outcome::Unknown(why) => unknown.push(why.clone()),
                Outcome::Refused(_) => {
                    refusals += 1;
                    if r.want.is_some() {
                        let new = r.range.clone().filter(|i| {
                            let p = r.set.prefix(self.options.family, *i);
                            !self.ledger.routes.contains_key(&p)
                        });
                        self.refused += new.count() as u64;
                    }
                }
            }
        }
        let mut detail = format!("{} requests, {refusals} refused", log.len());
        self.ledger.take(log);
        self.last = 0;
        if let Some(first) = unknown.first() {
            detail = format!(
                "{detail}, {} without a clear answer (first: {first})",
                unknown.len()
            );
        }
        self.check("requests", phase, unknown.is_empty(), detail);
    }

    /// The attributes each variant must arrive with.
    fn variant_of(&self, state: &receiver::State) -> Vec<Option<u8>> {
        let next_hop = if self.options.family == crate::workload::Afi::Ipv4 {
            state
                .peer
                .unwrap_or(IpAddr::from(std::net::Ipv4Addr::UNSPECIFIED))
        } else {
            LOCAL_IPV6.parse().expect("an address")
        };
        let variants: Vec<_> = (0..VARIANTS)
            .map(|v| wire::expected(daemon::ASN, next_hop, community(v)))
            .collect();
        let find = |a| variants.iter().position(|v| v == a);
        state
            .attributes()
            .map(|a| find(a).map(|v| u8::try_from(v).expect("few")))
            .collect()
    }

    fn target(&self) -> Target {
        let hasher = self.receiver.hasher();
        let next_hop = match self.options.family {
            crate::workload::Afi::Ipv4 => self.receiver.state().peer,
            crate::workload::Afi::Ipv6 => LOCAL_IPV6.parse().ok(),
        };
        let digests: Vec<u64> = (0..VARIANTS)
            .map(|v| {
                let next_hop = next_hop.unwrap_or(IpAddr::from([0, 0, 0, 0]));
                hasher.attributes(&wire::expected(daemon::ASN, next_hop, community(v)))
            })
            .collect();
        Target {
            routes: self.ledger.routes.len(),
            digest: self.ledger.routes.iter().fold(0, |sum: u64, (p, v)| {
                sum.wrapping_add(hasher.route(p, digests[usize::from(*v)]))
            }),
        }
    }

    fn compare(&mut self) -> Difference {
        // Compared as a copy. The receiver needs the lock for its KEEPALIVEs,
        // and comparing tens of millions of routes takes longer than the Hold
        // Time: ironbgpd then ended the session, rightly (RFC 4271 §6.5).
        let (table, variants) = {
            let state = self.receiver.state();
            (state.table.clone(), self.variant_of(&state))
        };
        let d = self.ledger.compare(&table, |a| variants[usize::from(a)]);
        self.held = d.held;
        d
    }

    /// Waits until the receiver holds what the requests so far leave, for at
    /// most the settling time after `from`, and checks every verdict on routes
    /// and sessions. Returns when it came to hold it. The urgent blocks must be
    /// stopped: their routes are not in the ledger.
    pub async fn settle(&mut self, phase: &str, from: Instant) -> Result<Option<Instant>, String> {
        assert!(self.urgent.is_none(), "stop the urgent blocks first");
        self.take_requests(phase);
        let deadline = from + self.options.settle();
        let (reached, d) = if self.ledger.is_certain() {
            self.receiver.aim(self.target());
            self.wait(deadline, |s| s.reached().is_some()).await?;
            let reached = self.receiver.state().reached().filter(|t| *t <= deadline);
            if reached.is_some() {
                tokio::time::sleep(QUIET).await;
            }
            (reached, self.compare())
        } else {
            // More than one state is allowed, so there is none to aim at: look
            // at the table each time it has been still for a while.
            loop {
                let still = self.still(deadline).await?;
                let d = self.compare();
                if still.is_none() || d.is_empty() {
                    break (still, d);
                }
                if !self.wait(deadline, |s| s.changed != still).await? {
                    break (None, d);
                }
            }
        };
        self.judge_routes(phase, from, reached, &d);
        self.judge_sessions(phase);
        self.alive()?;
        Ok(reached)
    }

    /// Waits until the table has not changed for `QUIET`; returns its last
    /// change, or `None` at the deadline. (It has changed: there are routes.)
    async fn still(&mut self, deadline: Instant) -> Result<Option<Instant>, String> {
        loop {
            self.alive()?;
            let last = self.receiver.state().changed;
            let quiet_at = last.map_or(Instant::now(), |t| t + QUIET);
            if Instant::now() >= quiet_at {
                return Ok(last);
            }
            if quiet_at > deadline {
                return Ok(None);
            }
            tokio::time::sleep_until(quiet_at.into()).await;
        }
    }

    fn judge_routes(
        &mut self,
        phase: &str,
        from: Instant,
        reached: Option<Instant>,
        d: &Difference,
    ) {
        let found = |f: &Found, what: &str| {
            let some: Vec<String> = f.examples.iter().map(|p| cidr(*p)).collect();
            if f.count == 0 {
                format!("0 {what}")
            } else {
                format!("{} {what}, such as {}", f.count, some.join(", "))
            }
        };
        let limit = self.options.settle();
        let settled = reached.map_or_else(
            || format!("not in the requested state within {limit:?}"),
            |t| {
                format!(
                    "{} routes after {:.2} s",
                    d.held,
                    t.saturating_duration_since(from).as_secs_f64()
                )
            },
        );
        self.check("settled", phase, reached.is_some(), settled);
        let missing = found(&d.missing, "missing");
        self.check("missing-routes", phase, d.missing.count == 0, missing);
        let stale = found(&d.stale, "stale");
        self.check("stale-routes", phase, d.stale.count == 0, stale);
        let wrong = found(&d.wrong, "with other attributes than asked for");
        self.check("wrong-attributes", phase, d.wrong.count == 0, wrong);
    }

    /// The daemon must not have logged an error or a panic so far, but for one
    /// the scenario makes it log.
    pub fn judge_log(&mut self) {
        let (pass, detail) = match self.daemon.errors() {
            Ok(errors) => match unexplained(&errors, self.explained).first() {
                None => (true, "no error, no panic".to_string()),
                Some(first) => (false, format!("such as: {first}")),
            },
            Err(e) => (false, e),
        };
        self.check("daemon-log", "end", pass, detail);
    }

    /// Every session end is either the scenario's own or a failure.
    fn judge_sessions(&mut self, phase: &str) {
        let ends = self.receiver.state().ends();
        let detail = if ends.is_empty() {
            "held".to_string()
        } else {
            format!("ended: {}", ends.join("; "))
        };
        let pass = ends.len() == self.ends_allowed;
        let detail = if pass {
            detail
        } else {
            format!("{detail} ({} expected)", self.ends_allowed)
        };
        self.check("session", phase, pass, detail);
    }

    /// The daemon's own count of refused routes must be what the client was
    /// told. A difference is a refusal nobody heard of, or a report of one that
    /// did not happen.
    pub async fn judge_refusals(&mut self, phase: &str) -> Result<(), String> {
        let counted = daemon::refused(self.options.family).await?;
        let told = self.refused;
        self.check(
            "refusals-reported",
            phase,
            counted == told,
            format!("{counted} new routes refused, {told} of them reported to the client"),
        );
        Ok(())
    }

    fn outages(&self) -> Vec<(Instant, Option<Instant>)> {
        let mut out: Vec<(Instant, Option<Instant>)> = Vec::new();
        for e in &self.receiver.state().sessions {
            match e.change {
                SessionChange::Ended(_) => out.push((e.at, None)),
                SessionChange::Established => {
                    if let Some(o) = out.last_mut() {
                        o.1.get_or_insert(e.at);
                    }
                }
            }
        }
        out
    }

    /// The urgent blocks due in `span`, and the unblocks.
    pub fn latency(&self, span: (Instant, Instant)) -> (Latency, Latency) {
        let outages = self.outages();
        (
            latency(&self.samples, true, span, &outages),
            latency(&self.samples, false, span, &outages),
        )
    }

    /// The urgent blocks due in any of `spans`, which do not overlap, as one.
    pub fn latency_over(&self, spans: &[(Instant, Instant)]) -> Latency {
        let within = |s: &&Sample| spans.iter().any(|(a, b)| s.due >= *a && s.due <= *b);
        let samples: Vec<Sample> = self.samples.iter().filter(within).cloned().collect();
        let ends = (
            spans.iter().map(|s| s.0).min(),
            spans.iter().map(|s| s.1).max(),
        );
        let (Some(from), Some(to)) = ends else {
            return Latency::default();
        };
        latency(&samples, true, (from, to), &self.outages())
    }

    /// Checks the urgent blocks due in `span` against `limit_ms`, if there is
    /// one that applies. A span in which none was due proves nothing.
    pub fn judge_latency(
        &mut self,
        phase: &str,
        span: (Instant, Instant),
        limit_ms: Option<f64>,
    ) -> Latency {
        let (l, _) = self.latency(span);
        let mut detail = format!(
            "{} blocks, p50 {:.1} ms, p99 {:.1} ms, worst {:.1} ms",
            l.count, l.p50, l.p99, l.max
        );
        if l.in_outage > 0 {
            detail = format!("{detail}; {} more waited for a session", l.in_outage);
        }
        if l.client_late > 10.0 {
            detail = format!(
                "{detail}; the client was up to {:.0} ms late",
                l.client_late
            );
        }
        if let Some(limit) = limit_ms {
            let pass = l.count > 0 && l.p99 <= limit;
            self.check(
                "block-latency",
                phase,
                pass,
                format!("{detail} (p99 limit {limit} ms)"),
            );
        }
        l
    }

    /// Waits for the daemon's memory to come back to within the tolerance of
    /// `before`, and checks that it did.
    pub async fn judge_memory(&mut self, phase: &str, before: f64) -> Result<f64, String> {
        let o = self.options;
        let allowed = before * (1.0 + o.memory_tolerance_percent / 100.0) + o.memory_floor_mib;
        let deadline = Instant::now() + Duration::from_secs(o.memory_secs);
        let mut now = f64::INFINITY;
        while now > allowed {
            self.alive()?;
            now = self.daemon.rss_mib().unwrap_or(f64::INFINITY);
            if now <= allowed || Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(LOOK).await;
        }
        self.check(
            "memory",
            phase,
            now <= allowed,
            format!("{now:.0} MiB; {before:.0} MiB before, {allowed:.0} MiB allowed"),
        );
        Ok(now)
    }

    /// Starts a phase, for the blame should it fail.
    pub fn mark(&mut self) {
        let busy = self.receiver.state().counters.busy;
        self.watch.start(Instant::now(), busy);
    }

    /// The share of the phase so far the receiver spent working.
    pub fn receiver_load(&self) -> f64 {
        let busy = self.receiver.state().counters.busy;
        self.watch.load(Instant::now(), busy)
    }

    /// Which component the first failure points to.
    pub fn blame(&mut self) -> Blame {
        let unreadable = {
            let s = self.receiver.state();
            s.sessions.iter().any(|e| match &e.change {
                SessionChange::Ended(why) => why.starts_with("unreadable"),
                SessionChange::Established => false,
            })
        };
        let first = self.watch.first().cloned();
        blame(&Evidence {
            guard_tripped: self.guard.check().is_err(),
            daemon_exit: self.daemon.exit(),
            receiver_alive: self.receiver.is_alive(),
            unreadable,
            receiver_load: first.as_ref().map_or(0.0, |f| f.receiver_load),
            client_late: first.map_or(Duration::ZERO, |f| f.client_late),
        })
    }

    pub fn read(&self, how: Reading) {
        self.receiver.read(how);
    }
}

/// The log lines in `errors` that the scenario does not account for.
fn unexplained<'a>(errors: &'a [String], explained: Option<&str>) -> Vec<&'a String> {
    let accounted = |l: &str| explained.is_some_and(|e| l.contains(e));
    errors.iter().filter(|l| !accounted(l)).collect()
}

#[cfg(test)]
mod tests {
    use super::unexplained;

    #[test]
    fn only_the_error_a_scenario_causes_is_explained() {
        let log = ["ERROR Send Hold Timer Expired: closing", "ERROR other"].map(String::from);
        assert_eq!(unexplained(&log, None).len(), 2);
        let left = unexplained(&log, Some("Send Hold Timer Expired"));
        assert_eq!(left, [&log[1]]);
    }
}
