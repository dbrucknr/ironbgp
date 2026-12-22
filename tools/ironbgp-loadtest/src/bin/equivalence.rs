//! `equivalence` — replays one multi-peer workload into two `ironbgpd`
//! binaries and compares what they end up holding, phase by phase.
//!
//! The evidence that a change (typically a performance change) does not alter
//! behaviour: run the baseline build and the candidate build through the same
//! sequence and require identical state. Each loader replays a *different*
//! collector peer's table from the MRT dump (the fullest ones; routes chosen
//! by Peer Index, RFC 6396 §4.3.4), so best-path selection works on real
//! differences in AS path, ORIGIN, MED and next hop, not on identical copies.
//! With `--skip`/`--limit`, each peer's routes within that window of the
//! dump's prefixes.
//!
//! Phases (each ends at a point the daemon itself reports, never a timer):
//!
//! 1. Loaders `0..K` send their views one after another.
//! 2. Loader 0 drops (TCP close, no NOTIFICATION).
//! 3. Loader 0 reconnects and re-sends its view.
//! 4. Loader 1 withdraws the first half of its prefixes.
//! 5. Loader 2 re-announces with view `K`, another collector peer's routes:
//!    where both peers have a prefix, the "winner changes its own route"
//!    path; prefixes only in view `K` are new, and those only in loader 2's
//!    own view keep their routes.
//!
//! With `--churn` (which implies `--observer`), five more:
//!
//! 6. The observer's export policy rejects everything: the daemon withdraws
//!    every route it holds, through a table walk.
//! 7. It accepts again: the whole table is announced again.
//! 8. Loader 0, which has advertised the Graceful Restart capability (IPv4
//!    unicast, F bit set, Restart Time 120 s) since it returned in phase 3,
//!    drops (TCP close): as Receiving Speaker the daemon keeps its routes as
//!    stale (RFC 4724 §4.2).
//! 9. Loader 0 reconnects with the Restart State bit set and re-sends the
//!    first three quarters of its view, without End-of-RIB.
//! 10. Its End-of-RIB: the daemon removes the stale routes it did not
//!     re-send (§4.2: "Once the End-of-RIB marker for an address family is
//!     received from the peer, it MUST immediately remove any routes from the
//!     peer that are still marked as stale").
//!
//! The management API's only export-policy change is the default action
//! (`SetExportDefault`); no API or configuration reaches a policy term that
//! rewrites communities (`ironbgp-policy`'s community actions are used only
//! in the daemon's tests), so phases 6 and 7 toggle that default.
//!
//! After each phase: every Loc-RIB best route (prefix, winning peer, all
//! attributes the API reports) and every peer's received / accepted /
//! advertised counters.
//!
//! # The observer: what a peer is sent
//!
//! With `--observer`, a further peer with an accepting export policy records
//! every UPDATE it is sent, and three things are compared between the runs:
//!
//! - `observer-stream`: per prefix, in arrival order, everything it was sent:
//!   an announcement with its exact path-attribute bytes (named by a hash,
//!   the bytes in `observer-attrs`) or a withdrawal, each tagged with the step
//!   during which it arrived; and the step of each End-of-RIB.
//! - `observer-attrs`: every attribute set announced.
//! - `observer-final`: what it holds at the end, byte-exact. It must also hold
//!   exactly the Loc-RIB prefixes not suppressed by an RFC 1997 community
//!   (`NO_EXPORT`, `NO_ADVERTISE`, `NO_EXPORT_SUBCONFED`).
//!
//! Not compared, because two correct runs may differ in them: how prefixes
//! are packed into UPDATE messages (which share one, and how many messages
//! there are; the count is printed), the order of prefixes within a message,
//! and the order between different prefixes. Compared, although a daemon
//! might change them without a peer noticing: the order of attributes within
//! an UPDATE (the daemon encodes one fixed order; RFC 4271 §5 says ascending
//! type order SHOULD be used), an announcement repeated unchanged (§9.2: it
//! SHOULD NOT be), and a withdrawal of a prefix the peer does not hold.
//! IPv4 unicast only, as carried in the UPDATE's own fields (RFC 4271 §4.3);
//! the loaders and the observer negotiate nothing else. The observer has no
//! MRAI (the daemon's default, ADR-091), so no change is held back by a timer;
//! with one, whether an intermediate route is sent would depend on timing.
//!
//! ## Step barrier
//!
//! A step's tags are only comparable if each step ends when the observer has
//! received everything the daemon owes it for that step: otherwise a slow
//! run sends a prefix's change in the next step, or folds two changes into
//! one (the UPDATE is built from the Adj-RIB-Out when it is sent). So each
//! step (each loader's view in phase 1, then each phase) ends at a barrier:
//! the observer holds exactly the exportable Loc-RIB prefixes (in phase 6:
//! none), and, for the first step, has had its End-of-RIB. Each step that
//! changes routes ends with a route the daemon queues for the observer after
//! everything the step changed: the loader's sentinel, or, after a session
//! loss or a policy change, a probe sentinel from loader 1 sent once the
//! change is applied. The daemon sends one peer's later changes in the order
//! they were first marked (`DirtySet` in `crates/ironbgpd/src/daemon/
//! outbound_queue.rs`), so by the time the observer holds the sentinel it has
//! been sent every announcement queued before it; the exceptions, a
//! withdrawal held back until what covers it has gone (ADR-101) and a table
//! walk's announcements, each leave a prefix too many or too few until they
//! are sent. Two runs of one binary agreeing on every line, which
//! `--candidate-bin` equal to `--baseline-bin` checks, is the evidence that
//! this barrier holds.
//!
//! Scope: the Loc-RIB comparison covers the attributes the management API
//! reports (it does not carry `ORIGINATOR_ID`, `CLUSTER_LIST`, OTC or unknown
//! attributes); the observer comparison covers every attribute, but only
//! toward one external peer with a four-octet AS session.
//!
//! Determinism: the daemon prefers the older of two otherwise-tied eBGP
//! routes (`best_path` step 9, one-second resolution) before the BGP
//! Identifier. Loaders send in index order, and loader `i` has both the lower
//! address and the lower BGP Identifier, so whether a tie is broken by age or
//! by identifier the lower-indexed (earlier) loader wins; phases are a second
//! apart. Two runs of one binary should therefore agree, which
//! `--candidate-bin` equal to `--baseline-bin` checks.
//!
//! Each phase's completion is marked by a sentinel route, a /32 from
//! 198.18.0.0/15 (RFC 2544 benchmarking space, never in an Internet table)
//! sent after the phase's UPDATEs: one peer's UPDATEs are applied in order,
//! so once the sentinel is in the Loc-RIB, everything before it has been.

