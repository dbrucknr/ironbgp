//! Drives a real `pathvectord` through the workload and judges what its peers
//! received.
//!
//! Every step changes the model, does the corresponding thing to the system,
//! then waits for each observer's table to match (`Soak::settle`). Evidence
//! for convergence is only ever what arrived on a BGP session: management RPC
//! success is not counted, and the management API and the metrics are read
//! solely to learn whether the daemon still holds, or has closed, the session
//! of a peer that is not reading, and what it still owes that peer.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write as _,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    time::{Duration, Instant},
};

use pathvector_client::{DaemonClient as _, PathvectorClient, types::SessionState};
use tokio::time::sleep;

use super::{
    checks::{Check, CheckBook, HookOutcome, ResourceBounds, judge_peak_rss, judge_resources},
    controller::{
        Controller, ManagementEndpoint, OriginSpec, Plan, Reconciled, Routes, connect_management,
    },
    converge::{Deferred, Limits, MRAI, Timings, Watch, converge, drain},
    hooks::{self, Requirements},
    link::{Fault, ManagementLink},
    params::Params,
    procstat::{self, Sample, Sampler},
    rng::Rng,
    rtr::{MockRtr, Vrp},
    speaker::{ConnectError, Peer, Spec},
    startup::{self, Launch, Reservation},
    table::{Diff, ExpectedTable},
    topology::{Peers, Ports, Role, daemon_config_template, fill_config, peer_addresses},
    wire::{self, Announce, Defect, Prefix},
    workload::{
        DAEMON_AS, OTHER_ORIGIN_AS, ObserverKind, POOL_CAPACITY, Pool, Source, World, burst_spec,
        expected, origin_spec, prefix, source_attrs, source_next_hop,
    },
};
use crate::{
    daemon::{Daemon, LogSummary, http_get, wait_ready_on},
    promtext::Snapshot,
};

const SEND_LIMIT: Duration = Duration::from_secs(30);
const RPC_LIMIT: Duration = Duration::from_secs(30);
fn next_hop_of(spec: Spec) -> Ipv4Addr {
    source_next_hop(spec.addr.octets()[3])
}

/// Steps in a row that may fail to converge before the run is abandoned.
const GIVE_UP_AFTER: u32 = 3;

/// The watched observers, as the judge wants them. External peers are the ones
/// the daemon rate-limits.
fn watches<'a>(
    peers: &'a Peers,
    observers: &[(usize, Role)],
    before: &'a [ExpectedTable],
    after: &'a [ExpectedTable],
) -> Vec<Watch<'a>> {
    observers
        .iter()
        .map(|&(slot, i)| Watch {
            id: i.index(),
            peer: &peers[i],
            before: &before[slot],
            after: &after[slot],
            rate_limited: i.observer_kind() == Some(ObserverKind::External),
        })
        .collect()
}

/// The verdicts on everything a peer has been sent so far, over all its
/// sessions: it was all well-formed, and none of it was anything forbidden.
fn received(peer: &Peer, observer: bool) -> [(Check, Result<(), String>); 2] {
    let name = peer.spec.name;
    let verdict = |why: Option<String>| why.map_or(Ok(()), |why| Err(format!("{name}{why}")));
    let decoded = verdict(peer.decode_errors().first().map(|e| format!(": {e}")));
    let routes = if observer {
        let seen = peer.table(|t| t.forbidden_seen());
        let why = (!seen.is_empty()).then(|| format!(" was sent {seen:?}"));
        (Check::ForbiddenRoutes, verdict(why))
    } else {
        let sent = peer.table(|t| t.announced_total());
        let why = (sent != 0).then(|| format!(" was sent {sent} routes"));
        (Check::ExportRejectSilent, verdict(why))
    };
    [(Check::WireDecode, decoded), routes]
}

/// Timestamped progress, to the terminal and `events.log`.
struct EventLog {
    file: std::fs::File,
    started: Instant,
}

impl EventLog {
    fn log(&mut self, message: &str) {
        let line = format!("[{:9.3}] {message}", self.started.elapsed().as_secs_f64());
        println!("{line}");
        let _ = writeln!(self.file, "{line}");
    }
}

/// What a run produced.
#[derive(Default)]
pub struct Outcome {
    pub book: CheckBook,
    pub cycles: u32,
    pub steps: u64,
    pub timings: Timings,
    /// One sample per cycle with the tables at nominal size.
    pub settled: Vec<Sample>,
    pub series: Vec<(f64, Sample)>,
    pub peak: Option<Sample>,
    pub notes: Vec<String>,
    /// Why the workload stopped before the end, if it did.
    pub aborted: Option<String>,
    pub daemon_logs: Vec<(String, LogSummary)>,
}

