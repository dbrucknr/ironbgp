//! The controller: cycles of load, steady changes, bursts and quiet, each
//! request on the list and in the ledger before its RPC is sent.
//!
//! The single changes whose latency is judged are sent on time whatever the
//! daemon is doing: a request does not wait for the answer to the one before
//! it, so a stall shows in every change it delays and not in one.

use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ironbgp_client::error::ClientError;
use ironbgp_client::types::{NextHopRequirement, Origin, OriginateRouteParams};
use ironbgp_client::{DaemonClient, IronbgpClient};
use tokio::sync::watch;
use tokio::task::JoinSet;

use super::fault::Fault;
use super::judge::{EMPTY, FINAL};
use super::model::{List, TOGGLE, attrs, members, net};
use super::monitor::{METRICS, metrics, scrape, series};
use super::plan::{FAILED_TABLES_KEPT, Plan};
use super::records::{self as rec, Ask, Checkpoint, Phase, PhaseKind, Request, Set, Writer};
use super::router::Router;
use crate::exec::now;
use crate::judge::model::{SPEAKER_AS, SPEAKER_V4, community};
use crate::judge::scenarios::Rng;

const RPC: Duration = Duration::from_secs(120);
/// Seconds the router has to work through a load before the run stops as
/// failed. FRR 10.7.1 took 7 to 10 s after 2.9M routes, and over 10 s in later
/// cycles of an hour (2026-12-24).
const CATCH_UP: f64 = 60.0;

/// The waits before each resend of a refused request: 3.15 s in all, more
/// than the one second a stalled log reader holds the request places for
/// (ADR-094, #709), and short against a pass over the pool, so a resent
/// single cannot overtake the next change of its address.
const RESEND_MS: [u64; 6] = [50, 100, 200, 400, 800, 1600];

/// Why one send of a request did not succeed.
enum Sent {
    /// `ABORTED`: nothing was applied; send it again.
    Refused(String),
    Failed(String),
}

impl From<ClientError> for Sent {
    fn from(e: ClientError) -> Self {
        match &e {
            ClientError::Rpc(s) if s.code() == tonic::Code::Aborted => {
                Sent::Refused(s.message().to_owned())
            }
            _ => Sent::Failed(e.to_string()),
        }
    }
}

/// The list, the ledger and the clock of the last request.
struct Books {
    list: List,
    out: Writer,
    seq: u64,
    /// When the last request was made, and when one was last answered.
    asked: f64,
    answered: f64,
}

/// Everything the tasks share.
pub struct Shared {
    books: Mutex<Books>,
    pub plan: Arc<Plan>,
    pub fault: Option<Fault>,
    pub dir: PathBuf,
    pub ip: String,
    pub router: Arc<Router>,
    pub stop: watch::Receiver<Option<String>>,
    /// Fault: pauses the sampler.
    pub pause: Arc<AtomicBool>,
}

/// Why the workload ended before its end.
pub type Stopped = String;

/// One change of one set: which addresses, and to what.
#[derive(Clone, Copy)]
struct Change {
    set: Set,
    announce: bool,
    first: usize,
    step: usize,
    count: usize,
    version: u16,
}