#![forbid(unsafe_code)]

use std::{
    collections::BTreeSet,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::{Duration, Instant},
};

use clap::Parser;
use futures::StreamExt as _;
use ironbgp_client::{
    DaemonClient, IronbgpClient,
    types::{Route, RouteEvent, SessionState},
};
use ironbgp_loadtest::{
    config::{Topology, preflight},
    daemon::{Daemon, grpc_url, wait_ready},
    observed::{ExportCheck, UpdateStream, exportable_to_external},
    peer::PeerHandle,
};
use ironbgp_mrt::{
    mrt::RibEntry,
    mrt::Window,
    read_mrt_peer_views,
    speaker::{build_update_messages, build_withdraw_messages, end_of_rib_ipv4},
};
use ironbgp_session::message::{Capability, GracefulRestartFamily};
use ironbgp_types::AfiSafi;
use tokio::time::sleep;

#[derive(Parser, Debug)]
#[command(
    name = "equivalence",
    about = "Replay one multi-peer workload into two ironbgpd builds and compare their state"
)]
struct Args {
    /// MRT `TABLE_DUMP_V2` file (.mrt or .gz)
    #[arg(long)]
    mrt: PathBuf,

    /// The reference build, e.g. one built from `main`
    #[arg(long)]
    baseline_bin: PathBuf,

    /// The build under test. The same path as --baseline-bin checks that the
    /// workload is deterministic.
    #[arg(long, default_value = "target/release/ironbgpd")]
    candidate_bin: PathBuf,

    /// Loaders, each replaying a different collector peer's table (at least 3)
    #[arg(long, default_value_t = 4)]
    loaders: u8,

    /// Skip the dump's first N prefixes (with --limit, picks a window)
    #[arg(long, default_value_t = 0)]
    skip: usize,

    /// Use only N prefixes of the dump (after --skip); 0 = all
    #[arg(long, default_value_t = 0)]
    limit: usize,

    /// Add a peer with an accepting export policy and compare everything it
    /// is sent: per prefix, each announcement (exact attribute bytes) and
    /// withdrawal, by step, and its final view.
    #[arg(long)]
    observer: bool,

    /// Also run the churn phases 6-10: the observer's export policy rejects
    /// and accepts again, and loader 0 goes through a Graceful Restart.
    /// Implies --observer.
    #[arg(long)]
    churn: bool,

    /// First three octets of the loopback range for peer source addresses
    #[arg(long, default_value = "127.0.0")]
    source_prefix: String,

    /// Deadline in seconds for each wait on the daemon
    #[arg(long, default_value_t = 300)]
    timeout_secs: u64,

    /// `RUST_LOG` filter for the daemons
    #[arg(long, default_value = "warn")]
    daemon_log: String,