mod faults;
mod outbound;
mod probes;
mod steps;

use outbound::{
    CLOSE_AFTER_END, LongStall, Outbound, SEND_HOLD_LOGGED, ShortStall, long_stall_verdict,
    send_hold_time, short_stall_verdict, watch_until,
};

type Res<T = ()> = Result<T, String>;

struct Soak {
    params: Params,
    rng: Rng,
    dir: PathBuf,
    daemon_bin: PathBuf,
    rust_log: String,
    /// The daemon configuration, ports still to be filled in.
    config: String,
    /// The one hook to reproduce, instead of the full workload.
    only: Option<&'static str>,
    ports: Ports,
    /// `ports`, held while no daemon has them.
    reserved: Option<Reservation>,
    log: EventLog,
    rtr: MockRtr,
    daemon: Option<Daemon>,
    daemon_starts: u32,
    sampler: Option<Sampler>,
    controller: Controller,
    /// What the daemon has been given to originate, where that is not the
    /// controller's desired set: after a restart, or while a fault stands.
    given: Option<Routes>,
    peers: Peers,
    /// Whether the harness means a peer to be established.
    up: [bool; Role::ALL.len()],
    /// The slow peer while it is not reading.
    stalled: bool,
    /// See [`Options::fail_fast`].
    fail_fast: bool,
    /// Advertisements owed under the daemon's rate limit.
    deferred: Deferred,
    /// Steps in a row that did not converge.
    unconverged: u32,
    /// What each source announces, across sessions.
    holdings: BTreeMap<Role, BTreeMap<Prefix, Announce>>,
    world: World,
    out: Outcome,
}

fn group_by_attrs(routes: impl IntoIterator<Item = (Prefix, Announce)>) -> Vec<Vec<u8>> {
    let mut groups: Vec<(Announce, Vec<Prefix>)> = Vec::new();
    for (p, a) in routes {
        match groups.iter_mut().find(|(g, _)| *g == a) {
            Some((_, v)) => v.push(p),
            None => groups.push((a, vec![p])),
        }
    }
    groups
        .iter()
        .flat_map(|(a, v)| wire::announce(a, v))
        .collect()
}

impl Launch for Soak {
    async fn launch(&mut self, ports: Ports) -> Res {
        if ports != self.ports {
            self.ports = ports;
            let endpoint = self.endpoint();
            self.controller.connect_to(endpoint)?;
        }
        let daemon = Daemon::spawn_with_config(
            &self.daemon_bin,
            &fill_config(&self.config, self.ports, self.rtr.addr.port()),
            &self.dir,
            &self.daemon_log_name(),
            &self.rust_log,
        )
        .map_err(|e| format!("starting {}: {e}", self.daemon_bin.display()))?;
        match &self.sampler {
            Some(s) => s.retarget(daemon.pid),
            None => self.sampler = Some(Sampler::start(daemon.pid)),
        }
        self.daemon = Some(daemon);
        let mut client = connect_management(self.endpoint())?;
        wait_ready_on(&client, self.ports.metrics, RPC_LIMIT).await?;
        // Until the first sync the daemon cannot know the canary is Invalid.
        let started = Instant::now();
        loop {
            let status = tokio::time::timeout(RPC_LIMIT, client.get_rpki_status())
                .await
                .map_err(|_| "get_rpki_status: no answer".to_string())?
                .map_err(|e| format!("get_rpki_status: {e}"))?;
            if status.connected && status.roa_count > 0 {
                return Ok(());
            }
            if started.elapsed() > RPC_LIMIT {
                return Err("the daemon never synced with the mock RTR cache".to_string());
            }
            sleep(Duration::from_millis(100)).await;
        }
    }

    fn daemon_log(&self) -> String {
        std::fs::read_to_string(self.dir.join(self.daemon_log_name())).unwrap_or_default()
    }

    async fn discard(&mut self, attempt: u32) -> Result<String, String> {
        // Its samples are not the run's.
        self.sampler = None;
        if let Some(daemon) = self.daemon.take() {
            daemon.shutdown().await;
        }
        let kept = format!(
            "pathvectord-{}-setup-attempt-{attempt}.log",
            self.daemon_starts
        );
        std::fs::rename(self.dir.join(self.daemon_log_name()), self.dir.join(&kept))
            .map_err(|e| format!("keeping the daemon log: {e}"))?;
        Ok(kept)
    }

    fn note(&mut self, message: String) {
        self.log.log(&message);
        self.out.notes.push(message);
    }
}

fn canary_vrp() -> Vrp {
    Vrp {
        prefix: prefix(Pool::Canary, 0),
        max_len: 24,
        asn: OTHER_ORIGIN_AS,
    }
}