impl Shared {
    /// # Errors
    ///
    /// When the ledger cannot be created.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        plan: Arc<Plan>,
        fault: Option<Fault>,
        dir: PathBuf,
        ip: String,
        router: Arc<Router>,
        stop: watch::Receiver<Option<String>>,
        pause: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        Ok(Shared {
            books: Mutex::new(Books {
                list: List::new(plan.params.routes, plan.params.pool),
                out: Writer::create(&dir.join(rec::REQUESTS))?,
                seq: 0,
                asked: now(),
                answered: now(),
            }),
            plan,
            fault,
            dir,
            ip,
            router,
            stop,
            pause,
        })
    }

    fn books(&self) -> Result<std::sync::MutexGuard<'_, Books>, Stopped> {
        self.books
            .lock()
            .map_err(|_| "a task of the controller panicked".to_owned())
    }

    /// # Errors
    ///
    /// When the API address is not usable.
    pub fn client(&self) -> Result<IronbgpClient, String> {
        IronbgpClient::connect(format!("http://{}:51200", self.ip)).map_err(|e| e.to_string())
    }

    fn stopped(&self) -> Result<(), Stopped> {
        self.stop.borrow().clone().map_or(Ok(()), Err)
    }

    /// Waits, unless the run is stopped.
    async fn pause(&self, secs: f64) -> Result<(), Stopped> {
        let mut stop = self.stop.clone();
        tokio::select! {
            () = tokio::time::sleep(Duration::from_secs_f64(secs.max(0.0))) => {}
            _ = stop.wait_for(Option::is_some) => {}
        }
        self.stopped()
    }

    /// Writes the request down, puts it on the list, and sends it.
    async fn request(&self, client: &mut IronbgpClient, c: Change) -> Result<(), Stopped> {
        let ask = {
            let mut b = self.books()?;
            let ask = Ask {
                seq: b.seq,
                t: now(),
                set: c.set,
                announce: c.announce,
                first: c.first,
                step: c.step,
                count: c.count,
                version: if c.announce { c.version } else { 0 },
            };
            b.seq += 1;
            b.asked = ask.t;
            b.out.put(&Request::Ask(ask.clone()))?;
            b.list.apply(&ask);
            ask
        };
        if self.fault == Some(Fault::Delay) && c.set == Set::Pool && ask.seq % 10 == 9 {
            let late = 1.5 * self.plan.limits.load_p99_ms / 1000.0;
            tokio::time::sleep(Duration::from_secs_f64(late)).await;
        }
        let size = match c.set {
            Set::Bulk => self.plan.params.routes,
            Set::Pool => self.plan.params.pool,
            Set::Held | Set::Toggle => 1,
            Set::InLoad => self.plan.params.in_load,
        };
        // Sent again while it is refused (ADR-096): `ABORTED` means nothing of
        // it was applied. Its latency still counts from `ask.t`, so the delay
        // shows; the count is in its answer.
        let mut refused = 0u32;
        let error = timed(async {
            loop {
                match self.send(client, &ask, c, size).await {
                    Err(Sent::Refused(why)) => {
                        let Some(ms) = RESEND_MS.get(refused as usize) else {
                            return Err(format!("refused {} times: {why}", refused + 1));
                        };
                        refused += 1;
                        tokio::time::sleep(Duration::from_millis(*ms)).await;
                    }
                    Err(Sent::Failed(e)) => return Err(e),
                    Ok(()) => return Ok(()),
                }
            }
        })
        .await
        .err();
        let mut b = self.books()?;
        b.answered = now();
        let answer = Request::Answer {
            seq: ask.seq,
            t: b.answered,
            error,
            refused,
        };
        b.out.put(&answer)
    }

    /// Sends one request once.
    async fn send(
        &self,
        client: &mut IronbgpClient,
        ask: &Ask,
        c: Change,
        size: usize,
    ) -> Result<(), Sent> {
        let urgent = self.plan.params.urgent && by_single_call(c);
        if c.announce {
            let routes: Vec<_> = members(ask, size)
                .filter_map(|i| self.route(c.set, i, c.version))
                .collect();
            if urgent {
                client
                    .originate_urgent_routes(routes)
                    .await
                    .map_err(Sent::from)?;
                return Ok(());
            }
            if by_single_call(c) {
                for route in routes {
                    client.originate_route(route).await.map_err(Sent::from)?;
                }
                return Ok(());
            }
            let want = routes.len();
            let got = client.originate_routes(routes).await.map_err(Sent::from)?;
            if got.count as usize != want {
                return Err(Sent::Failed(format!("{} of {want} accepted", got.count)));
            }
        } else {
            let prefixes: Vec<_> = members(ask, size)
                .map(|i| net(c.set, i).to_string())
                .collect();
            if urgent {
                client
                    .withdraw_urgent_routes(prefixes)
                    .await
                    .map_err(Sent::from)?;
                return Ok(());
            }
            if by_single_call(c) {
                for prefix in &prefixes {
                    client
                        .withdraw_originated_route(prefix)
                        .await
                        .map_err(Sent::from)?;
                }
                return Ok(());
            }
            client
                .withdraw_originated_routes(prefixes)
                .await
                .map_err(Sent::from)?;
        }
        Ok(())
    }

    /// What is sent for one announcement; nothing under `drop-route`.
    fn route(&self, set: Set, i: usize, version: u16) -> Option<OriginateRouteParams> {
        let mut communities = attrs(version).communities;
        if set == Set::Bulk && i == 3 {
            match self.fault {
                Some(Fault::DropRoute) => return None,
                Some(Fault::WrongAttribute) => {
                    communities.push(community(u16::try_from(SPEAKER_AS).unwrap_or(0), 13));
                }
                _ => {}
            }
        }
        Some(OriginateRouteParams {
            prefix: net(set, i).to_string(),
            next_hop: SPEAKER_V4.to_string(),
            origin: Origin::Incomplete,
            communities,
            large_communities: Vec::new(),
            extended_communities: Vec::new(),
            local_pref: None,
            med: None,
            next_hop_requirement: NextHopRequirement::default(),
        })
    }

    /// Sends a full load, and beside it, at even points of it, a block of each
    /// probe address kept for that.
    async fn load(
        self: &Arc<Self>,
        client: &mut IronbgpClient,
        single: &IronbgpClient,
        whole: Change,
    ) -> Result<(), Stopped> {
        let (batch, blocks) = (self.plan.params.batch.max(1), self.plan.params.in_load);
        let requests = whole.count.div_ceil(batch);
        let mut sent: JoinSet<Result<(), Stopped>> = JoinSet::new();
        let mut next = 0;
        let start = now();
        for k in 0..requests {
            let wait = due(k * batch, self.plan.params.load_rate) - (now() - start);
            if wait > 0.0 {
                self.stopped()?;
                tokio::time::sleep(Duration::from_secs_f64(wait)).await;
            }
            // As the single changes: not waiting for an answer, nor making
            // the load wait for one.
            while next < blocks && block_before(next, blocks, requests) <= k {
                let (me, mut client) = (self.clone(), single.clone());
                let block = Change {
                    first: next,
                    ..one(Set::InLoad, true)
                };
                sent.spawn(async move { me.request(&mut client, block).await });
                next += 1;
            }
            let part = Change {
                first: whole.first + k * batch,
                count: batch.min(whole.count - k * batch),
                ..whole
            };
            self.batches(client, part).await?;
        }
        while let Some(r) = sent.join_next().await {
            r.map_err(|e| e.to_string())??;
        }
        Ok(())
    }

    /// Sends `c` in requests of at most `batch` routes.
    async fn batches(&self, client: &mut IronbgpClient, c: Change) -> Result<(), Stopped> {
        let batch = self.plan.params.batch.max(1);
        let size = match c.set {
            Set::Bulk => self.plan.params.routes,
            _ => self.plan.params.pool,
        };
        for k in (0..c.count).step_by(batch) {
            self.stopped()?;
            self.request(
                client,
                Change {
                    first: (c.first + k * c.step) % size.max(1),
                    count: batch.min(c.count - k),
                    ..c
                },
            )
            .await?;
        }
        Ok(())
    }

    /// Single changes at the plan's rate until told to stop, then until each
    /// is answered. Gives back where in the pool to go on, and when it stopped
    /// asking: late answers are no part of the bursts.
    async fn singles(
        self: Arc<Self>,
        client: IronbgpClient,
        order: Arc<Vec<usize>>,
        mut at: usize,
        enough: Arc<AtomicBool>,
    ) -> Result<(usize, f64), Stopped> {
        let mut tick = tokio::time::interval(Duration::from_secs_f64(
            1.0 / self.plan.params.rate.max(0.01),
        ));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
        let mut sent: JoinSet<Result<(), Stopped>> = JoinSet::new();
        loop {
            tick.tick().await;
            if enough.load(Ordering::Relaxed) || self.stopped().is_err() {
                break;
            }
            let i = order[at % order.len()];
            at += 1;
            let change = Change {
                set: Set::Pool,
                // One pass over the pool blocks, the next unblocks.
                announce: self.books()?.list.version(Set::Pool, i) == 0,
                first: i,
                step: 1,
                count: 1,
                version: 1,
            };
            let (me, mut client) = (self.clone(), client.clone());
            sent.spawn(async move { me.request(&mut client, change).await });
            while let Some(r) = sent.try_join_next() {
                r.map_err(|e| e.to_string())??;
            }
        }
        let stopped = now();
        while let Some(r) = sent.join_next().await {
            r.map_err(|e| e.to_string())??;
        }
        // The last of them may have been asked for just after the last tick.
        Ok((at, stopped.max(self.books()?.asked + 1e-6)))
    }

    /// Waits until ironbgpd has nothing left to send.
    async fn drained(&self) -> Result<(), Stopped> {
        const LEFT: [&str; 2] = [
            "ironbgpd_bgp_outbound_pending_prefixes",
            "ironbgpd_bgp_outbound_walk_prefixes_remaining",
        ];
        #[allow(clippy::cast_precision_loss)]
        let give_up = now() + 60.0 + self.plan.params.routes as f64 / 5000.0;
        loop {
            self.pause(0.25).await?;
            let left = scrape(&self.ip, METRICS)
                .await
                .and_then(|t| metrics(&t, &LEFT));
            // Not drained in time: the quiet phase's check says so.
            if now() > give_up
                || left.is_ok_and(|m| m.len() == LEFT.len() && m.values().sum::<f64>() < 1.0)
            {
                return Ok(());
            }
        }
    }

    /// Compares the router's table with the list, the settling time having
    /// passed, and keeps the table if it is the first, the last or differs.
    async fn checkpoint(&self, out: &mut Checks, label: &str, keep: bool) -> Result<(), Stopped> {
        let (list, answered) = {
            let b = self.books()?;
            (b.list.clone(), b.answered)
        };
        self.pause(answered + self.plan.params.settle - now())
            .await?;
        let t = now();
        let originated = scrape(&self.ip, METRICS)
            .await
            .ok()
            .and_then(|t| series(&t, "ironbgpd_bgp_originated_routes{afi=\"ipv4\"}"));
        let files = self.router.files(label);
        let mut c = self
            .router
            .compare(&self.dir, &files, list)
            .await
            .unwrap_or_else(|e| Checkpoint {
                error: Some(e),
                ..Checkpoint::default()
            });
        label.clone_into(&mut c.label);
        c.t = t;
        c.settled = t - answered;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let originated = originated.map(|v| v as u64);
        c.originated = originated;
        let bad = !c.problems().is_empty();
        if bad {
            eprintln!("soak: checkpoint {label}: {}", c.problems().join("; "));
        }
        if keep || (bad && out.kept < FAILED_TABLES_KEPT) {
            out.kept += u64::from(bad && !keep);
            c.table = Some(format!("tables/{}", files[0]));
        } else {
            for name in &files {
                let path = self.dir.join("tables").join(name);
                match std::fs::remove_file(&path) {
                    // A read that failed may have left no file.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound && c.error.is_some() => {}
                    r => r.map_err(|e| format!("{}: {e}", path.display()))?,
                }
            }
        }
        out.file.put(&c)
    }

    /// Blocks the held probe address: before the cycles.
    ///
    /// # Errors
    ///
    /// When it cannot be recorded.
    pub async fn hold(&self, announce: bool) -> Result<(), Stopped> {
        let mut client = self.client()?;
        self.request(&mut client, one(Set::Held, announce)).await
    }

    /// Runs the cycles, then the last checkpoint and the withdrawal of every
    /// route. Returns the cycles completed, and why it stopped early, if so.
    pub async fn run(self: &Arc<Self>) -> (usize, Option<Stopped>) {
        let mut cycles = 0;
        let r = self.all(&mut cycles).await;
        (cycles, r.err())
    }

    async fn all(self: &Arc<Self>, cycles: &mut usize) -> Result<(), Stopped> {
        let p = &self.plan.params;
        let mut phases = Writer::create(&self.dir.join(rec::PHASES))?;
        let mut checks = Checks {
            file: Writer::create(&self.dir.join(rec::CHECKPOINTS))?,
            kept: 0,
        };
        let mut rng = Rng::new(p.seed);
        let order = Arc::new(shuffled(p.pool, &mut rng));
        let (mut client, single) = (self.client()?, self.client()?);
        let (mut at, mut bursts) = (0, 0usize);
        let begun = now();
        // The phases' start and end so far.
        let mut ran: Option<(f64, f64)> = None;
        while ran.is_none_or(|(start, end)| !p.long_enough(start, end)) {
            let cycle = *cycles;
            let version = u16::try_from(cycle + 1).unwrap_or(u16::MAX);
            let mut phase = |kind, start: f64, end: f64| -> Result<f64, String> {
                phases.put(&Phase {
                    cycle,
                    kind,
                    start,
                    end,
                })?;
                Ok(end)
            };
            let whole = Change {
                set: Set::Bulk,
                announce: true,
                first: 0,
                step: 1,
                count: p.routes,
                version,
            };
            let start = now();
            let enough = Arc::new(AtomicBool::new(false));
            let singles = tokio::spawn(self.clone().singles(
                single.clone(),
                order.clone(),
                at,
                enough.clone(),
            ));
            let busy = async {
                self.load(&mut client, &single, whole).await?;
                self.drained().await?;
                // The last request of the load: behind all of it at the
                // router, so its effect shows the router has caught up.
                self.request(&mut client, one(Set::Toggle, true)).await?;
                let t = phase(PhaseKind::Load, start, now())?;
                self.steady(&mut client, cycle, t).await?;
                let t = phase(PhaseKind::Steady, t, now())?;
                while now() - t < p.burst {
                    let gap = now() + p.burst_gap;
                    self.burst(&mut client, &mut rng, &mut bursts, version)
                        .await?;
                    self.pause(gap - now()).await?;
                }
                Ok::<f64, Stopped>(t)
            }
            .await;
            enough.store(true, Ordering::Relaxed);
            let (next, stopped) = singles.await.map_err(|e| e.to_string())??;
            at = next;
            let t = phase(PhaseKind::Burst, busy?, stopped)?;
            self.fault_in_quiet(&mut client, cycle).await?;
            self.pause(t + p.quiet - now()).await?;
            let end = phase(PhaseKind::Quiet, t, now())?;
            ran = Some((ran.map_or(start, |(first, _)| first), end));
            self.checkpoint(&mut checks, &format!("cycle {cycle}"), cycle == 0)
                .await?;
            *cycles += 1;
            eprintln!("soak: cycle {cycle} done, {:.0} s", now() - begun);
            if self.fault == Some(Fault::StopEarly) && cycle == 1 {
                return Err("asked to (fault stop-early)".into());
            }
        }
        self.checkpoint(&mut checks, FINAL, true).await?;
        // The held address is unblocked at rest, and judged so, before the
        // table goes. Sent after the withdrawal of the whole table, which is
        // no phase of its own, it waited behind it at the router and was
        // judged at rest all the same: 8.6 s at a million routes (2026-12-21).
        self.request(&mut client, one(Set::Held, false)).await?;
        self.drained().await?;
        self.pause(p.settle).await?;
        for (set, count) in [(Set::Bulk, p.routes), (Set::Pool, p.pool)] {
            let gone = Change {
                announce: false,
                count,
                ..one(set, false)
            };
            self.batches(&mut client, gone).await?;
        }
        self.drained().await?;
        self.checkpoint(&mut checks, EMPTY, false).await
    }

    async fn steady(
        &self,
        client: &mut IronbgpClient,
        cycle: usize,
        start: f64,
    ) -> Result<(), Stopped> {
        self.fault_in_steady(cycle).await?;
        let mut run = Running {
            shared: self,
            client,
        };
        let p = &self.plan.params;
        let caught_up = steady_toggles(&mut run, start, p.steady, p.toggle).await?;
        eprintln!("soak: cycle {cycle}: the router caught up {caught_up:.1} s after the load");
        Ok(())
    }

    /// Withdraws a scattered part of the table and announces it again at
    /// once.
    async fn burst(
        &self,
        client: &mut IronbgpClient,
        rng: &mut Rng,
        n: &mut usize,
        version: u16,
    ) -> Result<(), Stopped> {
        let p = &self.plan.params;
        if p.burst_sizes.is_empty() {
            return Ok(());
        }
        let count = p.burst_sizes[*n % p.burst_sizes.len()].min(p.routes);
        *n += 1;
        let first = rng.below(p.routes);
        // Coprime to the table's size, so no address comes twice.
        let mut step = 1 + rng.below(p.routes);
        while gcd(step, p.routes) != 1 {
            step += 1;
        }
        for announce in [false, true] {
            let part = Change {
                set: Set::Bulk,
                announce,
                first,
                step,
                count,
                version,
            };
            self.batches(client, part).await?;
        }
        Ok(())
    }

    async fn fault_in_steady(&self, cycle: usize) -> Result<(), Stopped> {
        if cycle != 1 {
            return Ok(());
        }
        match self.fault {
            Some(Fault::LeakProbe) => self.router.leak().await,
            Some(Fault::SessionReset) => self.router.reset().await,
            Some(Fault::UnknownWarn) => {
                let mut client = self.client()?;
                let prefix = "0".repeat(16 << 20);
                match client.withdraw_originated_routes(vec![prefix]).await {
                    Err(_) => Ok(()),
                    Ok(_) => Err("a request of 16 MiB was accepted".into()),
                }
            }
            Some(Fault::LogLoss) => {
                let path = self.dir.join("logs/resume");
                std::fs::write(&path, "").map_err(|e| format!("{}: {e}", path.display()))
            }
            Some(Fault::StopCapture) => self.speaker_side("capture", "pkill -TERM tcpdump").await,
            Some(Fault::KillDaemon) => {
                self.speaker_side("speaker", "kill -KILL $(cat /tmp/ironbgpd.pid)")
                    .await
            }
            Some(Fault::StopSampler) => {
                // Beside the workload, which goes on as planned.
                let (pause, secs) = (
                    self.pause.clone(),
                    self.plan.limits.sample_gap + 2.0 * self.plan.params.sample,
                );
                pause.store(true, Ordering::Relaxed);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs_f64(secs)).await;
                    pause.store(false, Ordering::Relaxed);
                });
                Ok(())
            }
            _ => Ok(()),
        }
    }

    async fn speaker_side(&self, node: &str, script: &str) -> Result<(), String> {
        let container = self
            .router
            .container
            .replace("-router", &format!("-{node}"));
        crate::exec::docker_exec(&container, &["sh", "-c", script], Duration::from_secs(20))
            .await
            .map(|_| ())
    }

    async fn fault_in_quiet(
        &self,
        client: &mut IronbgpClient,
        cycle: usize,
    ) -> Result<(), Stopped> {
        match self.fault {
            Some(Fault::RemoveAtRouter) if cycle == 1 => self.router.refuse_one().await,
            Some(Fault::MemoryGrowth) => {
                let n = self.plan.params.routes.min(1 << 16);
                let routes = (0..n)
                    .map(|i| OriginateRouteParams {
                        prefix: format!("2001:db8:{:x}:{i:x}::/64", 0x1000 + cycle),
                        next_hop: String::new(),
                        origin: Origin::Incomplete,
                        communities: attrs(1).communities,
                        large_communities: Vec::new(),
                        extended_communities: Vec::new(),
                        local_pref: None,
                        med: None,
                        next_hop_requirement: NextHopRequirement::default(),
                    })
                    .collect::<Vec<_>>();
                for part in routes.chunks(self.plan.params.batch.max(1)) {
                    timed(async {
                        client
                            .originate_routes(part.to_vec())
                            .await
                            .map_err(|e| e.to_string())
                    })
                    .await?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

struct Checks {
    file: Writer,
    /// Tables kept because they differed.
    kept: u64,
}

fn one(set: Set, announce: bool) -> Change {
    Change {
        set,
        announce,
        first: 0,
        step: 1,
        count: 1,
        version: 1,
    }
}

async fn timed<T>(f: impl Future<Output = Result<T, String>>) -> Result<T, String> {
    tokio::time::timeout(RPC, f)
        .await
        .unwrap_or_else(|_| Err(format!("no answer within {} s", RPC.as_secs())))
}

/// Ends the replay hold, so that the session starts.
///
/// # Errors
///
/// When ironbgpd does not answer in time, or not as asked.
pub async fn complete_replay(client: &mut IronbgpClient) -> Result<(), String> {
    let give_up = now() + 30.0;
    loop {
        match timed(async { client.originated_routes().await.map_err(|e| e.to_string()) }).await {
            Ok(r) if !r.routes.is_empty() => return Err("routes before the first request".into()),
            Ok(r) => {
                let id = r.daemon_instance_id.ok_or("no daemon instance")?;
                return timed(async {
                    client
                        .complete_replay(&id)
                        .await
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                })
                .await;
            }
            Err(e) if now() > give_up => return Err(format!("ironbgpd's API: {e}")),
            Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
        }
    }
}

/// What the steady phase needs of the run, so that its order is tested
/// against a pretend router and clock.
trait Steady {
    fn now(&self) -> f64;
    async fn pause(&mut self, secs: f64) -> Result<(), Stopped>;
    /// Whether the router has applied the block that ended the load.
    async fn applied(&mut self) -> Result<bool, Stopped>;
    async fn toggle(&mut self, announce: bool) -> Result<(), Stopped>;
    /// Unblocks what was blocked while the load was being sent.
    async fn end_blocks_in_load(&mut self) -> Result<(), Stopped>;
}

struct Running<'a> {
    shared: &'a Shared,
    client: &'a mut IronbgpClient,
}

impl Steady for Running<'_> {
    fn now(&self) -> f64 {
        now()
    }

    async fn pause(&mut self, secs: f64) -> Result<(), Stopped> {
        self.shared.pause(secs).await
    }

    async fn applied(&mut self) -> Result<bool, Stopped> {
        self.shared.router.discards(TOGGLE).await
    }

    async fn toggle(&mut self, announce: bool) -> Result<(), Stopped> {
        self.shared
            .request(self.client, one(Set::Toggle, announce))
            .await
    }

    async fn end_blocks_in_load(&mut self) -> Result<(), Stopped> {
        for first in 0..self.shared.plan.params.in_load {
            let unblock = Change {
                first,
                ..one(Set::InLoad, false)
            };
            self.shared.request(self.client, unblock).await?;
        }
        Ok(())
    }
}

/// The steady phase from `start`: the toggled probe address, ending unblocked
/// and one toggle before the bursts, so that its last change is judged at rest.
/// Gives back how long after the load the router caught up.
///
/// The router is at rest only once it has worked through the load. FRR had
/// taken every octet of 2.9M routes and applied a block sent 5 s later only
/// after 2 to 4.5 s more, or never, as the unblock overtook it (2026-12-24). So
/// the toggles wait for the block that ended the load. At least one block is
/// then made at rest, and the phase lasts longer than planned if it must.
async fn steady_toggles(
    run: &mut impl Steady,
    start: f64,
    steady: f64,
    toggle: f64,
) -> Result<f64, Stopped> {
    while !run.applied().await? {
        if run.now() - start > CATCH_UP {
            return Err(format!(
                "the router had not applied the block of {TOGGLE} that ended the load after {CATCH_UP} s"
            ));
        }
        run.pause(0.1).await?;
    }
    let caught_up = run.now() - start;
    run.pause(toggle).await?;
    run.toggle(false).await?;
    // Sent before the block that ended the load, so applied by now: an unblock
    // cannot overtake them.
    run.end_blocks_in_load().await?;
    loop {
        for announce in [true, false] {
            run.pause(toggle).await?;
            run.toggle(announce).await?;
        }
        if run.now() - start + 3.0 * toggle >= steady {
            break;
        }
    }
    let left = start + steady - run.now();
    run.pause(left.max(toggle)).await?;
    Ok(caught_up)
}

/// Whether `c` goes by `OriginateRoute` or `WithdrawOriginatedRoute`, as a
/// controller sends one block or unblock. ironbgpd puts only those ahead of a
/// batch's backlog, whatever the batch's size (ADR-082): one route sent as a
/// batch waits behind the load, and its latency is not a single change's. With
/// `--urgent` the same changes go by the urgent calls instead (ADR-122).
fn by_single_call(c: Change) -> bool {
    c.count == 1 && c.set != Set::Bulk
}

/// Seconds into a load at which its route `sent`, from 0, may go at `rate`
/// routes a second; with a rate of 0, at once.
#[allow(clippy::cast_precision_loss)]
fn due(sent: usize, rate: f64) -> f64 {
    if rate > 0.0 { sent as f64 / rate } else { 0.0 }
}

/// The request of a load, of `requests`, that block `i` of `blocks` is sent
/// before: each in the middle of its own equal share of the load.
fn block_before(i: usize, blocks: usize, requests: usize) -> usize {
    (2 * i + 1) * requests / (2 * blocks)
}

fn gcd(a: usize, b: usize) -> usize {
    if b == 0 { a } else { gcd(b, a % b) }
}

fn shuffled(n: usize, rng: &mut Rng) -> Vec<usize> {
    let mut v: Vec<usize> = (0..n).collect();
    for i in (1..n).rev() {
        v.swap(i, rng.below(i + 1));
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only `ABORTED` is sent again: it alone means nothing was applied
    /// (ADR-096). The origination limit and a batch stopped part way are not.
    #[test]
    fn only_aborted_is_sent_again() {
        let sent = |s| Sent::from(ClientError::Rpc(s));
        assert!(matches!(
            sent(tonic::Status::aborted("busy")),
            Sent::Refused(m) if m == "busy"
        ));
        for s in [
            tonic::Status::resource_exhausted("limit"),
            tonic::Status::unavailable("stopped"),
            tonic::Status::failed_precondition("instance"),
        ] {
            assert!(matches!(sent(s), Sent::Failed(_)));
        }
    }

    /// ADR-082: "the urgent lane follows the method". The soak's first hour at
    /// 2.9M routes sent each single change as a batch of one, and judged how
    /// long it waited behind the load (2026-12-24).
    #[test]
    fn a_single_change_goes_by_the_single_call_and_bulk_work_by_the_batch() {
        for announce in [true, false] {
            for set in [Set::Pool, Set::Held, Set::Toggle, Set::InLoad] {
                assert!(by_single_call(one(set, announce)), "{set:?}");
            }
            // The last batch of a load may hold one route; the pool goes in
            // one batch at the end.
            assert!(!by_single_call(one(Set::Bulk, announce)));
            let pool = Change {
                count: 2,
                ..one(Set::Pool, announce)
            };
            assert!(!by_single_call(pool));
        }
    }

    /// A router that applies the load's last block at `applies`, on a clock
    /// that only pauses move.
    struct Pretend {
        clock: f64,
        applies: f64,
        /// Control: says it has applied the block from the start.
        gate_open: bool,
        toggles: Vec<(f64, bool)>,
        /// When the blocks made during the load were ended.
        ended: Vec<f64>,
    }

    impl Steady for Pretend {
        fn now(&self) -> f64 {
            self.clock
        }
        async fn pause(&mut self, secs: f64) -> Result<(), Stopped> {
            self.clock += secs.max(0.0);
            Ok(())
        }
        async fn applied(&mut self) -> Result<bool, Stopped> {
            Ok(self.gate_open || self.clock >= self.applies)
        }
        async fn toggle(&mut self, announce: bool) -> Result<(), Stopped> {
            self.toggles.push((self.clock, announce));
            Ok(())
        }
        async fn end_blocks_in_load(&mut self) -> Result<(), Stopped> {
            self.ended.push(self.clock);
            Ok(())
        }
    }

    /// One steady phase from t = 100, with toggles of 5 s.
    async fn pretend(
        steady: f64,
        applies: f64,
        gate_open: bool,
    ) -> (Pretend, Result<f64, Stopped>) {
        let mut run = Pretend {
            clock: 100.0,
            applies: 100.0 + applies,
            gate_open,
            toggles: vec![],
            ended: vec![],
        };
        let r = steady_toggles(&mut run, 100.0, steady, 5.0).await;
        (run, r)
    }

    /// Every way the phase's toggles are not what the judge is told they are.
    fn wrong(run: &Pretend, steady: f64) -> Vec<&'static str> {
        let mut bad = vec![];
        if run.toggles.iter().any(|(t, _)| *t < run.applies) {
            bad.push("a change before the router had caught up");
        }
        if !matches!(run.ended[..], [t] if t >= run.applies) {
            bad.push("the load's blocks not ended once, after the router caught up");
        }
        if !run.toggles.iter().any(|(_, announce)| *announce) {
            bad.push("no block at rest");
        }
        // It starts and ends unblocked, in turn, each for a whole toggle.
        let turns = run.toggles.iter().enumerate();
        if turns
            .clone()
            .any(|(i, (_, announce))| *announce != (i % 2 == 1))
            || run.toggles.len().is_multiple_of(2)
        {
            bad.push("not in turn");
        }
        let times: Vec<f64> = run
            .toggles
            .iter()
            .map(|(t, _)| *t)
            .chain([run.clock])
            .collect();
        if times.windows(2).any(|w| w[1] - w[0] < 5.0 - 1e-6) {
            bad.push("a change cut short");
        }
        if run.clock < 100.0 + steady - 1e-6 {
            bad.push("a phase cut short");
        }
        bad
    }

    /// The toggles wait for the router, and one block at least is made at
    /// rest however short the phase or late the router.
    #[tokio::test]
    async fn changes_at_rest_wait_for_the_router_and_there_is_always_a_block() {
        for steady in [20.0, 45.0, 180.0] {
            for applies in [0.0, 0.3, 9.6, 25.0, 59.0] {
                let (run, r) = pretend(steady, applies, false).await;
                let caught_up = r.unwrap();
                assert!((applies..applies + 0.2).contains(&caught_up), "{caught_up}");
                assert_eq!(
                    wrong(&run, steady),
                    Vec::<&str>::new(),
                    "{steady} {applies}"
                );
            }
        }
    }

    /// Negative control: without the wait, the check above fails.
    #[tokio::test]
    async fn the_check_fails_when_the_wait_is_skipped() {
        let (run, _) = pretend(45.0, 9.6, true).await;
        assert_eq!(
            wrong(&run, 45.0),
            [
                "a change before the router had caught up",
                "the load's blocks not ended once, after the router caught up"
            ]
        );
    }

    #[tokio::test]
    async fn a_router_that_never_catches_up_stops_the_run() {
        let (run, r) = pretend(45.0, f64::INFINITY, false).await;
        let why = r.unwrap_err();
        assert!(why.contains("had not applied the block"), "{why}");
        assert!(run.toggles.is_empty());
        assert!((160.0..161.0).contains(&run.clock), "{}", run.clock);
    }

    /// At 50,000 routes a second the 25th request of 2,000 goes a second after
    /// the first; without a rate none waits.
    #[test]
    fn a_load_is_sent_no_faster_than_its_rate() {
        assert!(due(0, 50_000.0).abs() < 1e-9);
        assert!((due(25 * 2000, 50_000.0) - 1.0).abs() < 1e-9);
        assert!(due(4_000_000, 0.0).abs() < 1e-9);
    }

    /// Each block has an equal share of the load around it: none is sent
    /// before the load begins, unless the load has too few requests for that.
    #[test]
    fn blocks_are_spread_evenly_over_a_load() {
        let at = |blocks, requests| -> Vec<usize> {
            (0..blocks)
                .map(|i| block_before(i, blocks, requests))
                .collect()
        };
        assert_eq!(at(8, 80), [5, 15, 25, 35, 45, 55, 65, 75]);
        assert_eq!(at(8, 1450)[0], 90);
        // Fewer requests than blocks: still every one, within the load.
        for requests in 1..20 {
            let v = at(8, requests);
            assert!(v.is_sorted() && v[7] < requests, "{requests}: {v:?}");
        }
    }

    #[test]
    fn a_shuffle_is_a_permutation_and_repeats_with_its_seed() {
        let of = |seed| shuffled(1000, &mut Rng::new(seed));
        let mut v = of(7);
        assert_eq!(v, of(7));
        assert_ne!(v, of(8));
        v.sort_unstable();
        assert!(v.into_iter().eq(0..1000));
    }

    #[test]
    fn a_coprime_step_visits_no_address_twice() {
        assert_eq!((gcd(12, 18), gcd(7, 20), gcd(1, 1)), (6, 1, 1));
        let ask = Ask {
            seq: 0,
            t: 0.0,
            set: Set::Bulk,
            announce: true,
            first: 13,
            step: 7,
            count: 20,
            version: 1,
        };
        let mut v: Vec<usize> = members(&ask, 20).collect();
        v.sort_unstable();
        assert!(v.into_iter().eq(0..20));
    }
}