    /// Directory for configs, logs and the state written after each phase
    #[arg(long, default_value = "target/equivalence")]
    work_dir: PathBuf,
}

impl Args {
    fn observer(&self) -> bool {
        self.observer || self.churn
    }
}

type Res<T> = Result<T, String>;

/// The phases, in order; also the file names of their snapshots.
const PHASES: [&str; 5] = [
    "1-initial",
    "2-loader0-down",
    "3-loader0-back",
    "4-loader1-withdraws-half",
    "5-loader2-replaces",
];
/// With `--churn`, after [`PHASES`].
const CHURN_PHASES: [&str; 5] = [
    "6-observer-export-reject",
    "7-observer-export-accept",
    "8-loader0-gr-down",
    "9-loader0-gr-refresh",
    "10-loader0-end-of-rib",
];
/// With an observer: what it holds at the end.
const OBSERVER_FINAL: &str = "observer-final";
/// With an observer: per prefix, everything it was sent, by step.
const OBSERVER_STREAM: &str = "observer-stream";
/// With an observer: every attribute set it was sent, by hash.
const OBSERVER_ATTRS: &str = "observer-attrs";

#[tokio::main]
async fn main() -> ExitCode {
    match run(Args::parse()).await {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(2)
        }
    }
}

async fn run(args: Args) -> Res<bool> {
    if args.loaders < 3 {
        return Err("--loaders must be at least 3 (phases 4 and 5 use loaders 1 and 2)".into());
    }
    let views_wanted = usize::from(args.loaders) + 1;
    println!("Parsing {} …", args.mrt.display());
    let window = Window {
        skip: args.skip,
        limit: (args.limit > 0).then_some(args.limit),
    };
    let table = read_mrt_peer_views(&args.mrt, views_wanted, window).map_err(|e| e.to_string())?;
    if table.len() < views_wanted {
        return Err(format!(
            "the dump has {} collector peers with IPv4 routes in this window; {views_wanted} needed",
            table.len()
        ));
    }
    let mut views: Vec<Vec<RibEntry>> = Vec::with_capacity(table.len());
    for (i, (peer_index, v)) in table.into_iter().enumerate() {
        println!(
            "  view {i}: collector peer {peer_index}, {} prefixes",
            v.len()
        );
        views.push(v);
    }

    let inputs = Inputs::build(&views);
    let mut ok = true;
    for (label, bin) in [
        ("baseline", &args.baseline_bin),
        ("candidate", &args.candidate_bin),
    ] {
        println!("\n▶ {label}: {}", bin.display());
        let dir = args.work_dir.join(label);
        ok &= replay(&args, bin, &dir, &views, &inputs).await?;
    }

    println!("\n── comparison ─────────────────────────────────────────────────");
    let mut phases: Vec<&str> = PHASES.to_vec();
    if args.churn {
        phases.extend(CHURN_PHASES);
    }
    if args.observer() {
        phases.extend([OBSERVER_FINAL, OBSERVER_STREAM, OBSERVER_ATTRS]);
    }
    for phase in phases {
        ok &= compare(
            phase,
            &args.work_dir.join("baseline"),
            &args.work_dir.join("candidate"),
        )?;
    }
    println!(
        "{}",
        if ok {
            "EQUIVALENT: identical state after every phase"
        } else {
            "DIFFERENT: see above"
        }
    );
    Ok(ok)
}

/// The observer peer and what it has been sent so far.
struct Observer {
    peer: PeerHandle,
    stream: UpdateStream,
}

/// One run against one binary: the daemon's client, its peers, and where
/// the snapshots go.
struct Run<'a> {
    args: &'a Args,
    topo: Topology,
    dir: &'a Path,
    client: IronbgpClient,
    bgp: SocketAddr,
    timeout: Duration,
    views: &'a [Vec<RibEntry>],
    loaders: Vec<Option<PeerHandle>>,
    observer: Option<Observer>,
}

/// The UPDATEs each loader sends, built once so that both builds read the
/// same bytes in the same order.
struct Inputs {
    /// One per view: that view's routes.
    views: Vec<Vec<Vec<u8>>>,
    /// Loader 0's view without its last quarter: what it re-sends after its
    /// Graceful Restart, so that End-of-RIB has stale routes to remove.
    gr_refresh: Vec<Vec<u8>>,
}

impl Inputs {
    fn build(views: &[Vec<RibEntry>]) -> Self {
        let v0 = &views[0];
        Self {
            views: views
                .iter()
                .map(|v| build_update_messages(v).messages)
                .collect(),
            gr_refresh: build_update_messages(&v0[..v0.len() - v0.len() / 4]).messages,
        }
    }
}