impl Soak {
    fn bgp_addr(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self.ports.bgp))
    }

    fn endpoint(&self) -> ManagementEndpoint {
        ManagementEndpoint {
            grpc_port: self.ports.grpc,
        }
    }

    fn name(&self, i: Role) -> &'static str {
        self.peers[i].spec.name
    }

    fn churn_count(&self, nominal: usize) -> usize {
        (nominal * self.params.churn_percent / 100).max(1)
    }

    // ── The model ────────────────────────────────────────────────────────────

    /// What each observer should hold now (nothing for one that is down).
    fn expected_now(&self) -> Vec<ExpectedTable> {
        let originated = self.given.as_ref().unwrap_or(&self.controller.desired);
        Role::OBSERVERS
            .iter()
            .map(|&role| match role.observer_kind() {
                Some(kind) if self.up[role.index()] => expected(kind, originated, &self.world),
                _ => ExpectedTable::new(),
            })
            .collect()
    }

    /// The observers to judge now, each with its place in
    /// [`expected_now`](Self::expected_now).
    fn judged_observers(&self) -> impl Iterator<Item = (usize, Role)> + '_ {
        Role::OBSERVERS
            .into_iter()
            .enumerate()
            .filter(|&(_, role)| self.up[role.index()] && !(role == Role::SlowPeer && self.stalled))
    }

    // ── Judging ──────────────────────────────────────────────────────────────

    /// Waits for every judged observer to hold what it should, then records
    /// the verdicts and the latency of each change since `before`. Returns
    /// whether all converged within the deadline.
    async fn settle(&mut self, step: &str, before: Vec<ExpectedTable>, issued: Instant) -> bool {
        self.out.steps += 1;
        let after = self.expected_now();
        let observers: Vec<(usize, Role)> = self.judged_observers().collect();
        self.drop_unjudged_obligations(&observers);
        let watches = watches(&self.peers, &observers, &before, &after);
        let deadline = self.params.converge_deadline();
        let converged = converge(
            &watches,
            step,
            issued,
            Limits {
                deadline,
                late: self.params.late_bound(),
                mrai: MRAI,
            },
            &mut self.out.book,
            &mut self.out.timings,
            &mut self.deferred,
        )
        .await;
        if !converged {
            self.log
                .log(&format!("{step}: NOT converged within {deadline:?}"));
            for (w, &(_, i)) in watches.iter().zip(&observers) {
                let diff = self.deferred.outstanding(w);
                if !diff.is_empty() {
                    let link = self.peers[i].link();
                    self.log.log(&format!(
                        "  {} (up {}, {:?}): {}",
                        self.name(i),
                        link.up,
                        link.ended,
                        diff.summary()
                    ));
                }
            }
        }
        self.invariants(step);
        converged
    }

    /// The properties that must hold after every step.
    fn invariants(&mut self, step: &str) {
        let alive = self.daemon.as_mut().is_some_and(Daemon::is_running);
        self.out.book.record(
            Check::DaemonAlive,
            if alive {
                Ok(())
            } else {
                Err(format!("daemon gone at {step}"))
            },
        );
        for i in Role::ALL {
            if self.up[i.index()] && !(i == Role::SlowPeer && self.stalled) {
                self.judge_session(i, step);
            }
            for (check, verdict) in received(&self.peers[i], i.observer_kind().is_some()) {
                self.out.book.record(check, verdict);
            }
        }
    }

    /// Waits for every advertisement still held back, so that what follows
    /// starts from exact tables.
    async fn drain_deferred(&mut self) {
        let observers: Vec<(usize, Role)> = self.judged_observers().collect();
        self.drop_unjudged_obligations(&observers);
        self.log.log(&format!(
            "waiting for {} held-back advertisements",
            self.deferred.len()
        ));
        let after = self.expected_now();
        let watches = watches(&self.peers, &observers, &after, &after);
        drain(
            &watches,
            &mut self.out.book,
            &mut self.out.timings,
            &mut self.deferred,
        )
        .await;
        let before = self.expected_now();
        self.settle("held-back advertisements", before, Instant::now())
            .await;
    }

    // ── Peers ────────────────────────────────────────────────────────────────

    /// Judges what a session that is meant to be up has done since the last
    /// look: whether it ended, and the longest it was left waiting. Everything
    /// that closes or stops reading a session must call this first, or the
    /// harness's own action would erase the evidence.
    fn judge_session(&mut self, i: Role, step: &str) {
        let name = self.name(i);
        let silence = self.peers[i].take_silence();
        let bound = self.params.silence_bound();
        self.out.book.judge_silence(name, silence, bound);
        if self.peers[i].is_up() {
            self.out.book.pass(Check::NoUnexpectedReset);
        } else {
            let why = self.peers[i]
                .link()
                .ended
                .unwrap_or_else(|| "closed".to_string());
            self.log.log(&format!("{name} lost at {step}: {why}"));
            self.out
                .book
                .fail(Check::NoUnexpectedReset, format!("{name} at {step}: {why}"));
            self.up[i.index()] = false;
            self.world.sources.remove(name);
        }
    }

    /// The harness is about to end this session, or to expect its end: judges
    /// it up to now.
    fn expect_end(&mut self, i: Role, step: &str) {
        if self.up[i.index()] {
            self.judge_session(i, step);
            self.up[i.index()] = false;
        }
    }

    /// Ends the advertisements owed to an observer that is going away or
    /// stopping; whatever was already overdue fails.
    fn drop_obligations(&mut self, i: Role) {
        self.deferred.drop_observer(
            i.index(),
            &self.peers[i],
            &mut self.out.book,
            &mut self.out.timings,
        );
    }

    fn drop_unjudged_obligations(&mut self, judged: &[(usize, Role)]) {
        for i in Role::OBSERVERS {
            if !judged.iter().any(|&(_, j)| j == i) {
                self.drop_obligations(i);
            }
        }
    }

    /// Connects peer `i`; a source then announces what it holds. Returns when
    /// the session came up: latencies count from there, so that time spent
    /// sending is part of them.
    async fn bring_up(&mut self, i: Role, step: &'static str) -> Res<Instant> {
        let dst = self.bgp_addr();
        let deadline = self.params.converge_deadline();
        let took = self.peers[i]
            .connect_within(dst, deadline)
            .await
            .map_err(|e| format!("{} could not reconnect at {step}: {e}", self.name(i)))?;
        let established = Instant::now();
        // Anything left over belongs to a session already judged or not
        // meant to be healthy.
        let _ = self.peers[i].take_silence();
        self.out.timings.reconnect.push((step, took));
        self.up[i.index()] = true;
        if Role::SOURCES.contains(&i) {
            let routes = self.holdings.get(&i).cloned().unwrap_or_default();
            self.peers[i]
                .send(group_by_attrs(routes.clone()), SEND_LIMIT)
                .await?;
            let spec = self.peers[i].spec;
            self.world.sources.insert(spec.name, Source { routes });
        }
        Ok(established)
    }

    /// Reconnects whatever was lost unexpectedly (already recorded as a
    /// failure), so that later steps still test something.
    async fn ensure_up(&mut self) -> Res {
        for i in Role::LONG_LIVED {
            if !self.up[i.index()] {
                let before = self.expected_now();
                let issued = self.bring_up(i, "repair").await?;
                self.settle("repair", before, issued).await;
            }
        }
        Ok(())
    }

    async fn take_down(&mut self, i: Role) {
        self.expect_end(i, "before the harness closed it");
        self.drop_obligations(i);
        self.peers[i].close().await;
        self.world.sources.remove(self.name(i));
    }

    /// Whether the peer's session ends within the deadline.
    async fn ends(&self, i: Role) -> bool {
        let started = Instant::now();
        while self.peers[i].is_up() {
            if started.elapsed() >= self.params.converge_deadline() {
                return false;
            }
            sleep(Duration::from_millis(20)).await;
        }
        true
    }

    /// Whether the peer's session ends and then, within [`CLOSE_AFTER_END`],
    /// its TCP connection does: a read of the socket returns end-of-file or
    /// fails. A NOTIFICATION alone ends the session but not the connection.
    async fn connection_closes(&self, i: Role) -> bool {
        if !self.ends(i).await {
            return false;
        }
        let ended = Instant::now();
        while !self.peers[i].transport_closed() {
            if ended.elapsed() >= CLOSE_AFTER_END {
                return false;
            }
            sleep(Duration::from_millis(20)).await;
        }
        true
    }

    // ── Daemon lifecycle ─────────────────────────────────────────────────────

    fn daemon_log_name(&self) -> String {
        format!("pathvectord-{}.log", self.daemon_starts)
    }

    async fn start_daemon(&mut self) -> Res {
        // Only the first start comes before the workload.
        let retry = self.daemon_starts == 0;
        self.daemon_starts += 1;
        let (reserved, ports) = (self.reserved.take(), self.ports);
        startup::start(self, reserved, ports, retry).await
    }

    async fn stop_daemon(&mut self) {
        if let Some(mut daemon) = self.daemon.take() {
            if !daemon.is_running() {
                self.out
                    .book
                    .fail(Check::DaemonAlive, "daemon gone before it was stopped");
            }
            self.out
                .daemon_logs
                .push((self.daemon_log_name(), daemon.log_summary()));
            daemon.shutdown().await;
            // Keep the ports for a restart. If one is already gone, the
            // daemon will say so.
            self.reserved = Reservation::of(self.ports).ok();
        }
    }

    async fn set_import(&self, source: Role, accept: bool) -> Res {
        let mut client = connect_management(self.endpoint())?;
        let peer = source.spec().addr.to_string();
        tokio::time::timeout(RPC_LIMIT, client.set_import_default(&peer, accept))
            .await
            .map_err(|_| "set_import_default: no answer".to_string())?
            .map_err(|e| format!("set_import_default: {e}"))
    }

    /// Kills the daemon and starts it again. Peers get their routes back by
    /// re-announcing; originated routes come back only when the controller
    /// replays its whole desired set. An import restriction made just before
    /// is expected to still hold afterwards (#237).
    async fn daemon_restart(&mut self) -> Res {
        let restricted = Role::Source2;
        let name = self.name(restricted);
        let before = self.expected_now();
        let issued = Instant::now();
        self.set_import(restricted, false).await?;
        let held_back = self.world.sources.remove(name);
        self.settle("import restriction", before, issued).await;

        for i in Role::LONG_LIVED {
            self.take_down(i).await;
        }
        self.stop_daemon().await;
        self.given = Some(Routes::new());
        let endpoint = self.endpoint();
        self.controller.connect_to(endpoint)?;
        self.start_daemon().await?;
        let before = self.expected_now();
        let mut first = None;
        for i in Role::LONG_LIVED {
            let established = self.bring_up(i, "daemon restart").await?;
            first.get_or_insert(established);
        }
        let issued = first.unwrap_or_else(Instant::now);
        let kept = self.restriction_survived(restricted).await;
        if kept {
            self.world.sources.remove(name);
        } else if let Some(source) = held_back {
            self.world.sources.insert(name, source);
        }
        let learned = self
            .settle("restart, before the replay", before, issued)
            .await;
        let before = self.expected_now();
        let issued = Instant::now();
        self.given = None;
        self.controller.reconcile().await?;
        let replayed = self.settle("controller replay", before, issued).await;
        self.judge_step(
            Check::DaemonRestartReplay,
            "daemon restart",
            learned && replayed,
        );
        self.out
            .book
            .hook(hooks::RESTRICTION, restriction_outcome(kept, name));
        if kept {
            // Lift it, so that the run ends as it began.
            let before = self.expected_now();
            let issued = Instant::now();
            self.set_import(restricted, true).await?;
            let routes = self.holdings.get(&restricted).cloned().unwrap_or_default();
            self.world.sources.insert(name, Source { routes });
            self.settle("restriction lifted", before, issued).await;
        }
        Ok(())
    }

    /// Whether no observer is ever sent anything `source` announces, judged
    /// only once everything else has reached them, so that silence is not just
    /// the daemon being slow.
    async fn restriction_survived(&mut self, source: Role) -> bool {
        let announced: Vec<Prefix> = self
            .holdings
            .get(&source)
            .map(|h| h.keys().copied().collect())
            .unwrap_or_default();
        let name = self.name(source);
        let own = self.world.sources.remove(name);
        let others = self.expected_now();
        if let Some(own) = own {
            self.world.sources.insert(name, own);
        }
        let started = Instant::now();
        loop {
            let sent = Role::OBSERVERS.into_iter().any(|o| {
                self.peers[o].table(|t| {
                    announced
                        .iter()
                        .any(|&p| t.announced_before(p, Instant::now()).is_some())
                })
            });
            let rest_arrived = Role::OBSERVERS
                .into_iter()
                .enumerate()
                .all(|(slot, o)| self.peers[o].table(|t| t.diff(&others[slot]).missing.is_empty()));
            if sent {
                return false;
            }
            if rest_arrived && started.elapsed() >= self.params.probe_window() {
                return true;
            }
            // Cannot be shown to have been kept.
            if started.elapsed() >= self.params.converge_deadline() {
                return false;
            }
            sleep(Duration::from_millis(50)).await;
        }
    }

    // ── Workload ─────────────────────────────────────────────────────────────

    /// With `--fail-fast`, ends the run at the first failure, which the
    /// evidence keeps.
    fn stop_if_failed(&self) -> Res {
        match self.out.book.first_failure() {
            Some(why) if self.fail_fast => Err(format!("--fail-fast: {why}")),
            _ => Ok(()),
        }
    }

    fn give_up_if_stuck(&self) -> Res {
        if self.unconverged >= GIVE_UP_AFTER {
            return Err(format!(
                "{} steps in a row did not converge",
                self.unconverged
            ));
        }
        Ok(())
    }

    /// Starts the daemon and brings up every long-lived peer with what it
    /// announces. Nothing is originated yet.
    async fn prepare(&mut self) -> Res<Instant> {
        self.start_daemon().await?;
        let canaries = [prefix(Pool::Canary, 0), prefix(Pool::Canary, 1)];
        for i in Role::OBSERVERS {
            self.peers[i].table(|t| t.forbid(canaries));
        }
        for i in Role::SOURCES {
            let spec = self.peers[i].spec;
            let count = if i == Role::FaultySource {
                (self.params.source_routes / 4).max(2)
            } else {
                self.params.source_routes
            };
            let held: BTreeMap<Prefix, Announce> = (0..count)
                .map(|n| {
                    let a = source_attrs(&mut self.rng, spec.asn, next_hop_of(spec));
                    (prefix(i.pool(), n), a)
                })
                .collect();
            self.holdings.insert(i, held);
        }
        // Source 1 also carries the routes whose validity changes, and the
        // one that is Invalid throughout.
        let spec = self.peers[Role::Source1].spec;
        let plain = Announce {
            origin: 0,
            as_path: vec![spec.asn],
            next_hop: next_hop_of(spec),
            med: None,
            communities: Vec::new(),
            large_communities: Vec::new(),
        };
        let held = self.holdings.entry(Role::Source1).or_default();
        for n in 0..self.params.rpki_routes {
            held.insert(prefix(Pool::Rpki, n), plain.clone());
        }
        held.insert(canary_vrp().prefix, plain);
        self.world.invalid.insert(canary_vrp().prefix);

        for n in 0..self.params.controller_routes {
            let spec = origin_spec(&mut self.rng);
            self.controller
                .desired
                .insert(prefix(Pool::Controller, n), spec);
        }

        self.given = Some(Routes::new());
        let mut first = None;
        for i in Role::LONG_LIVED {
            let established = self.bring_up(i, "initial").await?;
            first.get_or_insert(established);
        }
        Ok(first.unwrap_or_else(Instant::now))
    }

    /// [`prepare`](Self::prepare), then originates and waits for every
    /// observer to hold everything.
    async fn setup(&mut self) -> Res {
        let issued = self.prepare().await?;
        // What an observer had before is nothing, as it was not yet up.
        let before = vec![ExpectedTable::new(); Role::OBSERVERS.len()];
        self.given = None;
        self.controller.reconcile().await?;
        if !self.settle("initial convergence", before, issued).await {
            return Err("the initial tables never converged".to_string());
        }
        Ok(())
    }

    async fn cycle(&mut self, cycle: u32) -> Res {
        let mut steps = vec![0, 1, 2, 3, 4, 5, 6, 8, 9];
        if cycle.is_multiple_of(self.params.slow_every) {
            steps.push(7);
        }
        self.rng.shuffle(&mut steps);
        for step in steps {
            self.give_up_if_stuck()?;
            self.ensure_up().await?;
            let name = [
                "source churn",
                "controller churn",
                "source reset",
                "observer reset",
                "RPKI changes",
                "treat-as-withdraw",
                "header error",
                "slow peer",
                "controller misses events",
                "ambiguous RPC outcomes",
            ][step];
            self.log.log(&format!("cycle {cycle}: {name}"));
            match step {
                0 => self.source_churn().await?,
                1 => self.controller_churn().await?,
                2 => self.source_reset().await?,
                3 => self.observer_reset().await?,
                4 => self.rpki().await?,
                5 => self.treat_as_withdraw().await?,
                6 => self.header_error().await?,
                7 => self.slow_peer().await?,
                8 => self.controller_missed_events().await?,
                _ => self.controller_ambiguous_rpc().await?,
            }
            self.stop_if_failed()?;
        }
        // Quiet, then check nothing moved after convergence was declared.
        sleep(Duration::from_secs(1)).await;
        let before = self.expected_now();
        self.settle("quiet period", before, Instant::now()).await;
        let pid = self.daemon.as_ref().map(|d| d.pid);
        if let Some(sample) = pid.and_then(procstat::sample) {
            self.out.settled.push(sample);
        }
        Ok(())
    }

    async fn workload(&mut self) -> Res {
        if let Some(hook) = self.only {
            return self.reproduce(hook).await;
        }
        self.setup().await?;
        let started = Instant::now();
        let duration = Duration::from_secs(self.params.duration_secs);
        let mut cycle = 0;
        while cycle < self.params.cycles || started.elapsed() < duration {
            self.cycle(cycle).await?;
            cycle += 1;
            self.out.cycles = cycle;
        }
        // Growth is judged before the restart resets the process, and without
        // the first cycle, in which caches and arenas fill.
        let settled = self.out.settled.get(1..).unwrap_or_default().to_vec();
        let bounds = ResourceBounds {
            max_rss_growth_mb: self.params.max_rss_growth_mb,
            max_fd_growth: self.params.max_fd_growth,
            max_thread_growth: self.params.max_thread_growth,
        };
        judge_resources(&mut self.out.book, &settled, &bounds);
        self.drain_deferred().await;
        self.stop_if_failed()?;
        self.hooks().await?;
        self.stop_if_failed()?;
        self.log.log("daemon restart and controller replay");
        self.daemon_restart().await?;
        // Nothing may be left owed and unjudged when the run ends.
        self.drain_deferred().await;
        Ok(())
    }
}

