//! `equivalence` — replays one multi-peer workload into two `pathvectord`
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
//! After each phase: every Loc-RIB best route (prefix, winning peer, all
//! attributes the API reports) and every peer's received / accepted /
//! advertised counters. With `--observer`, a further peer with an accepting
//! export policy records every UPDATE it is sent; after the last phase and
//! the MRAI interval its view is compared too, and must hold exactly the
//! Loc-RIB prefixes not suppressed by an RFC 1997 community (`NO_EXPORT`,
//! `NO_ADVERTISE`, `NO_EXPORT_SUBCONFED`).
//!
//! Scope: the observer comparison is of each prefix's *final* attribute
//! bytes, not of the UPDATE sequence or of what the peer held between
//! phases; the Loc-RIB comparison covers the attributes the management API
//! reports (it does not carry `ORIGINATOR_ID`, `CLUSTER_LIST`, OTC or unknown
//! attributes).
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
use pathvector_client::{
    DaemonClient, PathvectorClient,
    types::{RouteEventType, SessionState},
};
use pathvector_loadtest::{
    config::{Topology, preflight},
    daemon::{Daemon, grpc_url, wait_ready},
    observed::{ExportCheck, ObservedRib, exportable_to_external},
    peer::PeerHandle,
};
use pathvector_mrt::{
    mrt::RibEntry,
    mrt::Window,
    read_mrt_peer_views,
    speaker::{build_update_messages, build_withdraw_messages, end_of_rib_ipv4},
};
use tokio::time::sleep;

#[derive(Parser, Debug)]
#[command(
    name = "equivalence",
    about = "Replay one multi-peer workload into two pathvectord builds and compare their state"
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
    #[arg(long, default_value = "target/release/pathvectord")]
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

    /// Add a peer with an accepting export policy and compare what it is sent.
    /// Needs a --limit small enough that no single flush exceeds the daemon's
    /// 256-message outbound queue (a few hundred prefixes; issue #281).
    #[arg(long)]
    observer: bool,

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

type Res<T> = Result<T, String>;

/// The phases, in order; also the file names of their snapshots.
const PHASES: [&str; 5] = [
    "1-initial",
    "2-loader0-down",
    "3-loader0-back",
    "4-loader1-withdraws-half",
    "5-loader2-replaces",
];
const OBSERVER: &str = "6-observer";