/// The Graceful Restart capability loader 0 advertises in `--churn` runs
/// (RFC 4724 §3): IPv4 unicast with forwarding state preserved (F), a
/// 120-second Restart Time, and the Restart State bit (R, 0x8) when the OPEN
/// follows its own restart.
fn graceful_restart(restarting: bool) -> Capability {
    Capability::GracefulRestart {
        restart_flags: if restarting { 0x8 } else { 0 },
        restart_time: 120,
        families: vec![GracefulRestartFamily {
            afi_safi: AfiSafi::IPV4_UNICAST,
            forwarding_preserved: true,
        }],
    }
}

/// Runs the whole workload against `bin`, writing one snapshot per phase into
/// `dir`, and with an observer what it was sent. Returns `false` if a per-run
/// consistency check failed.
#[allow(clippy::too_many_lines)]
async fn replay(
    args: &Args,
    bin: &Path,
    dir: &Path,
    views: &[Vec<RibEntry>],
    inputs: &Inputs,
) -> Res<bool> {
    let prefix = parse_prefix(&args.source_prefix)?;
    let topo = Topology::new(prefix, args.loaders, 90);
    preflight(&topo.all_addrs())?;
    let _ = std::fs::remove_dir_all(dir);
    let daemon = Daemon::spawn(bin, &topo, dir, &args.daemon_log).map_err(|e| e.to_string())?;
    wait_ready(&topo, Duration::from_secs(30)).await?;
    let client = IronbgpClient::connect(grpc_url(&topo)).map_err(|e| e.to_string())?;
    let bgp = SocketAddr::from(([127, 0, 0, 1], topo.bgp_port));
    let mut run = Run {
        args,
        topo,
        dir,
        client,
        bgp,
        timeout: Duration::from_secs(args.timeout_secs),
        views,
        loaders: Vec::new(),
        observer: None,
    };
    let result = run.workload(inputs).await;
    if let Some(obs) = &run.observer {
        println!(
            "  observer: {} UPDATEs in all (packing-dependent, not compared)",
            obs.stream.updates()
        );
    }
    let log = daemon.log_summary();
    println!("  daemon log: {} WARN, {} ERROR", log.warnings, log.errors);
    daemon.shutdown().await;
    result
}