/// Whether a daemon started here could write the kernel routing table, which
/// would install the workload's synthetic routes on this host: Linux with
/// `CAP_NET_ADMIN` (bit 12 of the effective set).
fn kernel_routes_writable(proc_status: &str) -> bool {
    proc_status
        .lines()
        .find_map(|l| l.strip_prefix("CapEff:"))
        .and_then(|v| u64::from_str_radix(v.trim(), 16).ok())
        .is_some_and(|caps| caps & (1 << 12) != 0)
}

/// The #237 hook: an acknowledged policy change is to survive a restart.
fn restriction_outcome(kept: bool, source: &str) -> HookOutcome {
    if kept {
        HookOutcome::Xpass(format!("{source} stayed rejected after the restart"))
    } else {
        HookOutcome::Xfail(format!(
            "{source}'s import was set to reject and acknowledged; after the restart its routes \
             were accepted and advertised again"
        ))
    }
}

/// Resolves on SIGINT or SIGTERM.
async fn interrupted() -> String {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut int), Ok(mut term)) = (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
    ) else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = int.recv() => "interrupted by SIGINT".to_string(),
        _ = term.recv() => "interrupted by SIGTERM".to_string(),
    }
}

/// One recorded failure to reproduce instead of the full workload.
#[derive(Debug, Clone)]
pub struct Only {
    pub hook: &'static str,
    /// The daemon configuration it was recorded with.
    pub daemon_config: String,
}

