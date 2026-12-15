//! The scenarios: what the controller asks for, and what the lab does to the
//! session or the daemon meanwhile. Every scenario drives both address
//! families, interleaved, except `v4-only` and `v6-only`, which leave one
//! family empty on purpose.
//!
//! Prefixes come from documentation and benchmarking ranges: IPv4
//! 198.18.0.0/16 (RFC 2544) for the small scenarios, 100.64.0.0/10
//! (RFC 6598) for the large ones; IPv6 2001:db8::/32 (RFC 3849).

use std::time::Duration;

use clap::ValueEnum;
use serde::Serialize;

use super::driver::{Cut, Driver, Mutant, Req};
use super::model::{Attrs, Family, Net, Origin, What, community};
use super::run::Opts;
use crate::exec::{docker_exec, now, run};
use crate::lab::Lab;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Scenario {
    /// Low pressure: single slow changes, attribute changes, re-announcing
    /// an unchanged route, withdrawing an absent one, routes the router
    /// refuses.
    Low,
    /// Load: a bulk table (--routes), bursts of churn, then a short soak.
    Load,
    /// Rapid flips of single prefixes, within and across the MRAI window.
    Flips,
    /// Covering and overlapping prefixes changed independently.
    Overlap,
    /// Changes that land on batch boundaries (the daemon's and the driver's).
    BatchBoundary,
    /// The controller disconnects mid-batch, reconnects and sends again.
    Reconnect,
    /// The router resets the session under churn.
    Flap,
    /// ironbgpd stopped (SIGTERM, then SIGKILL) and restarted; the
    /// controller replays.
    Restart,
    /// Routes the router's import policy refuses.
    Refusal,
    /// The export policy toward the router turns to reject mid-run.
    PolicyReject,
    /// Reject mid-run, changes while rejected, then accept again.
    PolicyAccept,
    /// Low pressure with IPv6 empty.
    V4Only,
    /// Low pressure with IPv4 empty.
    V6Only,
    /// The link to the router cut for a sixth of the hold time, with
    /// changes made meanwhile: the session must survive and the changes
    /// arrive once the link is back. FRR only.
    PartitionShort,
    /// The link cut for longer than the hold time, with changes made
    /// meanwhile: both ends' hold timers expire, and a new session must
    /// bring the router to the controller's table. FRR only.
    PartitionLong,
    /// The router's BGP process restarts under churn (FRR: bgpd killed and
    /// started again by watchfrr; XRd: `process restart bgp`).
    RouterRestart,
    /// The controller restarts: its connection is dropped, and the new one
    /// reads what the daemon originates and sends its whole table again,
    /// every route the same as before, and withdraws what it no longer
    /// wants, all already withdrawn.
    ControllerRestart,
    /// The same originate, and the same withdraw, sent more than once, in
    /// one call and in several.
    Duplicates,
    /// The controller's call cut between two batches, and after the daemon
    /// has applied a whole batch but before the answer is read; the batch
    /// is then sent again. (`reconnect` cuts mid-batch.)
    Cuts,
}

impl Scenario {
    #[must_use]
    pub fn name(self) -> String {
        self.to_possible_value()
            .map(|v| v.get_name().to_owned())
            .unwrap_or_default()
    }

    /// Whether the scenario sends routes into the refused ranges in both
    /// families, so that the refusal verdict is declared.
    #[must_use]
    pub fn refusal(self) -> bool {
        matches!(self, Scenario::Low | Scenario::Refusal)
    }

    /// Whether the scenario cuts the link, so that `judge.partition` is
    /// declared.
    #[must_use]
    pub fn partition(self) -> bool {
        matches!(self, Scenario::PartitionShort | Scenario::PartitionLong)
    }

    /// Whether the scenario can run against `router`: the partitions cut
    /// the link with netem in FRR's container and read FRR's hold time.
    #[must_use]
    pub fn runs_on(self, router: super::router::Kind) -> bool {
        !self.partition() || router == super::router::Kind::Frr
    }

    /// The scenarios `--scenario all` runs, in order.
    pub const ALL: [Scenario; 19] = [
        Scenario::Low,
        Scenario::V4Only,
        Scenario::V6Only,
        Scenario::Refusal,
        Scenario::Overlap,
        Scenario::Flips,
        Scenario::BatchBoundary,
        Scenario::Reconnect,
        Scenario::PolicyReject,
        Scenario::PolicyAccept,
        Scenario::Flap,
        Scenario::Restart,
        Scenario::Duplicates,
        Scenario::Cuts,
        Scenario::ControllerRestart,
        Scenario::RouterRestart,
        Scenario::PartitionShort,
        Scenario::PartitionLong,
        Scenario::Load,
    ];

    /// Drives the scenario.
    ///
    /// # Errors
    ///
    /// When a request or a lab action fails.
    pub async fn run(self, ctx: &mut Ctx<'_>) -> Result<(), String> {
        let both = [Family::Ipv4, Family::Ipv6];
        match self {
            Scenario::Low => low(ctx, &both, true).await,
            Scenario::V4Only => low(ctx, &[Family::Ipv4], false).await,
            Scenario::V6Only => low(ctx, &[Family::Ipv6], false).await,
            Scenario::Load => load(ctx).await,
            Scenario::Flips => flips(ctx).await,
            Scenario::Overlap => overlap(ctx).await,
            Scenario::BatchBoundary => batch_boundary(ctx).await,
            Scenario::Reconnect => reconnect(ctx).await,
            Scenario::Flap => flap(ctx).await,
            Scenario::Restart => restart(ctx).await,
            Scenario::Refusal => refusal(ctx).await,
            Scenario::PolicyReject => policy(ctx, false).await,
            Scenario::PolicyAccept => policy(ctx, true).await,
            Scenario::PartitionShort => partition(ctx, false).await,
            Scenario::PartitionLong => partition(ctx, true).await,
            Scenario::RouterRestart => router_restart(ctx).await,
            Scenario::ControllerRestart => controller_restart(ctx).await,
            Scenario::Duplicates => duplicates(ctx).await,
            Scenario::Cuts => cuts(ctx).await,
        }
    }
}