impl Run<'_> {
    #[allow(clippy::too_many_lines)]
    async fn workload(&mut self, inputs: &Inputs) -> Res<bool> {
        let (topo, bgp, timeout) = (self.topo.clone(), self.bgp, self.timeout);
        let k = topo.loaders.len();
        let churn = self.args.churn;

        if self.args.observer() {
            let addr = topo.control.addr.to_string();
            self.client
                .set_export_default(&addr, true)
                .await
                .map_err(|e| format!("set_export_default({addr}): {e}"))?;
            let peer = PeerHandle::connect_capturing(
                "observer",
                topo.control.addr,
                bgp,
                topo.control.remote_as,
                90,
            )
            .await
            .map_err(|e| format!("observer connect: {e}"))?;
            self.observer = Some(Observer {
                peer,
                stream: UpdateStream::default(),
            });
            // The table is empty: the initial update is its End-of-RIB alone.
            self.settle("0-observer-up", Some(&BTreeSet::new()), 1)
                .await?;
        }

        for i in 0..k {
            let l = connect_loader(&topo, i, bgp, &[])
                .await
                .map_err(|e| format!("loader{i} connect: {e}"))?;
            self.loaders.push(Some(l));
        }

        // ── 1: every loader's view, in index order ────────────────────────
        let started = Instant::now();
        for i in 0..k {
            let mut msgs = inputs.views[i].clone();
            msgs.push(end_of_rib_ipv4());
            msgs.extend(sentinel(&topo, i, 1));
            self.send(i, msgs).await?;
            wait_sentinel(&mut self.client, i, 1, timeout).await?;
            if i + 1 < k {
                self.settle(&format!("1-initial/loader{i}"), None, 0)
                    .await?;
            }
        }
        println!("  1: {k} views applied in {:.2?}", started.elapsed());
        self.phase(PHASES[0], None).await?;

        // ── 2: loader 0 drops ─────────────────────────────────────────────
        sleep(Duration::from_millis(1100)).await;
        self.loaders[0]
            .take()
            .expect("loader0")
            .close_abruptly()
            .await;
        wait_session(&mut self.client, topo.loaders[0].addr, false, timeout).await?;
        self.probe(1, 2).await?;
        println!("  2: loader0 down");
        self.phase(PHASES[1], None).await?;

        // ── 3: loader 0 returns and re-sends ──────────────────────────────
        sleep(Duration::from_millis(1100)).await;
        let caps = if churn {
            vec![graceful_restart(false)]
        } else {
            vec![]
        };
        self.reconnect(0, &caps).await?;
        let mut msgs = inputs.views[0].clone();
        msgs.extend(sentinel(&topo, 0, 3));
        self.send(0, msgs).await?;
        wait_sentinel(&mut self.client, 0, 3, timeout).await?;
        println!("  3: loader0 back");
        self.phase(PHASES[2], None).await?;

        // ── 4: loader 1 withdraws half its prefixes ───────────────────────
        sleep(Duration::from_millis(1100)).await;
        let view1 = &self.views[1];
        let half: Vec<(Ipv4Addr, u8)> = view1[..view1.len() / 2]
            .iter()
            .map(|e| (e.prefix, e.prefix_len))
            .collect();
        let mut msgs = build_withdraw_messages(&half);
        msgs.extend(sentinel(&topo, 1, 4));
        self.send(1, msgs).await?;
        wait_sentinel(&mut self.client, 1, 4, timeout).await?;
        println!("  4: loader1 withdrew {} prefixes", half.len());
        self.phase(PHASES[3], None).await?;

        // ── 5: loader 2 replaces its routes with view K ───────────────────
        sleep(Duration::from_millis(1100)).await;
        let mut msgs = inputs.views[k].clone();
        msgs.extend(sentinel(&topo, 2, 5));
        self.send(2, msgs).await?;
        wait_sentinel(&mut self.client, 2, 5, timeout).await?;
        println!(
            "  5: loader2 replaced its routes ({} from view {k})",
            self.views[k].len()
        );
        let mut exportable = self.phase(PHASES[4], None).await?;

        if churn {
            exportable = self.churn(inputs).await?;
        }

        // ── observer: what it holds at the end ────────────────────────────
        let mut consistent = true;
        if let Some(obs) = &self.observer {
            let rib = obs.stream.held();
            write_lines(self.dir, OBSERVER_FINAL, &rib.lines())?;
            write_lines(self.dir, OBSERVER_STREAM, &obs.stream.lines())?;
            write_lines(self.dir, OBSERVER_ATTRS, &obs.stream.attribute_lines())?;
            // The observer is an external peer that is the source of no
            // route: it must hold every Loc-RIB route not suppressed by an
            // RFC 1997 community, and nothing else. Each step's barrier
            // waited for that already; this says so, and checks the last.
            let held: BTreeSet<String> = rib.prefixes().collect();
            let check = ExportCheck::compare(&exportable, &held);
            if check.is_ok() {
                println!(
                    "  observer holds exactly the {} exportable Loc-RIB prefixes",
                    held.len()
                );
            } else {
                consistent = false;
                println!(
                    "  INCONSISTENT: observer holds {}, expected {}; {} missing, {} unexpected (first: {:?} / {:?})",
                    held.len(),
                    exportable.len(),
                    check.missing.len(),
                    check.unexpected.len(),
                    check.missing.first(),
                    check.unexpected.first(),
                );
            }
        }
        Ok(consistent)
    }

    /// Phases 6 to 10 (`--churn`). Returns the last phase's exportable set.
    async fn churn(&mut self, inputs: &Inputs) -> Res<BTreeSet<String>> {
        let (topo, timeout) = (self.topo.clone(), self.timeout);
        let observer = topo.control.addr.to_string();

        // ── 6: the observer's export policy rejects everything ────────────
        // The management API's one export-policy change: the default action.
        // Every route the observer holds is withdrawn, by a table walk.
        sleep(Duration::from_millis(1100)).await;
        self.client
            .set_export_default(&observer, false)
            .await
            .map_err(|e| format!("set_export_default({observer}, reject): {e}"))?;
        println!("  6: observer's export policy rejects");
        self.phase(CHURN_PHASES[0], Some(&BTreeSet::new())).await?;

        // ── 7: … and accepts again: the whole table is re-announced ───────
        sleep(Duration::from_millis(1100)).await;
        self.client
            .set_export_default(&observer, true)
            .await
            .map_err(|e| format!("set_export_default({observer}, accept): {e}"))?;
        self.probe(1, 7).await?;
        println!("  7: observer's export policy accepts");
        self.phase(CHURN_PHASES[1], None).await?;

        // ── 8: loader 0 (Graceful Restart capable since 3) drops ──────────
        // RFC 4724 §4.2: the daemon, as Receiving Speaker, keeps its routes
        // as stale.
        sleep(Duration::from_millis(1100)).await;
        self.loaders[0]
            .take()
            .expect("loader0")
            .close_abruptly()
            .await;
        wait_session(&mut self.client, topo.loaders[0].addr, false, timeout).await?;
        self.probe(1, 8).await?;
        println!("  8: loader0 down, Graceful Restart");
        self.phase(CHURN_PHASES[2], None).await?;

        // ── 9: loader 0 restarts and re-sends three quarters of its view ──
        sleep(Duration::from_millis(1100)).await;
        self.reconnect(0, &[graceful_restart(true)]).await?;
        let mut msgs = inputs.gr_refresh.clone();
        msgs.extend(sentinel(&topo, 0, 9));
        self.send(0, msgs).await?;
        wait_sentinel(&mut self.client, 0, 9, timeout).await?;
        println!("  9: loader0 back (Restart State set), refresh without End-of-RIB");
        self.phase(CHURN_PHASES[3], None).await?;

        // ── 10: loader 0's End-of-RIB removes the routes it did not resend ─
        sleep(Duration::from_millis(1100)).await;
        let mut msgs = vec![end_of_rib_ipv4()];
        msgs.extend(sentinel(&topo, 0, 10));
        self.send(0, msgs).await?;
        wait_sentinel(&mut self.client, 0, 10, timeout).await?;
        println!("  10: loader0 End-of-RIB");
        self.phase(CHURN_PHASES[4], None).await
    }

    async fn send(&self, i: usize, msgs: Vec<Vec<u8>>) -> Res<()> {
        send(loader(&self.loaders, i)?, msgs, self.timeout).await
    }

    /// Reconnects loader `i`, retrying while the daemon is not yet accepting.
    async fn reconnect(&mut self, i: usize, caps: &[Capability]) -> Res<()> {
        let deadline = Instant::now() + self.timeout;
        let l = loop {
            // After an Established session ends the daemon ignores inbound
            // connections until its ConnectRetry timer fires (3 s here).
            match connect_loader(&self.topo, i, self.bgp, caps).await {
                Ok(l) => break l,
                Err(e) if Instant::now() > deadline => {
                    return Err(format!("loader{i} reconnect: {e}"));
                }
                Err(_) => sleep(Duration::from_millis(500)).await,
            }
        };
        self.loaders[i] = Some(l);
        Ok(())
    }

    /// With an observer, a route sent by loader `i` after a step that no
    /// UPDATE of a loader caused (a session lost, a policy changed), and
    /// waited for in the Loc-RIB: the daemon queues it for the observer after
    /// everything that step changed. Without one, nothing.
    async fn probe(&mut self, i: usize, phase: u8) -> Res<()> {
        if self.observer.is_none() {
            return Ok(());
        }
        let msgs = sentinel(&self.topo, i, phase);
        self.send(i, msgs).await?;
        wait_sentinel(&mut self.client, i, phase, self.timeout).await
    }

    /// Ends a phase: reads the Loc-RIB, waits for the observer (if any) to
    /// hold what it says, then writes the phase's snapshot. `expect` replaces
    /// the observer's expected prefixes. Returns the Loc-RIB's exportable
    /// prefixes.
    async fn phase(
        &mut self,
        phase: &str,
        expect: Option<&BTreeSet<(Ipv4Addr, u8)>>,
    ) -> Res<BTreeSet<String>> {
        let routes = loc_rib(&mut self.client).await?;
        let exportable = exportable(&routes);
        if self.observer.is_some() {
            let expected = match expect {
                Some(e) => e.clone(),
                None => parse_prefixes(&exportable)?,
            };
            self.wait_observer(phase, &expected, 0).await?;
        }
        // After the observer's barrier: the advertised counter of a peer
        // that a table walk is serving changes until the walk ends.
        let mut lines: Vec<String> = routes.iter().map(|r| format!("route {r:?}")).collect();
        lines.sort();
        for addr in self.topo.all_addrs() {
            let st = self
                .client
                .get_peer(IpAddr::V4(addr))
                .await
                .map_err(|e| e.to_string())?;
            lines.push(format!(
                "peer {addr} state={:?} received={} accepted={} advertised={}",
                st.session_state,
                st.prefixes_received,
                st.prefixes_accepted,
                st.prefixes_advertised
            ));
        }
        write_lines(self.dir, phase, &lines)?;
        Ok(exportable)
    }

    /// A step inside a phase: with an observer, waits for it (`expect` as in
    /// [`phase`](Self::phase), `eor` End-of-RIB markers in all); else nothing.
    async fn settle(
        &mut self,
        step: &str,
        expect: Option<&BTreeSet<(Ipv4Addr, u8)>>,
        eor: usize,
    ) -> Res<()> {
        if self.observer.is_none() {
            return Ok(());
        }
        let expected = if let Some(e) = expect {
            e.clone()
        } else {
            let routes = loc_rib(&mut self.client).await?;
            parse_prefixes(&exportable(&routes))?
        };
        self.wait_observer(step, &expected, eor).await
    }

    /// The barrier that ends each step for the observer: everything it is
    /// sent from now until it holds exactly `expected` (and has had `eor`
    /// End-of-RIB markers in all) is tagged `step`.
    ///
    /// Why that point is the end of what the step owes it (see the module
    /// documentation, "Step barrier"): a step is either a loader's UPDATEs
    /// followed by a sentinel route, or an event followed by a probe route,
    /// or a policy change that leaves the observer holding nothing; the
    /// daemon queues one peer's changes in the order they were first marked
    /// (`outbound_queue.rs`, `DirtySet`), so the sentinel reaches the observer
    /// after every announcement the step changed, and a withdrawal still held
    /// back (ADR-101) or a walk still under way leaves a prefix too many or
    /// too few.
    async fn wait_observer(
        &mut self,
        step: &str,
        expected: &BTreeSet<(Ipv4Addr, u8)>,
        eor: usize,
    ) -> Res<()> {
        let timeout = self.timeout;
        let obs = self.observer.as_mut().expect("observer");
        obs.stream.begin_step(step);
        let deadline = Instant::now() + timeout;
        loop {
            for body in obs.peer.stats.take_updates() {
                obs.stream.apply(&body)?;
            }
            if obs.stream.end_of_rib_count() >= eor && obs.stream.holds_exactly(expected) {
                return Ok(());
            }
            if obs.peer.stats.is_closed() {
                return Err(format!(
                    "the observer's session ended during {step} (NOTIFICATION {:?})",
                    obs.peer.stats.notification()
                ));
            }
            if Instant::now() > deadline {
                let held: BTreeSet<String> = obs.stream.held().prefixes().collect();
                let want: BTreeSet<String> =
                    expected.iter().map(|(a, l)| format!("{a}/{l}")).collect();
                let check = ExportCheck::compare(&want, &held);
                return Err(format!(
                    "{step}: the observer did not come to hold the expected prefixes in {timeout:?}: \
                     holds {}, expected {}; {} missing, {} unexpected (first: {:?} / {:?}); \
                     End-of-RIB {} of {eor}",
                    held.len(),
                    want.len(),
                    check.missing.len(),
                    check.unexpected.len(),
                    check.missing.first(),
                    check.unexpected.first(),
                    obs.stream.end_of_rib_count(),
                ));
            }
            sleep(Duration::from_millis(20)).await;
        }
    }
}