/// How to run, apart from what the workload is.
#[derive(Debug, Clone)]
pub struct Options {
    pub daemon_bin: PathBuf,
    /// Where the evidence goes.
    pub dir: PathBuf,
    /// `RUST_LOG` for the daemon.
    pub rust_log: String,
    pub allow_kernel_routes: bool,
    /// Hooks that must work.
    pub required: Requirements,
    pub only: Option<Only>,
    /// Stop at the first failure: for negative controls, which only need to
    /// show that something fails, and should not hold a host for a whole run.
    pub fail_fast: bool,
}

/// Runs the workload. Never panics on a daemon failure: whatever stopped the
/// run is in [`Outcome::aborted`], and checks it did not reach are not run.
///
/// # Errors
///
/// Only if the harness cannot set itself up (parameters, ports, files).
pub async fn run(params: Params, options: Options) -> Res<Outcome> {
    params.validate()?;
    let dir = &options.dir;
    if std::fs::read_to_string("/proc/self/status").is_ok_and(|s| kernel_routes_writable(&s))
        && !options.allow_kernel_routes
    {
        return Err(
            "this process has CAP_NET_ADMIN, so the daemon would install the synthetic routes in \
             the kernel routing table; run unprivileged, or in a throwaway network namespace with \
             --allow-kernel-routes"
                .to_string(),
        );
    }
    crate::config::preflight(&peer_addresses())?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let log = EventLog {
        file: std::fs::File::create(dir.join("events.log")).map_err(|e| e.to_string())?,
        started: Instant::now(),
    };
    // Held from here, so that nothing the harness binds is given one.
    let reserved = Reservation::new()?;
    let ports = reserved.ports;
    let rtr = MockRtr::start(BTreeSet::from([canary_vrp()]))
        .await
        .map_err(|e| format!("mock RTR cache: {e}"))?;
    let controller = Controller::new(
        ManagementEndpoint {
            grpc_port: ports.grpc,
        },
        RPC_LIMIT,
        params.rpc_batch,
    )?;
    let mut soak = Soak {
        rng: Rng::new(params.seed),
        params,
        dir: dir.clone(),
        daemon_bin: options.daemon_bin,
        rust_log: options.rust_log,
        only: options.only.as_ref().map(|o| o.hook),
        config: options
            .only
            .map_or_else(daemon_config_template, |o| o.daemon_config),
        ports,
        reserved: Some(reserved),
        log,
        rtr,
        daemon: None,
        daemon_starts: 0,
        sampler: None,
        controller,
        given: None,
        peers: Peers::default(),
        up: [false; Role::ALL.len()],
        stalled: false,
        fail_fast: options.fail_fast,
        unconverged: 0,
        deferred: Deferred::default(),
        holdings: BTreeMap::new(),
        world: World::default(),
        out: Outcome::default(),
    };
    soak.out.book.required = options.required;
    soak.log.log(&format!(
        "{} run, seed {}",
        soak.params.mode, soak.params.seed
    ));
    // An interrupted run still leaves its evidence, marked as aborted.
    let finished = tokio::select! {
        result = soak.workload() => result,
        signal = interrupted() => Err(signal),
    };
    if let Err(e) = finished {
        soak.log.log(&format!("ABORTED: {e}"));
        soak.out.aborted = Some(e);
    }
    soak.stop_daemon().await;
    let sampled = soak.sampler.take().map(|sampler| Sampled {
        peaks: sampler.peaks(),
        series: sampler.series.lock().unwrap().clone(),
    });
    let peers = Role::ALL
        .into_iter()
        .map(|i| (&soak.peers[i], i.observer_kind().is_some()));
    conclude(&mut soak.out, sampled, peers, soak.params.max_rss_mb);
    Ok(soak.out)
}