/// What a scenario works with.
pub struct Ctx<'a> {
    pub driver: Driver,
    pub lab: &'a Lab,
    pub router: &'a super::router::Router,
    pub opts: &'a Opts,
    /// BGP sessions the run will have had: 1, plus each reset.
    pub sessions: usize,
    /// Times ironbgpd will have started: 1, plus each restart.
    pub starts: usize,
}

impl Ctx<'_> {
    async fn step(&mut self, phase: &str, reqs: Vec<Req>) -> Result<(), String> {
        self.driver.apply(phase, reqs).await
    }

    async fn gap(&self) {
        tokio::time::sleep(Duration::from_secs_f64(self.opts.gap)).await;
    }

    /// Waits until the router reports the session Established in both
    /// families again.
    async fn wait_session(&self, timeout: f64) -> Result<(), String> {
        let deadline = now() + timeout;
        loop {
            if self.router.established().await {
                return Ok(());
            }
            if now() > deadline {
                return Err(format!("session not Established again within {timeout} s"));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// The router resets the session (`clear bgp`, a hard reset with a
    /// Cease NOTIFICATION).
    async fn flap_session(&mut self, phase: &str) -> Result<(), String> {
        self.driver
            .note(phase, "router: clear bgp 198.51.100.2 (hard reset)")?;
        self.router.clear().await?;
        self.sessions += 1;
        Ok(())
    }

    async fn speaker_starts(&self) -> Result<usize, String> {
        let o = run(
            "docker",
            &["logs", &self.lab.container("speaker")],
            Duration::from_secs(60),
        )
        .await?;
        Ok(o.stdout
            .lines()
            .filter(|l| l.contains("judge: ironbgpd start"))
            .count())
    }

    /// Stops ironbgpd with `signal`; the entrypoint starts it again. Waits
    /// for the new process's API, then replays every wanted route.
    async fn restart_daemon(&mut self, phase: &str, signal: &str) -> Result<(), String> {
        let before = self.speaker_starts().await?;
        self.driver
            .note(phase, &format!("ironbgpd stopped with SIG{signal}"))?;
        docker_exec(
            &self.lab.container("speaker"),
            // The image has no procps; the entrypoint writes the pid.
            &[
                "sh",
                "-c",
                &format!("kill -{signal} \"$(cat /tmp/ironbgpd.pid)\""),
            ],
            Duration::from_secs(30),
        )
        .await?;
        let deadline = now() + 60.0;
        while self.speaker_starts().await? <= before {
            if now() > deadline {
                return Err("ironbgpd did not start again within 60 s".into());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        self.starts += 1;
        self.sessions += 1;
        self.driver.reconnect()?;
        self.driver.wait_api_empty(60.0).await?;
        self.driver
            .note(phase, "ironbgpd answering again; replaying")?;
        self.driver.replay(&format!("{phase}-replay")).await
    }
}

/// `tc` on the session's link, in the speaker's namespace and in the
/// router's (from the capture sidecar, which shares it). The qdisc drops
/// every packet leaving either end, before the capture's tap on the
/// router's side, so the capture sees only what crossed.
async fn link_qdisc(lab: &Lab, add: bool) -> Result<(), String> {
    let verb = if add { "add" } else { "del" };
    for node in ["speaker", "capture"] {
        docker_exec(
            &lab.container(node),
            &[
                "tc", "qdisc", verb, "dev", "eth1", "root", "netem", "loss", "100%",
            ],
            Duration::from_secs(30),
        )
        .await
        .map_err(|e| format!("tc qdisc {verb} in {node}: {e}"))?;
    }
    Ok(())
}

impl Ctx<'_> {
    /// Cuts the link between the speaker and the router, then records the
    /// cut (`What::Link`), so that nothing is recorded as cut that was not.
    /// The `partition-noop` control records it and leaves the link up.
    async fn cut_link(&mut self, phase: &str) -> Result<(), String> {
        if self.router.kind != super::router::Kind::Frr {
            return Err("the partition scenarios cut a veth link: FRR only".into());
        }
        if matches!(self.opts.mutant, Some(Mutant::PartitionNoop(_))) {
            self.driver
                .note(phase, "lab mutant: the cut is recorded, the link left up")?;
        } else {
            link_qdisc(self.lab, true).await?;
        }
        self.driver.mark(phase, What::Link { up: false })
    }

    /// Records the restore, then restores the link.
    async fn restore_link(&mut self, phase: &str) -> Result<(), String> {
        self.driver.mark(phase, What::Link { up: true })?;
        if !matches!(self.opts.mutant, Some(Mutant::PartitionNoop(_))) {
            link_qdisc(self.lab, false).await?;
        }
        Ok(())
    }

    /// The hold time the session negotiated, from the router.
    async fn hold_time(&self) -> Result<f64, String> {
        let out = docker_exec(
            &self.router.container,
            &[
                "vtysh",
                "-c",
                &format!("show bgp neighbors {} json", super::model::SPEAKER_V4),
            ],
            Duration::from_secs(30),
        )
        .await?
        .stdout;
        parse_hold_ms(&out).map(|ms| ms / 1000.0)
    }
}

/// `bgpTimerHoldTimeMsecs` of the one neighbour in FRR's `show bgp
/// neighbors <peer> json`: the hold time in use on the session.
fn parse_hold_ms(json: &str) -> Result<f64, String> {
    let v: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("show bgp neighbors: {e}"))?;
    v.as_object()
        .and_then(|o| o.values().next())
        .and_then(|n| n.get("bgpTimerHoldTimeMsecs"))
        .and_then(serde_json::Value::as_f64)
        .filter(|ms| *ms > 0.0)
        .ok_or_else(|| format!("no hold time in show bgp neighbors: {json}"))
}

/// A deterministic generator (xorshift64*), so a seed repeats a run.
pub struct Rng(u64);

impl Rng {
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Rng(seed.max(1))
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    pub fn below(&mut self, n: usize) -> usize {
        #[allow(clippy::cast_possible_truncation)]
        let r = (self.next_u64() % n.max(1) as u64) as usize;
        r
    }
}

/// A varied but deterministic set of attributes for route `i`, version `v`.
#[must_use]
pub fn attrs(i: usize, v: u16) -> Attrs {
    #[allow(clippy::cast_possible_truncation)]
    let k = (i % 50) as u16;
    let mut communities = vec![community(64496, 100 + k), community(64496, 1000 + v)];
    if i.is_multiple_of(3) {
        communities.push(community(64496, 666));
    }
    #[allow(clippy::cast_possible_truncation)]
    let ii = (i % 1000) as u32;
    Attrs {
        origin: if i % 5 == 4 {
            Origin::Incomplete
        } else {
            Origin::Igp
        },
        communities,
        large: if i.is_multiple_of(2) {
            vec![[64496, u32::from(v), ii]]
        } else {
            Vec::new()
        },
        med: i.is_multiple_of(4).then_some(ii),
        local_pref: (i % 4 == 1).then_some(200),
    }
}

fn net(s: &str) -> Net {
    Net::parse(s).expect("a valid range")
}

/// Small-scenario prefix `i` of `f`: IPv4 /32s from 198.18.0.0/17, IPv6
/// /64s from 2001:db8:1000::/36.
fn small(f: Family, i: usize) -> Net {
    match f {
        Family::Ipv4 => net("198.18.0.0/17").nth(32, i as u128),
        Family::Ipv6 => net("2001:db8:1000::/36").nth(64, i as u128),
    }
}

/// Refused prefix `i` (inside the router's refusal ranges).
fn refused_prefix(f: Family, i: usize) -> Net {
    match f {
        Family::Ipv4 => net("198.18.255.0/24").nth(32, i as u128),
        Family::Ipv6 => net("2001:db8:ff00::/40").nth(48, i as u128),
    }
}

/// Load prefix `i`: IPv4 /32s from 100.64.0.0/10 (4M), IPv6 /64s from
/// 2001:db8:4000::/34.
fn large(f: Family, i: usize) -> Net {
    match f {
        Family::Ipv4 => net("100.64.0.0/10").nth(32, i as u128),
        Family::Ipv6 => net("2001:db8:4000::/34").nth(64, i as u128),
    }
}

fn sizes(ctx: &Ctx<'_>, cap: usize) -> (usize, usize) {
    sizes_for(ctx.opts.routes, ctx.opts.routes_v6, cap)
}

fn sizes_for(routes: usize, routes_v6: Option<usize>, cap: usize) -> (usize, usize) {
    let n4 = routes.min(cap).max(1);
    let n6 = routes_v6.unwrap_or((n4 / 4).max(1)).min(cap).max(1);
    (n4, n6)
}

/// Load prefixes per family: `large` numbers /32s in 100.64.0.0/10 and
/// /64s in 2001:db8:4000::/34.
const POOL: [(Family, usize); 2] = [(Family::Ipv4, 1 << 22), (Family::Ipv6, 1 << 30)];

/// Load prefixes the `load` scenario uses for a table of `n`: the table and
/// the new prefixes of its three bursts (`load`: `n + k * b + j` for burst
/// `k` < 3 and `j` < `b`).
fn load_needs(n: usize) -> usize {
    n + 3 * (n / 50).clamp(1, n)
}

/// Rejects, before anything is deployed, sizes a scenario's prefix pool
/// cannot hold.
///
/// # Errors
///
/// Which family's pool is too small, and the largest table it holds.
pub fn check_sizes(
    scenario: Scenario,
    routes: usize,
    routes_v6: Option<usize>,
) -> Result<(), String> {
    if scenario != Scenario::Load {
        return Ok(());
    }
    let (n4, n6) = sizes_for(routes, routes_v6, usize::MAX);
    for ((f, pool), n) in POOL.into_iter().zip([n4, n6]) {
        if load_needs(n) > pool {
            // load_needs grows with n: the largest n that fits, by bisection.
            let (mut lo, mut hi) = (0, pool);
            while lo < hi {
                let mid = lo + (hi - lo).div_ceil(2);
                if load_needs(mid) <= pool {
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            let max = lo;
            return Err(format!(
                "load: {n} {} routes and their bursts need {} prefixes; the pool holds {pool}, \
                 so at most {max} routes",
                f.name(),
                load_needs(n)
            ));
        }
    }
    Ok(())
}

/// Bulk announcement of `n4` and `n6` load prefixes, alternating families
/// a batch at a time.
async fn bulk(ctx: &mut Ctx<'_>, n4: usize, n6: usize) -> Result<(), String> {
    let b = ctx.opts.batch.max(1);
    let (mut i4, mut i6) = (0, 0);
    while i4 < n4 || i6 < n6 {
        if i4 < n4 {
            let end = (i4 + b).min(n4);
            let reqs = (i4..end)
                .map(|i| Req::Announce(large(Family::Ipv4, i), attrs(i, 0)))
                .collect();
            ctx.step("bulk", reqs).await?;
            i4 = end;
        }
        if i6 < n6 {
            let end = (i6 + b).min(n6);
            let reqs = (i6..end)
                .map(|i| Req::Announce(large(Family::Ipv6, i), attrs(i, 0)))
                .collect();
            ctx.step("bulk", reqs).await?;
            i6 = end;
        }
    }
    Ok(())
}

async fn low(ctx: &mut Ctx<'_>, fams: &[Family], with_refused: bool) -> Result<(), String> {
    // Mixed lengths: /32 and /24-ish in IPv4, /64 and /48 in IPv6.
    let p = |f: Family, i: usize| match (f, i) {
        (Family::Ipv4, 3) => net("198.18.1.0/24"),
        (Family::Ipv4, 4) => net("198.18.2.0/28"),
        (Family::Ipv6, 3) => net("2001:db8:1100::/48"),
        (Family::Ipv6, 4) => net("2001:db8:1200::/56"),
        (f, i) => small(f, i),
    };
    let mut steps: Vec<(&str, Family, Req)> = Vec::new();
    for i in 0..6 {
        for f in fams {
            steps.push(("announce", *f, Req::Announce(p(*f, i), attrs(i, 0))));
        }
    }
    for i in [0, 2, 4] {
        for f in fams {
            steps.push(("change", *f, Req::Announce(p(*f, i), attrs(i, 1))));
        }
    }
    for f in fams {
        // The same route again: nothing for the router to learn.
        steps.push(("same-again", *f, Req::Announce(p(*f, 1), attrs(1, 0))));
    }
    for i in [3, 5] {
        for f in fams {
            steps.push(("withdraw", *f, Req::Withdraw(p(*f, i))));
        }
    }
    for f in fams {
        // Never announced: nothing for the router to learn.
        steps.push(("withdraw-absent", *f, Req::Withdraw(small(*f, 200))));
        steps.push(("re-announce", *f, Req::Announce(p(*f, 3), attrs(3, 2))));
    }
    if with_refused {
        for f in fams {
            steps.push((
                "refused",
                *f,
                Req::Announce(refused_prefix(*f, 0), attrs(0, 0)),
            ));
            steps.push((
                "refused",
                *f,
                Req::Announce(refused_prefix(*f, 1), attrs(1, 0)),
            ));
        }
        for f in fams {
            steps.push((
                "refused-change",
                *f,
                Req::Announce(refused_prefix(*f, 0), attrs(0, 3)),
            ));
            steps.push(("refused-withdraw", *f, Req::Withdraw(refused_prefix(*f, 1))));
        }
    }
    for (phase, _, req) in steps {
        ctx.step(phase, vec![req]).await?;
        ctx.gap().await;
    }
    Ok(())
}

async fn refusal(ctx: &mut Ctx<'_>) -> Result<(), String> {
    for f in Family::ALL {
        let mut reqs: Vec<Req> = (0..3)
            .map(|i| Req::Announce(small(f, i), attrs(i, 0)))
            .collect();
        reqs.extend((0..3).map(|i| Req::Announce(refused_prefix(f, i), attrs(i, 0))));
        ctx.step("announce", reqs).await?;
    }
    ctx.gap().await;
    for f in Family::ALL {
        ctx.step(
            "change",
            vec![
                Req::Announce(refused_prefix(f, 0), attrs(0, 1)),
                Req::Announce(small(f, 0), attrs(0, 1)),
            ],
        )
        .await?;
    }
    ctx.gap().await;
    for f in Family::ALL {
        ctx.step(
            "withdraw",
            vec![
                Req::Withdraw(refused_prefix(f, 1)),
                Req::Withdraw(small(f, 1)),
            ],
        )
        .await?;
    }
    Ok(())
}

async fn load(ctx: &mut Ctx<'_>) -> Result<(), String> {
    let (n4, n6) = sizes(ctx, usize::MAX);
    bulk(ctx, n4, n6).await?;
    let mut rng = Rng::new(ctx.opts.seed);
    // Bursts of churn: a third withdrawn, a third changed, a third new.
    for k in 0..3u16 {
        for (f, n) in [(Family::Ipv4, n4), (Family::Ipv6, n6)] {
            let b = (n / 50).clamp(1, n);
            let mut picked = std::collections::BTreeSet::new();
            while picked.len() < b.min(n) {
                picked.insert(rng.below(n));
            }
            let mut reqs = Vec::new();
            for (j, i) in picked.into_iter().enumerate() {
                reqs.push(match j % 3 {
                    0 => Req::Withdraw(large(f, i)),
                    1 => Req::Announce(large(f, i), attrs(i, k + 1)),
                    _ => {
                        let new = n + usize::from(k) * b + j;
                        Req::Announce(large(f, new), attrs(new, 0))
                    }
                });
            }
            ctx.step(&format!("burst-{k}"), reqs).await?;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    soak(ctx, &mut rng, n4, n6, ctx.opts.soak, "soak").await
}

/// Single changes at `soak_rate` per second for `secs`, alternating
/// families, over the load prefixes `0..n`.
async fn soak(
    ctx: &mut Ctx<'_>,
    rng: &mut Rng,
    n4: usize,
    n6: usize,
    secs: f64,
    phase: &str,
) -> Result<(), String> {
    let end = now() + secs;
    let period = 1.0 / ctx.opts.soak_rate.max(0.1);
    let mut tick: u64 = 0;
    while now() < end {
        let (f, n) = if tick.is_multiple_of(2) {
            (Family::Ipv4, n4)
        } else {
            (Family::Ipv6, n6)
        };
        let i = rng.below(n);
        #[allow(clippy::cast_possible_truncation)]
        let v = (100 + tick % 1000) as u16;
        let req = match rng.below(3) {
            0 => Req::Withdraw(large(f, i)),
            _ => Req::Announce(large(f, i), attrs(i, v)),
        };
        ctx.step(phase, vec![req]).await?;
        tick += 1;
        tokio::time::sleep(Duration::from_secs_f64(period)).await;
    }
    Ok(())
}

async fn flips(ctx: &mut Ctx<'_>) -> Result<(), String> {
    let mut rng = Rng::new(ctx.opts.seed);
    // Fast flips: seven changes per prefix, 0, 1, 10 and 100 ms apart,
    // ending in a random state.
    for (j, gap) in [0.0, 0.001, 0.01, 0.1].into_iter().enumerate() {
        for k in 0..7u16 {
            for f in Family::ALL {
                let p = small(f, 1000 + j);
                let last = k == 6;
                let announce = if last { rng.below(2) == 0 } else { k % 2 == 0 };
                let req = if announce {
                    Req::Announce(p, attrs(j, k))
                } else {
                    Req::Withdraw(p)
                };
                ctx.step(&format!("flip-{j}"), vec![req]).await?;
            }
            if gap > 0.0 {
                tokio::time::sleep(Duration::from_secs_f64(gap)).await;
            }
        }
    }
    // A slow flip across the MRAI window (RFC 4271 §9.2.1.1; #512):
    // changes 5, 7, 8 and 11 s apart.
    let start = now();
    for (k, at) in [0.0, 5.0, 12.0, 20.0, 31.0].into_iter().enumerate() {
        let wait = start + at - now();
        if wait > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(wait)).await;
        }
        for f in Family::ALL {
            let p = small(f, 1100);
            #[allow(clippy::cast_possible_truncation)]
            let req = if k == 2 {
                Req::Withdraw(p)
            } else {
                Req::Announce(p, attrs(1100, k as u16))
            };
            ctx.step("slow-flip", vec![req]).await?;
        }
    }
    Ok(())
}

async fn overlap(ctx: &mut Ctx<'_>) -> Result<(), String> {
    let sets = |f: Family| -> [Net; 6] {
        match f {
            Family::Ipv4 => [
                "198.18.0.0/16",
                "198.18.1.0/24",
                "198.18.1.0/25",
                "198.18.1.0/32",
                "198.18.1.128/25",
                "198.18.1.1/32",
            ]
            .map(net),
            Family::Ipv6 => [
                "2001:db8:1000::/36",
                "2001:db8:1001::/48",
                "2001:db8:1001::/49",
                "2001:db8:1001::/128",
                "2001:db8:1001:8000::/49",
                "2001:db8:1001::1/128",
            ]
            .map(net),
        }
    };
    for f in Family::ALL {
        let reqs = sets(f)
            .iter()
            .enumerate()
            .map(|(i, p)| Req::Announce(*p, attrs(i, 0)))
            .collect();
        ctx.step("announce", reqs).await?;
    }
    ctx.gap().await;
    for f in Family::ALL {
        ctx.step("withdraw-covering", vec![Req::Withdraw(sets(f)[0])])
            .await?;
    }
    ctx.gap().await;
    for f in Family::ALL {
        ctx.step(
            "change-one-length",
            vec![Req::Announce(sets(f)[1], attrs(1, 1))],
        )
        .await?;
    }
    ctx.gap().await;
    for f in Family::ALL {
        let s = sets(f);
        ctx.step(
            "swap",
            vec![Req::Withdraw(s[2]), Req::Announce(s[0], attrs(0, 2))],
        )
        .await?;
    }
    ctx.gap().await;
    for f in Family::ALL {
        let s = sets(f);
        ctx.step(
            "same-address",
            vec![Req::Withdraw(s[3]), Req::Withdraw(s[5])],
        )
        .await?;
        ctx.step("same-address", vec![Req::Announce(s[3], attrs(3, 3))])
            .await?;
    }
    Ok(())
}

/// ironbgpd applies a batch in runs of 16 entries
/// (`crates/ironbgpd/src/daemon/outbound_queue.rs`, TIME_CHECK) and, with
/// its route store on, journals 16,384 at a time (`grpc_batch.rs`,
/// WRITE_CHUNK). One RPC each per family crosses both; the next RPC, sent
/// at once, changes the prefixes on either side of each boundary.
async fn batch_boundary(ctx: &mut Ctx<'_>) -> Result<(), String> {
    let saved = ctx.driver.batch;
    ctx.driver.batch = usize::MAX;
    let sizes = [(Family::Ipv4, 16_384 + 17), (Family::Ipv6, 4096 + 17)];
    for (f, n) in sizes {
        let reqs = (0..n)
            .map(|i| Req::Announce(large(f, i), attrs(i, 0)))
            .collect();
        ctx.step("batch", reqs).await?;
    }
    for (f, n) in sizes {
        let edges: Vec<usize> = [15, 16, 17, 31, 32, 33, 4095, 4096, 16_383, 16_384, n - 1]
            .into_iter()
            .filter(|i| *i < n)
            .collect();
        let mut reqs: Vec<Req> = edges
            .iter()
            .map(|i| Req::Announce(large(f, *i), attrs(*i, 1)))
            .collect();
        reqs.extend(
            [14usize, 47, 4094]
                .into_iter()
                .map(|i| Req::Withdraw(large(f, i))),
        );
        ctx.step("edges", reqs).await?;
    }
    // A prefix changed in the last entry of one RPC and the first of the
    // next, with the driver's own batch size.
    ctx.driver.batch = 16;
    for f in Family::ALL {
        let reqs = (100..132)
            .map(|i| Req::Announce(large(f, i), attrs(i, 2)))
            .collect();
        ctx.step("driver-batches", reqs).await?;
        ctx.step(
            "driver-batches",
            vec![
                Req::Announce(large(f, 115), attrs(115, 3)),
                Req::Withdraw(large(f, 116)),
            ],
        )
        .await?;
    }
    ctx.driver.batch = saved;
    Ok(())
}

/// The scenario is about a batch cut off mid-way: one the daemon had
/// applied none of, or all of, when the controller let go tested less than
/// it claims, so the run fails (`harness.driver`).
fn cut_mid_batch(phase: &str, cut: Cut, announce: bool) -> Result<(), String> {
    if cut.partial(announce) {
        Ok(())
    } else {
        Err(format!(
            "reconnect: the {phase} batch was not cut mid-way ({cut:?}); \
             try a larger --routes"
        ))
    }
}

async fn reconnect(ctx: &mut Ctx<'_>) -> Result<(), String> {
    let (n4, n6) = sizes(ctx, 20_000);
    let mut reqs: Vec<Req> = (0..n4)
        .map(|i| Req::Announce(large(Family::Ipv4, i), attrs(i, 0)))
        .collect();
    reqs.extend((0..n6).map(|i| Req::Announce(large(Family::Ipv6, i), attrs(i, 0))));
    let cut = ctx.driver.apply_disconnecting("announce", reqs).await?;
    cut_mid_batch("announce", cut, true)?;
    // The whole table: a smaller withdraw batch finishes before the
    // watcher's listing can see it move.
    let mut wd: Vec<Req> = (0..n4)
        .map(|i| Req::Withdraw(large(Family::Ipv4, i)))
        .collect();
    wd.extend((0..n6).map(|i| Req::Withdraw(large(Family::Ipv6, i))));
    let cut = ctx.driver.apply_disconnecting("withdraw", wd).await?;
    cut_mid_batch("withdraw", cut, false)?;
    for k in 0..3u16 {
        for f in Family::ALL {
            ctx.step(
                "after",
                vec![Req::Announce(
                    large(f, 1 + 3 * usize::from(k)),
                    attrs(1, k + 1),
                )],
            )
            .await?;
        }
        ctx.gap().await;
    }
    Ok(())
}

async fn flap(ctx: &mut Ctx<'_>) -> Result<(), String> {
    let (n4, n6) = sizes(ctx, 5000);
    bulk(ctx, n4, n6).await?;
    // One withdrawal per family, each alone, more than the withdrawal limit
    // before the reset: the reset would hide one lost on the wire from every
    // end state, so only the latency verdict can catch it (the
    // drop-withdrawals control loses exactly these two). The pause first
    // lets the table go out, so each is an UPDATE of its own.
    tokio::time::sleep(Duration::from_secs(2)).await;
    for (f, n) in [(Family::Ipv4, n4), (Family::Ipv6, n6)] {
        ctx.step("withdraw-before-flap", vec![Req::Withdraw(large(f, n - 1))])
            .await?;
    }
    tokio::time::sleep(Duration::from_secs_f64(ctx.opts.withdraw_limit + 3.0)).await;
    let mut rng = Rng::new(ctx.opts.seed);
    soak(ctx, &mut rng, n4, n6, 3.0, "before-flap").await?;
    ctx.flap_session("flap").await?;
    soak(ctx, &mut rng, n4, n6, 5.0, "during-flap").await?;
    ctx.wait_session(120.0).await?;
    soak(ctx, &mut rng, n4, n6, 5.0, "after-flap").await
}

async fn restart(ctx: &mut Ctx<'_>) -> Result<(), String> {
    let (n4, n6) = sizes(ctx, 5000);
    bulk(ctx, n4, n6).await?;
    let mut rng = Rng::new(ctx.opts.seed);
    soak(ctx, &mut rng, n4, n6, 3.0, "before-restart").await?;
    ctx.restart_daemon("sigterm", "TERM").await?;
    // The new session must be up before the next stop, or the run has one
    // session fewer than it counts: XRd refuses the first reconnection
    // after a Cease and takes a connect retry to come back, longer than
    // the soak (lab/xrd-judge/README.md).
    ctx.wait_session(120.0).await?;
    soak(ctx, &mut rng, n4, n6, 3.0, "after-sigterm").await?;
    ctx.restart_daemon("sigkill", "KILL").await?;
    ctx.wait_session(120.0).await?;
    soak(ctx, &mut rng, n4, n6, 3.0, "after-sigkill").await
}

async fn policy(ctx: &mut Ctx<'_>, accept_again: bool) -> Result<(), String> {
    let (n4, n6) = sizes(ctx, 400);
    bulk(ctx, n4, n6).await?;
    ctx.gap().await;
    ctx.driver.set_export("reject", false).await?;
    ctx.gap().await;
    // Changes while the policy rejects: none may reach the router.
    for f in Family::ALL {
        let n = if f == Family::Ipv4 { n4 } else { n6 };
        let mut reqs: Vec<Req> = (0..10.min(n)).map(|i| Req::Withdraw(large(f, i))).collect();
        reqs.extend((10..20.min(n)).map(|i| Req::Announce(large(f, i), attrs(i, 1))));
        reqs.extend((n..n + 10).map(|i| Req::Announce(large(f, i), attrs(i, 0))));
        ctx.step("while-rejected", reqs).await?;
    }
    if accept_again {
        ctx.gap().await;
        ctx.driver.set_export("accept", true).await?;
        ctx.gap().await;
        for f in Family::ALL {
            ctx.step(
                "after-accept",
                vec![
                    Req::Announce(large(f, 30), attrs(30, 2)),
                    Req::Withdraw(large(f, 31)),
                ],
            )
            .await?;
        }
    }
    Ok(())
}

/// Changes to the load prefixes `0..n` of each family, version `v`: every
/// fifth withdrawn, every fifth changed, and one new prefix past `n`.
fn churn_step(n4: usize, n6: usize, v: u16, offset: usize) -> Vec<(Family, Vec<Req>)> {
    [(Family::Ipv4, n4), (Family::Ipv6, n6)]
        .into_iter()
        .map(|(f, n)| {
            let mut reqs: Vec<Req> = (offset..n)
                .step_by(5)
                .take(20)
                .map(|i| Req::Withdraw(large(f, i)))
                .collect();
            reqs.extend(
                (offset + 1..n)
                    .step_by(5)
                    .take(20)
                    .map(|i| Req::Announce(large(f, i), attrs(i, v))),
            );
            let new = n + usize::from(v);
            reqs.push(Req::Announce(large(f, new), attrs(new, v)));
            (f, reqs)
        })
        .collect()
}

/// A table, then the link cut for a sixth of the negotiated hold time
/// (`long`: the hold time plus 15 s), with two rounds of changes inside the
/// cut, then changes after it.
///
/// Why a sixth: the session must survive the short cut. The router's hold
/// timer last restarted at most a keepalive interval (a third of the hold
/// time, RFC 4271 §10's suggested ratio, which ironbgpd and FRR use) before
/// the cut, and after the restore TCP resumes at its next retransmission,
/// which its exponential backoff puts no later than the cut's length again.
/// So the router hears nothing for at most hold/3 + 2 × cut = 2/3 of the
/// hold time.
async fn partition(ctx: &mut Ctx<'_>, long: bool) -> Result<(), String> {
    let (n4, n6) = sizes(ctx, 2000);
    bulk(ctx, n4, n6).await?;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let hold = ctx.hold_time().await?;
    let overrun = matches!(ctx.opts.mutant, Some(Mutant::PartitionOverrun(_)));
    let cut = if long || overrun {
        hold + 15.0
    } else {
        hold / 6.0
    };
    ctx.driver.note(
        "cut",
        &format!("hold time {hold} s; cutting the link for {cut} s"),
    )?;
    ctx.cut_link("cut").await?;
    let start = now();
    for (k, at) in [(1u16, 1.0), (2, cut / 2.0)] {
        let wait = start + at - now();
        if wait > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(wait)).await;
        }
        for (_, reqs) in churn_step(n4, n6, k, usize::from(k)) {
            ctx.step("while-cut", reqs).await?;
        }
    }
    let wait = start + cut - now();
    if wait > 0.0 {
        tokio::time::sleep(Duration::from_secs_f64(wait)).await;
    }
    ctx.restore_link("restore").await?;
    if long {
        // Both hold timers expired inside the cut: the session is gone, and
        // a new one must come up.
        ctx.sessions += 1;
        ctx.wait_session(300.0).await?;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    for (_, reqs) in churn_step(n4, n6, 3, 3) {
        ctx.step("after-restore", reqs).await?;
    }
    Ok(())
}

/// A table and churn; the router's BGP process restarts; churn while it
/// comes back and after.
async fn router_restart(ctx: &mut Ctx<'_>) -> Result<(), String> {
    let (n4, n6) = sizes(ctx, 5000);
    bulk(ctx, n4, n6).await?;
    let mut rng = Rng::new(ctx.opts.seed);
    soak(ctx, &mut rng, n4, n6, 3.0, "before-restart").await?;
    ctx.driver
        .note("router-restart", "the router's BGP process restarts")?;
    ctx.router.restart_bgp().await?;
    ctx.sessions += 1;
    soak(ctx, &mut rng, n4, n6, 3.0, "during-restart").await?;
    ctx.wait_session(300.0).await?;
    soak(ctx, &mut rng, n4, n6, 3.0, "after-restart").await
}

/// A table and churn; the controller restarts. The new controller reads
/// what the daemon originates (it must be the table the old one asked
/// for), then sends every route it wants again, unchanged, and withdraws
/// every prefix it has ever withdrawn, all already absent. None of it may
/// reach the router (RFC 4271 §9.2: "SHOULD NOT advertise ... the same BGP
/// route as was previously advertised"; `judge.churn`).
async fn controller_restart(ctx: &mut Ctx<'_>) -> Result<(), String> {
    let (n4, n6) = sizes(ctx, 2000);
    bulk(ctx, n4, n6).await?;
    for (_, reqs) in churn_step(n4, n6, 1, 0) {
        ctx.step("before-restart", reqs).await?;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    ctx.driver.note(
        "controller-restart",
        "the controller's connection is dropped; a new one reconciles",
    )?;
    ctx.driver.reconnect()?;
    let held = ctx.driver.list_originated().await?;
    let wanted: std::collections::BTreeSet<Net> = ctx.driver.wanted.keys().copied().collect();
    if held != wanted {
        return Err(format!(
            "after the controller restart the daemon originates {} route(s), the controller wanted {} ({} differ)",
            held.len(),
            wanted.len(),
            held.symmetric_difference(&wanted).count()
        ));
    }
    ctx.driver.replay("reconcile-announce").await?;
    let gone: Vec<Req> = churn_step(n4, n6, 1, 0)
        .into_iter()
        .flat_map(|(_, r)| r)
        .filter(|r| matches!(r, Req::Withdraw(_)))
        .collect();
    ctx.step("reconcile-withdraw", gone).await?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    for (_, reqs) in churn_step(n4, n6, 2, 2) {
        ctx.step("after-restart", reqs).await?;
    }
    Ok(())
}

/// The same requests more than once: each announcement again in one call
/// and singly; each withdrawal again in one call and singly; a withdrawal
/// of prefixes never announced, twice. Only the first of each may reach the
/// router (`judge.churn`).
async fn duplicates(ctx: &mut Ctx<'_>) -> Result<(), String> {
    let n = 40;
    for f in Family::ALL {
        let reqs: Vec<Req> = (0..n)
            .map(|i| Req::Announce(small(f, i), attrs(i, 0)))
            .collect();
        ctx.step("announce", reqs.clone()).await?;
        ctx.gap().await;
        ctx.step("announce-again", reqs.clone()).await?;
        for r in reqs.into_iter().take(5) {
            ctx.step("announce-again-singly", vec![r]).await?;
        }
    }
    ctx.gap().await;
    for f in Family::ALL {
        let reqs: Vec<Req> = (0..n)
            .step_by(2)
            .map(|i| Req::Withdraw(small(f, i)))
            .collect();
        ctx.step("withdraw", reqs.clone()).await?;
        ctx.gap().await;
        ctx.step("withdraw-again", reqs.clone()).await?;
        for r in reqs.into_iter().take(5) {
            ctx.step("withdraw-again-singly", vec![r]).await?;
        }
        let never: Vec<Req> = (500..510).map(|i| Req::Withdraw(small(f, i))).collect();
        ctx.step("withdraw-never-announced", never.clone()).await?;
        ctx.step("withdraw-never-announced", never).await?;
    }
    ctx.gap().await;
    for f in Family::ALL {
        // A change, then the changed route again.
        let reqs: Vec<Req> = (1..n)
            .step_by(4)
            .map(|i| Req::Announce(small(f, i), attrs(i, 1)))
            .collect();
        ctx.step("change", reqs.clone()).await?;
        ctx.gap().await;
        ctx.step("change-again", reqs).await?;
    }
    Ok(())
}

/// The controller's call cut before a batch (between two: the first
/// applied, the connection dropped, the second sent on a new one) and after
/// one (the daemon holds the whole batch; the answer is never read, so the
/// controller sends the batch again), for an announce batch and a withdraw
/// batch. A cut that did not land where it claims fails the run
/// (`harness.driver`).
async fn cuts(ctx: &mut Ctx<'_>) -> Result<(), String> {
    let (n4, n6) = sizes(ctx, 20_000);
    let table = |v4: std::ops::Range<usize>, v6: std::ops::Range<usize>, v: u16| -> Vec<Req> {
        let mut r: Vec<Req> = v4
            .map(|i| Req::Announce(large(Family::Ipv4, i), attrs(i, v)))
            .collect();
        r.extend(v6.map(|i| Req::Announce(large(Family::Ipv6, i), attrs(i, v))));
        r
    };
    // Before: two batches, the connection dropped between them.
    ctx.step("before-1", table(0..n4 / 2, 0..n6 / 2, 0)).await?;
    ctx.driver.note(
        "before",
        "the controller's connection is dropped between batches",
    )?;
    ctx.driver.reconnect()?;
    let mut second: Vec<Req> = (n4 / 2..n4)
        .map(|i| Req::Announce(large(Family::Ipv4, i), attrs(i, 0)))
        .collect();
    second.extend((n6 / 2..n6).map(|i| Req::Announce(large(Family::Ipv6, i), attrs(i, 0))));
    ctx.step("before-2", second).await?;
    ctx.gap().await;
    // After: new prefixes in each family, from the end of its table, cut
    // once all are held.
    let (x4, x6) = after_batch_ranges(n4, n6);
    let extra = table(x4, x6, 0);
    let cut = ctx
        .driver
        .apply_cut("after-announce", extra.clone(), true)
        .await?;
    cut_after_batch("announce", cut, true)?;
    ctx.gap().await;
    let wd: Vec<Req> = extra.iter().map(|r| Req::Withdraw(r.prefix())).collect();
    let cut = ctx.driver.apply_cut("after-withdraw", wd, true).await?;
    cut_after_batch("withdraw", cut, false)?;
    ctx.gap().await;
    for k in 0..2u16 {
        for f in Family::ALL {
            ctx.step(
                "after",
                vec![Req::Announce(large(f, 7 + usize::from(k)), attrs(7, k + 1))],
            )
            .await?;
        }
        ctx.gap().await;
    }
    Ok(())
}

/// The new prefixes of the after-batch cuts, per family: a quarter of the
/// family's table, from its end, and at least one, so that every family is
/// in each cut and the call has something to cut (an empty batch answers at
/// once, and the cut would find it finished).
fn after_batch_ranges(n4: usize, n6: usize) -> (std::ops::Range<usize>, std::ops::Range<usize>) {
    (n4..n4 + (n4 / 4).max(1), n6..n6 + (n6 / 4).max(1))
}

/// The cut must have found the daemon holding the whole batch.
fn cut_after_batch(phase: &str, cut: Cut, announce: bool) -> Result<(), String> {
    if cut.whole(announce) {
        Ok(())
    } else {
        Err(format!(
            "cuts: the {phase} batch was not whole when the call was cut ({cut:?})"
        ))
    }
}

/// The scenarios `--scenario` names, in order: `all` is every one the
/// router can run; naming one it cannot is an error.
///
/// # Errors
///
/// An unknown name, or one the router cannot run.
pub fn select(names: &[String], router: super::router::Kind) -> Result<Vec<Scenario>, String> {
    let mut out = Vec::new();
    for n in names {
        if n == "all" {
            out.extend(Scenario::ALL.into_iter().filter(|s| s.runs_on(router)));
        } else {
            let s = Scenario::from_str(n, true).map_err(|e| format!("--scenario {n}: {e}"))?;
            if !s.runs_on(router) {
                return Err(format!("--scenario {n}: not with --router {router:?}"));
            }
            out.push(s);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `all` at XRd leaves out the partitions, which need FRR; naming one
    /// there is an error; at FRR `all` is every scenario. In the library so
    /// that the normal test run has it (the binary target is not tested).
    #[test]
    fn all_leaves_out_what_the_router_cannot_run() {
        use super::super::router::Kind;
        let all = ["all".to_owned()];
        let frr = select(&all, Kind::Frr).unwrap();
        let xrd = select(&all, Kind::Xrd).unwrap();
        assert_eq!(frr.len(), Scenario::ALL.len());
        assert_eq!(xrd.len(), Scenario::ALL.len() - 2);
        assert!(xrd.iter().all(|s| !s.partition()));
        assert!(select(&["partition-short".to_owned()], Kind::Xrd).is_err());
        assert!(select(&["partition-long".to_owned()], Kind::Frr).is_ok());
        assert!(select(&["cuts".to_owned()], Kind::Xrd).is_ok());
        assert!(select(&["nonsense".to_owned()], Kind::Frr).is_err());
    }

    /// Codex review of #603: with tables of fewer than four routes a
    /// quarter is none, and the after-batch cuts had an empty batch.
    #[test]
    fn after_batch_cuts_have_new_prefixes_in_both_families() {
        for (n4, n6) in [(1, 1), (3, 200), (20_000, 5_000), (100, 200)] {
            let (x4, x6) = after_batch_ranges(n4, n6);
            assert_eq!((x4.start, x6.start), (n4, n6));
            assert!(!x4.is_empty() && !x6.is_empty(), "{n4}/{n6}");
        }
        assert_eq!(
            after_batch_ranges(20_000, 5_000),
            (20_000..25_000, 5_000..6_250)
        );
    }

    #[test]
    fn the_hold_time_is_read_from_frr() {
        let j = r#"{"198.51.100.2":{"bgpState":"Established","bgpTimerHoldTimeMsecs":90000,"bgpTimerKeepAliveIntervalMsecs":30000}}"#;
        assert_eq!(parse_hold_ms(j), Ok(90_000.0));
        assert!(parse_hold_ms("{}").is_err());
        assert!(parse_hold_ms(r#"{"198.51.100.2":{"bgpTimerHoldTimeMsecs":0}}"#).is_err());
    }

    #[test]
    fn churn_steps_never_name_a_prefix_twice() {
        for v in 0..4 {
            for (_, reqs) in churn_step(2000, 500, v, usize::from(v)) {
                let mut seen = std::collections::HashSet::new();
                assert!(reqs.iter().all(|r| seen.insert(r.prefix())));
            }
        }
    }

    /// The pool holds 2^22 IPv4 /32s; the table and the new prefixes of its
    /// three bursts (2% each) must fit: n + 3 * (n / 50) <= 4,194,304 gives
    /// n <= 3,956,893 (worked by hand: 3,956,893 + 3 * 79,137 = 4,194,304).
    #[test]
    fn load_sizes_past_the_pool_are_rejected_before_deployment() {
        assert!(check_sizes(Scenario::Load, 3_956_893, None).is_ok());
        let e = check_sizes(Scenario::Load, 3_956_894, None).unwrap_err();
        assert!(e.contains("at most 3956893"), "{e}");
        // The size the review found aborting mid-run.
        assert!(check_sizes(Scenario::Load, 4_194_304, None).is_err());
        assert!(check_sizes(Scenario::Load, 2_900_000, None).is_ok());
        // IPv6 has its own pool, and its own option.
        assert!(check_sizes(Scenario::Load, 1000, Some(1 << 30)).is_err());
        // Other scenarios cap their own sizes.
        assert!(check_sizes(Scenario::Flap, 4_194_304, None).is_ok());
        // At the largest accepted size, the last burst prefix still exists
        // (`Net::nth` asserts it does).
        let n = 3_956_893;
        let b = n / 50;
        let _ = large(Family::Ipv4, n + 2 * b + (b - 1));
    }

    #[test]
    fn pools_stay_in_their_ranges_and_out_of_the_refused_ones() {
        for f in Family::ALL {
            for i in [0, 1, 200, 1100, 32_767] {
                assert!(
                    !super::super::model::refused(&small(f, i)),
                    "{}",
                    small(f, i)
                );
            }
            assert!(super::super::model::refused(&refused_prefix(f, 3)));
        }
        assert_eq!(
            large(Family::Ipv4, 2_900_000).to_string(),
            "100.108.64.32/32"
        );
        assert!(net("100.64.0.0/10").covers(&large(Family::Ipv4, 4_194_303)));
    }

    #[test]
    fn the_generator_repeats_with_its_seed() {
        let (mut a, mut b) = (Rng::new(7), Rng::new(7));
        assert_eq!(
            (0..5).map(|_| a.next_u64()).collect::<Vec<_>>(),
            (0..5).map(|_| b.next_u64()).collect::<Vec<_>>()
        );
    }
}