/// The prefixes of `routes` an external peer with an accepting export
/// policy should hold.
fn exportable(routes: &[Route]) -> BTreeSet<String> {
    exportable_to_external(
        routes
            .iter()
            .map(|r| (r.prefix.as_str(), r.communities.as_slice())),
    )
}

fn parse_prefixes(set: &BTreeSet<String>) -> Res<BTreeSet<(Ipv4Addr, u8)>> {
    set.iter()
        .map(|p| {
            let (a, l) = p.split_once('/').ok_or_else(|| format!("prefix {p:?}"))?;
            Ok((
                a.parse().map_err(|_| format!("prefix {p:?}"))?,
                l.parse().map_err(|_| format!("prefix {p:?}"))?,
            ))
        })
        .collect()
}

fn write_lines(dir: &Path, name: &str, lines: &[String]) -> Res<()> {
    let mut text = lines.join("\n");
    text.push('\n');
    std::fs::write(dir.join(name), text).map_err(|e| format!("{name}: {e}"))
}

async fn connect_loader(
    topo: &Topology,
    i: usize,
    bgp: SocketAddr,
    caps: &[Capability],
) -> std::io::Result<PeerHandle> {
    let spec = &topo.loaders[i];
    PeerHandle::connect_with_capabilities(
        &format!("loader{i}"),
        spec.addr,
        bgp,
        spec.remote_as,
        90,
        caps,
    )
    .await
}