/// What the sampler saw of the daemon over the whole run.
struct Sampled {
    peaks: Sample,
    series: Vec<(f64, Sample)>,
}

/// Closes the books once the daemon is gone: what is kept for the whole run is
/// judged over the whole run, however late it arrived or was sampled. This only
/// adds failures, so a check that no step exercised stays not run.
fn conclude<'a>(
    out: &mut Outcome,
    sampled: Option<Sampled>,
    peers: impl IntoIterator<Item = (&'a Peer, bool)>,
    max_rss_mb: u64,
) {
    for (peer, observer) in peers {
        for (check, verdict) in received(peer, observer) {
            // Once is enough: the steps may have recorded it already.
            if let Err(why) = verdict
                && out.book.tally(check).failed == 0
            {
                out.book.fail(check, why);
            }
        }
    }
    if let Some(sampled) = sampled {
        judge_peak_rss(&mut out.book, sampled.peaks.rss_kb, max_rss_mb);
        out.peak = Some(sampled.peaks);
        out.series = sampled.series;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::soak::checks::Status;

    #[test]
    fn a_restriction_lost_by_the_restart_is_never_a_pass() {
        assert_eq!(restriction_outcome(false, "s").label(), "XFAIL");
        assert_eq!(restriction_outcome(true, "s").label(), "XPASS");
    }

    fn sample(rss_mib: u64) -> Sample {
        Sample {
            rss_kb: rss_mib * 1024,
            threads: Some(8),
            fds: Some(30),
        }
    }

    /// The cap holds over the whole run, not only up to the end of the cycles:
    /// the drain, the probes and the restart come after.
    #[test]
    fn a_peak_first_seen_after_the_cycle_loop_fails_the_run() {
        let bounds = ResourceBounds {
            max_rss_growth_mb: 64,
            max_fd_growth: 8,
            max_thread_growth: 8,
        };
        let mut out = Outcome::default();
        judge_resources(&mut out.book, &[sample(100); 6], &bounds);
        assert_eq!(out.book.status(Check::RssBounded), Status::Pass);

        let sampled = Sampled {
            peaks: sample(1024),
            series: Vec::new(),
        };
        conclude(&mut out, Some(sampled), [], 512);
        assert_eq!(out.book.status(Check::RssBounded), Status::Fail);
        assert_eq!(out.peak.map(|p| p.rss_kb), Some(1024 * 1024));
    }

    /// Nothing the daemon sent goes unjudged for arriving after the last step.
    #[tokio::test]
    async fn a_malformed_message_after_the_last_step_fails_the_run() {
        let (peer, daemon) = crate::soak::converge::tests::observer().await;
        daemon.send(vec![wire::bad_marker()]).unwrap();
        sleep(Duration::from_millis(300)).await;
        assert!(!peer.decode_errors().is_empty());
        let mut out = Outcome::default();
        conclude(&mut out, None, [(&peer, true)], 512);
        assert_eq!(out.book.status(Check::WireDecode), Status::Fail);
        // Only failures are added: a check no step exercised is not passed.
        assert_eq!(out.book.status(Check::ForbiddenRoutes), Status::NotRun);
    }

    #[test]
    fn net_admin_is_recognised_in_the_effective_set() {
        assert!(kernel_routes_writable(
            "Name:\tx\nCapEff:\t000001ffffffffff\n"
        ));
        assert!(!kernel_routes_writable("CapEff:\t00000000a80425fb\n"));
        assert!(!kernel_routes_writable("Name:\tx\n"));
    }
}