/// MRAI (30 s) plus the release timer's half-interval tick, with margin:
/// held-back advertisements to the observer have all gone out by then.
const MRAI_SETTLE: Duration = Duration::from_secs(50);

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

    let mut ok = true;
    for (label, bin) in [
        ("baseline", &args.baseline_bin),
        ("candidate", &args.candidate_bin),
    ] {
        println!("\n▶ {label}: {}", bin.display());
        let dir = args.work_dir.join(label);
        ok &= replay(&args, bin, &dir, &views).await?;
    }

    println!("\n── comparison ─────────────────────────────────────────────────");
    let mut phases: Vec<&str> = PHASES.to_vec();
    if args.observer {
        phases.push(OBSERVER);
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

/// Runs the whole workload against `bin`, writing one snapshot per phase into
/// `dir`. Returns `false` if a per-run consistency check failed.
#[allow(clippy::too_many_lines)]
async fn replay(args: &Args, bin: &Path, dir: &Path, views: &[Vec<RibEntry>]) -> Res<bool> {
    let prefix = parse_prefix(&args.source_prefix)?;
    let topo = Topology::new(prefix, args.loaders, 90);
    preflight(&topo.all_addrs())?;
    let _ = std::fs::remove_dir_all(dir);
    let daemon = Daemon::spawn(bin, &topo, dir, &args.daemon_log).map_err(|e| e.to_string())?;
    wait_ready(&topo, Duration::from_secs(30)).await?;
    let timeout = Duration::from_secs(args.timeout_secs);
    let mut client = PathvectorClient::connect(grpc_url(&topo)).map_err(|e| e.to_string())?;
    let bgp = SocketAddr::from(([127, 0, 0, 1], topo.bgp_port));

    let observer = if args.observer {
        let addr = topo.control.addr.to_string();
        client
            .set_export_default(&addr, true)
            .await
            .map_err(|e| format!("set_export_default({addr}): {e}"))?;
        Some(
            PeerHandle::connect_capturing(
                "observer",
                topo.control.addr,
                bgp,
                topo.control.remote_as,
                90,
            )
            .await
            .map_err(|e| format!("observer connect: {e}"))?,
        )
    } else {
        None
    };

    let mut loaders = Vec::new();
    for i in 0..topo.loaders.len() {
        loaders.push(Some(
            connect_loader(&topo, i, bgp)
                .await
                .map_err(|e| format!("loader{i} connect: {e}"))?,
        ));
    }
    let k = topo.loaders.len();

    // ── 1: every loader's view, in index order ────────────────────────────
    let started = Instant::now();
    for (i, view) in views.iter().enumerate().take(k) {
        let mut msgs = build_update_messages(view).messages;
        msgs.push(end_of_rib_ipv4());
        msgs.extend(sentinel(&topo, i, 1));
        send(loader(&loaders, i)?, msgs, timeout).await?;
        wait_sentinel(&mut client, i, 1, timeout).await?;
    }
    println!("  1: {k} views applied in {:.2?}", started.elapsed());
    snapshot(&mut client, &topo, dir, PHASES[0]).await?;

    // ── 2: loader 0 drops ─────────────────────────────────────────────────
    sleep(Duration::from_millis(1100)).await;
    loaders[0].take().expect("loader0").close_abruptly().await;
    wait_session(&mut client, topo.loaders[0].addr, false, timeout).await?;
    println!("  2: loader0 down");
    snapshot(&mut client, &topo, dir, PHASES[1]).await?;

    // ── 3: loader 0 returns and re-sends ──────────────────────────────────
    sleep(Duration::from_millis(1100)).await;
    let deadline = Instant::now() + timeout;
    let l0 = loop {
        // After an Established session ends the daemon ignores inbound
        // connections until its ConnectRetry timer fires (3 s here).
        match connect_loader(&topo, 0, bgp).await {
            Ok(l) => break l,
            Err(e) if Instant::now() > deadline => return Err(format!("loader0 reconnect: {e}")),
            Err(_) => sleep(Duration::from_millis(500)).await,
        }
    };
    loaders[0] = Some(l0);
    let mut msgs = build_update_messages(&views[0]).messages;
    msgs.extend(sentinel(&topo, 0, 3));
    send(loader(&loaders, 0)?, msgs, timeout).await?;
    wait_sentinel(&mut client, 0, 3, timeout).await?;
    println!("  3: loader0 back");
    snapshot(&mut client, &topo, dir, PHASES[2]).await?;

    // ── 4: loader 1 withdraws half its prefixes ───────────────────────────
    sleep(Duration::from_millis(1100)).await;
    let half: Vec<(Ipv4Addr, u8)> = views[1][..views[1].len() / 2]
        .iter()
        .map(|e| (e.prefix, e.prefix_len))
        .collect();
    let mut msgs = build_withdraw_messages(&half);
    msgs.extend(sentinel(&topo, 1, 4));
    send(loader(&loaders, 1)?, msgs, timeout).await?;
    wait_sentinel(&mut client, 1, 4, timeout).await?;
    println!("  4: loader1 withdrew {} prefixes", half.len());
    snapshot(&mut client, &topo, dir, PHASES[3]).await?;

    // ── 5: loader 2 replaces its routes with view K ───────────────────────
    sleep(Duration::from_millis(1100)).await;
    let mut msgs = build_update_messages(&views[k]).messages;
    msgs.extend(sentinel(&topo, 2, 5));
    send(loader(&loaders, 2)?, msgs, timeout).await?;
    wait_sentinel(&mut client, 2, 5, timeout).await?;
    println!(
        "  5: loader2 replaced its routes ({} from view {k})",
        views[k].len()
    );
    let exportable = snapshot(&mut client, &topo, dir, PHASES[4]).await?;

    // ── observer: what it was sent, once MRAI has released everything ─────
    let mut consistent = true;
    if let Some(obs) = &observer {
        println!("  waiting {MRAI_SETTLE:?} for MRAI-held advertisements to the observer…");
        sleep(MRAI_SETTLE).await;
        if obs.stats.is_closed() {
            return Err(format!(
                "the observer's session ended (NOTIFICATION {:?}); with --observer, lower --limit \
                 so no flush exceeds the outbound queue (issue #281)",
                obs.stats.notification()
            ));
        }
        let mut rib = ObservedRib::default();
        for body in obs.stats.take_updates() {
            rib.apply(&body)?;
        }
        std::fs::write(dir.join(OBSERVER), rib.lines().join("\n") + "\n")
            .map_err(|e| e.to_string())?;
        // The observer is an external peer that is the source of no route:
        // it must hold every Loc-RIB route not suppressed by an RFC 1997
        // community, and nothing else.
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

    let log = daemon.log_summary();
    println!("  daemon log: {} WARN, {} ERROR", log.warnings, log.errors);
    daemon.shutdown().await;
    Ok(consistent)
}

async fn connect_loader(topo: &Topology, i: usize, bgp: SocketAddr) -> std::io::Result<PeerHandle> {
    let spec = &topo.loaders[i];
    PeerHandle::connect(
        &format!("loader{i}"),
        spec.addr,
        bgp,
        spec.remote_as,
        90,
        false,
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
    client: &mut PathvectorClient,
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
    client: &mut PathvectorClient,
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

/// Writes the Loc-RIB and peer counters to `dir/phase`, returning the
/// prefixes an external peer with an accepting export policy should hold
/// (the Loc-RIB minus RFC 1997-suppressed routes).
async fn snapshot(
    client: &mut PathvectorClient,
    topo: &Topology,
    dir: &Path,
    phase: &str,
) -> Res<BTreeSet<String>> {
    // The initial snapshot of `watch_routes`: every best route, streamed. Not
    // `list_all_routes`, whose paging converted the whole table per page
    // until 2026-12-01 and takes minutes on a full table in older builds.
    let mut stream = client
        .watch_routes(None)
        .await
        .map_err(|e| format!("watch_routes: {e}"))?;
    let mut routes = Vec::new();
    loop {
        match stream.next().await {
            Some(Ok(ev)) if ev.event_type == RouteEventType::Current => {
                routes.extend(ev.route);
            }
            Some(Ok(ev)) if ev.event_type == RouteEventType::EndInitial => break,
            Some(Ok(_)) => {}
            Some(Err(e)) => return Err(format!("watch_routes: {e}")),
            None => return Err("watch_routes ended before its initial snapshot did".into()),
        }
    }
    drop(stream);
    let exportable = exportable_to_external(
        routes
            .iter()
            .map(|r| (r.prefix.as_str(), r.communities.as_slice())),
    );
    let mut lines: Vec<String> = routes.iter().map(|r| format!("route {r:?}")).collect();
    lines.sort();
    for addr in topo.all_addrs() {
        let st = client
            .get_peer(IpAddr::V4(addr))
            .await
            .map_err(|e| e.to_string())?;
        lines.push(format!(
            "peer {addr} state={:?} received={} accepted={} advertised={}",
            st.session_state, st.prefixes_received, st.prefixes_accepted, st.prefixes_advertised
        ));
    }
    std::fs::write(dir.join(phase), lines.join("\n") + "\n").map_err(|e| e.to_string())?;
    Ok(exportable)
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