async fn send(l: &PeerHandle, msgs: Vec<Vec<u8>>, timeout: Duration) -> Res<()> {
    l.send_all(Arc::new(msgs), timeout)
        .await
        .map(|_| ())
        .map_err(|e| format!("{}: {e}", l.name))
}

fn loader(loaders: &[Option<PeerHandle>], i: usize) -> Res<&PeerHandle> {
    loaders[i]
        .as_ref()
        .ok_or_else(|| format!("loader{i} is not connected"))
}

/// The sentinel /32 for `loader`'s `phase`: `198.18.<loader>.<phase>`.
fn sentinel_prefix(loader: usize, phase: u8) -> Ipv4Addr {
    Ipv4Addr::new(198, 18, u8::try_from(loader).unwrap_or(u8::MAX), phase)
}

/// An UPDATE announcing the sentinel from `loader`: ORIGIN IGP, `AS_PATH` of
/// the loader's AS (four-octet, as negotiated), `NEXT_HOP` 192.0.2.1 (a host
/// address the daemon resolves through its default route; a loopback next
/// hop would be rejected as not a host address, RFC 4271 §6.3).
fn sentinel(topo: &Topology, loader: usize, phase: u8) -> Vec<Vec<u8>> {
    let asn = topo.loaders[loader].remote_as.to_be_bytes();
    let mut attrs = vec![0x40, 1, 1, 0]; // ORIGIN IGP
    attrs.extend([0x40, 2, 6, 2, 1]); // AS_PATH: one AS_SEQUENCE of one AS
    attrs.extend(asn);
    attrs.extend([0x40, 3, 4, 192, 0, 2, 1]); // NEXT_HOP
    build_update_messages(&[RibEntry {
        prefix: sentinel_prefix(loader, phase),
        prefix_len: 32,
        attrs,
    }])
    .messages
}

async fn wait_sentinel(
    client: &mut IronbgpClient,
    loader: usize,
    phase: u8,
    timeout: Duration,
) -> Res<()> {
    let prefix = format!("{}/32", sentinel_prefix(loader, phase));
    let deadline = Instant::now() + timeout;
    loop {
        if client
            .get_best_route(&prefix)
            .await
            .map_err(|e| e.to_string())?
            .is_some()
        {
            return Ok(());
        }
        if Instant::now() > deadline {
            return Err(format!(
                "timed out waiting for loader{loader}'s phase {phase} sentinel {prefix}"
            ));
        }
        sleep(Duration::from_millis(20)).await;
    }
}

/// Waits until the daemon reports `addr`'s session as (not) Established.
/// The session state changes in the same event batch that processes the
/// session event, so after a down transition the teardown has been applied.
async fn wait_session(
    client: &mut IronbgpClient,
    addr: Ipv4Addr,
    up: bool,
    timeout: Duration,
) -> Res<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let st = client
            .get_peer(IpAddr::V4(addr))
            .await
            .map_err(|e| e.to_string())?;
        if (st.session_state == SessionState::Established) == up {
            return Ok(());
        }
        if Instant::now() > deadline {
            return Err(format!(
                "timed out waiting for {addr}'s session (up = {up})"
            ));
        }
        sleep(Duration::from_millis(20)).await;
    }
}

/// Every Loc-RIB best route, from the initial snapshot of `watch_routes`.
/// Not `list_all_routes`, whose paging converted the whole table per page
/// until 2026-12-01 and takes minutes on a full table in older builds.
async fn loc_rib(client: &mut IronbgpClient) -> Res<Vec<Route>> {
    let mut stream = client
        .watch_routes(None)
        .await
        .map_err(|e| format!("watch_routes: {e}"))?;
    let mut routes = Vec::new();
    loop {
        match stream.next().await {
            Some(Ok(RouteEvent::Current(route))) => routes.push(route),
            Some(Ok(RouteEvent::EndInitial)) => break,
            Some(Ok(_)) => {}
            Some(Err(e)) => return Err(format!("watch_routes: {e}")),
            None => return Err("watch_routes ended before its initial snapshot did".into()),
        }
    }
    Ok(routes)
}

/// Compares one phase's snapshot from the two runs, printing a summary and
/// a few differing lines. Returns whether they are identical.
fn compare(phase: &str, a: &Path, b: &Path) -> Res<bool> {
    let read =
        |d: &Path| std::fs::read_to_string(d.join(phase)).map_err(|e| format!("{phase}: {e}"));
    let (ta, tb) = (read(a)?, read(b)?);
    if ta == tb {
        println!("  {phase:<26} identical ({} lines)", ta.lines().count());
        return Ok(true);
    }
    let la: BTreeSet<&str> = ta.lines().collect();
    let lb: BTreeSet<&str> = tb.lines().collect();
    let only_a: Vec<_> = la.difference(&lb).collect();
    let only_b: Vec<_> = lb.difference(&la).collect();
    println!(
        "  {phase:<26} DIFFERENT: {} lines only in baseline, {} only in candidate",
        only_a.len(),
        only_b.len()
    );
    for l in only_a.iter().take(3) {
        println!("    baseline:  {}", truncate(l));
    }
    for l in only_b.iter().take(3) {
        println!("    candidate: {}", truncate(l));
    }
    Ok(false)
}

fn truncate(s: &str) -> &str {
    s.get(..240).unwrap_or(s)
}

fn parse_prefix(s: &str) -> Res<[u8; 3]> {
    let parts: Vec<u8> = s
        .split('.')
        .map(str::parse)
        .collect::<Result<_, _>>()
        .map_err(|_| format!("invalid --source-prefix {s:?}"))?;
    <[u8; 3]>::try_from(parts)
        .map_err(|_| format!("--source-prefix must be three octets, got {s:?}"))
}
