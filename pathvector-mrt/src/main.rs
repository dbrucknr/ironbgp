//! pathvector-mrt — MRT `TABLE_DUMP_V2` replay against a live pathvectord.
//!
//! ## Usage
//!
//! ```text
//! # 1. Start pathvectord with mrt-pathvectord.toml (peer = 127.0.0.1, AS 65001)
//! pathvectord pathvector-e2e/fixtures/mrt-pathvectord.toml &
//!
//! # 2. Run the replayer (accepts .mrt or .mrt.gz)
//! pathvector-mrt --mrt /path/to/latest-bview.gz
//! ```
//!
//! Download a RouteViews/RIPE RIS snapshot:
//! ```text
//! curl -O https://data.ris.ripe.net/rrc00/latest-bview.gz
//! ```
//!
//! ## What it measures
//!
//! - **Send**: time to write every UPDATE and the End-of-RIB marker to the
//!   socket, the UPDATEs having been built beforehand. TCP backpressure ties
//!   it to the daemon's read rate, but not to its processing.
//! - **Processed**: from the first UPDATE written until a `GetPeer` poll
//!   (every `--poll-ms`) sees the End-of-RIB marker processed
//!   (`eor_ipv4_received`). RFC 4724 §2 recommends sending the marker after
//!   the initial update even without Graceful Restart. One peer's UPDATEs are
//!   applied in order and `GetPeer` reads under the daemon's state lock, so
//!   once the marker shows, every route before it has been applied. The poll
//!   interval is not a bound on how late that is seen: the RPC and scheduling
//!   add to it.
//! - Which sent prefixes are not in the Loc-RIB afterwards, compared prefix
//!   by prefix with the routes a conforming receiver must keep out
//!   ([`pathvector_mrt::expect`]). Any difference is reported and the
//!   process exits non-zero, so `just mrt` fails.
//! - With `--daemon-pid` (Linux): the daemon's resident memory before and
//!   after, and its peak.
//!
//! Only IPv4 unicast is replayed; the IPv6 prefixes the dump holds are
//! counted and reported as skipped.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    time::{Duration, Instant},
};

use clap::Parser;
use futures::StreamExt as _;
use pathvector_client::{
    DaemonClient, PathvectorClient,
    types::{RouteEventType, SessionState},
};
use tokio::time::sleep;

use pathvector_mrt::{
    expect::{ExpectedDrop, classify},
    mrt::RibEntry,
    read_mrt_with_stats,
    speaker::{AnnounceResult, BgpSpeaker, build_update_messages},
};

// ── CLI ───────────────────────────────────────────────────────────────────────

#[derive(Parser, Debug)]
#[command(
    name = "pathvector-mrt",
    about = "Replay an MRT TABLE_DUMP_V2 file against a running pathvectord"
)]
struct Args {
    /// MRT file to replay (.mrt or .mrt.gz)
    #[arg(long, value_name = "FILE")]
    mrt: PathBuf,

    /// Address and port of the pathvectord BGP listener to connect to
    #[arg(long, default_value = "127.0.0.1:1179")]
    peer: SocketAddr,

    /// Our BGP AS number (must match the peer config in pathvectord)
    #[arg(long, default_value = "65001")]
    my_as: u32,

    /// Our BGP router-id
    #[arg(long, default_value = "10.0.0.1")]
    router_id: Ipv4Addr,

    /// The daemon's local AS, used to predict which routes it must reject
    /// as AS loops
    #[arg(long, default_value = "65002")]
    daemon_as: u32,

    /// pathvectord gRPC address
    #[arg(long, default_value = "http://127.0.0.1:51200")]
    grpc: String,

    /// How often to ask the daemon whether it has processed the End-of-RIB
    /// marker; this is the resolution of the "processed" time
    #[arg(long, default_value = "10")]
    poll_ms: u64,

    /// How long to wait for the daemon to come up (gRPC and BGP)
    #[arg(long, default_value = "10")]
    startup_secs: u64,

    /// Hard timeout in seconds — abort if the daemon never processes the table
    #[arg(long, default_value = "120")]
    timeout_secs: u64,

    /// pathvectord's PID, to report its memory use (Linux /proc only)
    #[arg(long)]
    daemon_pid: Option<u32>,
}

// ── Entry point ───────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() {
    let args = Args::parse();

    if let Err(e) = run(args).await {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

type Res<T> = Result<T, Box<dyn std::error::Error>>;

#[allow(clippy::too_many_lines)]
async fn run(args: Args) -> Res<()> {
    // ── 1. Parse MRT file and predict rejections ──────────────────────────────
    println!("Parsing MRT dump: {}", args.mrt.display());

    let parse_start = Instant::now();
    let (entries, parse_stats) = read_mrt_with_stats(&args.mrt)?;
    let parse_elapsed = parse_start.elapsed();

    println!("  IPv4 prefixes: {}", fmt_count(entries.len() as u64));
    if parse_stats.ipv6_unicast_prefixes > 0 {
        println!(
            "  IPv6 prefixes: {} (skipped: only IPv4 unicast is replayed)",
            fmt_count(parse_stats.ipv6_unicast_prefixes)
        );
    }
    println!("  Parse time:    {:.1}s", parse_elapsed.as_secs_f64());

    if entries.is_empty() {
        return Err("MRT file contains no IPv4 unicast entries".into());
    }

    // Which prefixes a conforming receiver must keep out of its Loc-RIB, and
    // why. Compared prefix by prefix after the run: equal counts alone could
    // hide one wrongly dropped route and one wrongly installed.
    let mut expected_out: BTreeMap<String, ExpectedDrop> = BTreeMap::new();
    for e in &entries {
        if let Some(why) = classify(e, args.daemon_as) {
            expected_out.insert(prefix_of(e), why);
        }
    }
    let mut expected: BTreeMap<ExpectedDrop, u64> = BTreeMap::new();
    for why in expected_out.values() {
        *expected.entry(*why).or_default() += 1;
    }
    let expected_total = expected_out.len() as u64;
    println!(
        "  Expected to be kept out of the Loc-RIB: {}",
        fmt_count(expected_total)
    );
    println!();

    // ── 2. Wait for the daemon's management plane ─────────────────────────────
    println!("Connecting to gRPC at {}...", args.grpc);
    let mut client = wait_for_grpc(&args.grpc, Duration::from_secs(args.startup_secs)).await?;
    println!("  gRPC reachable");
    println!();

    // ── 3. Establish BGP session ──────────────────────────────────────────────
    println!(
        "Connecting to BGP peer {} as AS{} (router-id {})",
        args.peer, args.my_as, args.router_id
    );
    let mut spkr = BgpSpeaker::connect_within(
        args.peer,
        args.my_as,
        args.router_id,
        Duration::from_secs(args.startup_secs),
    )
    .await?;
    // The daemon knows this peer by the address it sees us connect from.
    let me: IpAddr = spkr.local_addr()?.ip();
    println!("  Session established (daemon sees us as {me})");

    let before = client.get_peer(me).await?;
    if before.eor_ipv4_received {
        return Err(format!(
            "the daemon already reports End-of-RIB from {me} before the table was sent; \
             restart pathvectord for a clean measurement"
        )
        .into());
    }
    let rss_before = args.daemon_pid.and_then(read_memory);
    println!();

    // ── 4. Announce all prefixes, then End-of-RIB ─────────────────────────────
    println!("Announcing {} prefixes...", fmt_count(entries.len() as u64));
    // Built before the clock starts, so the times below are sending and
    // processing only.
    let built = Instant::now();
    let batch = build_update_messages(&entries);
    let build_elapsed = built.elapsed();
    let start = Instant::now();
    let updates_sent = spkr.send_batch(&batch).await?;
    spkr.send_end_of_rib().await?;
    let send_elapsed = start.elapsed();
    let result = AnnounceResult {
        prefixes_sent: batch.prefixes,
        updates_sent,
        unique_attr_sets: batch.unique_attr_sets,
    };

    println!(
        "  Built {} UPDATEs in {:.2}s; sent them + End-of-RIB in {:.2}s",
        fmt_count(result.updates_sent),
        build_elapsed.as_secs_f64(),
        send_elapsed.as_secs_f64(),
    );
    println!();

    // ── 5. Wait for the daemon to process the End-of-RIB marker ───────────────
    println!("Waiting for the daemon to process End-of-RIB...");
    let poll = Duration::from_millis(args.poll_ms);
    let deadline = start + Duration::from_secs(args.timeout_secs);
    let state = loop {
        let st = client.get_peer(me).await?;
        if st.session_state != SessionState::Established {
            return Err(format!(
                "session went {:?} before End-of-RIB was processed — check the daemon's log",
                st.session_state
            )
            .into());
        }
        if st.eor_ipv4_received {
            break st;
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out after {}s; Adj-RIB-In holds {} of {} prefixes",
                args.timeout_secs,
                fmt_count(u64::from(st.prefixes_received)),
                fmt_count(result.prefixes_sent),
            )
            .into());
        }
        sleep(poll).await;
    };
    let processed_elapsed = start.elapsed();
    let rss_after = args.daemon_pid.and_then(read_memory);

    // After the clock: which of the sent prefixes did not reach the Loc-RIB.
    let installed = loc_rib_prefixes(&mut client).await?;
    let missing: BTreeSet<String> = entries
        .iter()
        .map(prefix_of)
        .filter(|p| !installed.contains(p))
        .collect();

    // ── 6. Report ─────────────────────────────────────────────────────────────
    let received = u64::from(state.prefixes_received);
    let accepted = u64::from(state.prefixes_accepted);
    let not_installed = result.prefixes_sent.saturating_sub(accepted);

    println!();
    println!("── Results ──────────────────────────────────────────────────────");
    println!(
        "  Send:        {:.2}s  (writing {} UPDATEs to the socket)",
        send_elapsed.as_secs_f64(),
        fmt_count(result.updates_sent),
    );
    println!(
        "  Processed:   {:.2}s  (first UPDATE written → End-of-RIB seen processed; polled every {}ms)",
        processed_elapsed.as_secs_f64(),
        args.poll_ms,
    );
    println!(
        "  Throughput:  {}/s prefixes processed",
        fmt_count(per_sec(result.prefixes_sent, processed_elapsed)),
    );
    println!(
        "  Drain lag:   {:.2}s  (daemon still processing after the last write)",
        processed_elapsed.saturating_sub(send_elapsed).as_secs_f64(),
    );
    println!(
        "  Attr sets:   {} unique ({:.1} prefixes per UPDATE)",
        fmt_count(result.unique_attr_sets as u64),
        ratio(result.prefixes_sent, result.updates_sent),
    );
    println!();
    println!("  Sent:        {}", fmt_count(result.prefixes_sent));
    println!("  Adj-RIB-In:  {}", fmt_count(received));
    println!("  Loc-RIB:     {}", fmt_count(accepted));
    println!(
        "  Not in Loc-RIB: {}  (expected {})",
        fmt_count(not_installed),
        fmt_count(expected_total)
    );
    for (why, n) in &expected {
        println!("    {:>9}  {}", fmt_count(*n), why.describe());
    }
    let wrongly_dropped: Vec<&String> = missing
        .iter()
        .filter(|p| !expected_out.contains_key(*p))
        .collect();
    let wrongly_installed: Vec<(&String, &ExpectedDrop)> = expected_out
        .iter()
        .filter(|(p, _)| !missing.contains(*p))
        .collect();
    let matched = wrongly_dropped.is_empty() && wrongly_installed.is_empty();
    if matched {
        println!("    → exactly the prefixes the RFC-derived expectation names");
    } else {
        println!(
            "    → MISMATCH: {} prefixes left out that should be installed, {} installed \
             that should be left out; check the daemon's log for its drop reasons",
            wrongly_dropped.len(),
            wrongly_installed.len()
        );
        for p in wrongly_dropped.iter().take(5) {
            println!("      left out:  {p}");
        }
        for (p, why) in wrongly_installed.iter().take(5) {
            println!("      installed: {p} ({})", why.describe());
        }
    }

    if let (Some(b), Some(a)) = (rss_before, rss_after) {
        println!();
        println!(
            "  Daemon RSS:  {} MiB → {} MiB (peak {} MiB)",
            b.rss_kib / 1024,
            a.rss_kib / 1024,
            a.peak_kib / 1024,
        );
        let grown = a.rss_kib.saturating_sub(b.rss_kib) * 1024;
        if let Some(per_route) = grown.checked_div(received) {
            println!("               ~{per_route} bytes per Adj-RIB-In route");
        }
    }

    println!("─────────────────────────────────────────────────────────────────");
    println!();

    if matched {
        Ok(())
    } else {
        Err("the daemon's Loc-RIB does not match the RFC-derived expectation".into())
    }
}

/// The destination as the management API spells a route's prefix: the
/// network address, padding bits cleared (see [`RibEntry::destination`]).
fn prefix_of(e: &RibEntry) -> String {
    e.destination()
}

/// Every prefix in the daemon's Loc-RIB, from the initial snapshot of
/// `watch_routes` (a stream; `list_all_routes` pages are slow on older
/// builds).
async fn loc_rib_prefixes(client: &mut PathvectorClient) -> Res<BTreeSet<String>> {
    let mut stream = client.watch_routes(None).await?;
    let mut prefixes = BTreeSet::new();
    while let Some(ev) = stream.next().await {
        let ev = ev?;
        match ev.event_type {
            RouteEventType::Current => prefixes.extend(ev.route.map(|r| r.prefix)),
            RouteEventType::EndInitial => return Ok(prefixes),
            _ => {}
        }
    }
    Err("watch_routes ended before its initial snapshot did".into())
}

/// Wait until the daemon answers a real RPC (`connect` alone is lazy).
async fn wait_for_grpc(url: &str, wait: Duration) -> Res<PathvectorClient> {
    let deadline = Instant::now() + wait;
    loop {
        let attempt = async {
            let mut c = PathvectorClient::connect(url.to_string())
                .map_err(|e| format!("gRPC connect failed: {e}"))?;
            c.list_peers()
                .await
                .map_err(|e| format!("gRPC list_peers failed: {e}"))?;
            Ok::<_, String>(c)
        };
        match attempt.await {
            Ok(c) => return Ok(c),
            Err(e) if Instant::now() >= deadline => return Err(e.into()),
            Err(_) => sleep(Duration::from_millis(100)).await,
        }
    }
}

/// Resident and peak resident memory of a process, from `/proc`.
struct Memory {
    rss_kib: u64,
    peak_kib: u64,
}

fn read_memory(pid: u32) -> Option<Memory> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let field = |name: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse::<u64>().ok())
    };
    Some(Memory {
        rss_kib: field("VmRSS:")?,
        peak_kib: field("VmHWM:")?,
    })
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// `a / b` as a float, 0 when `b` is 0.
#[allow(clippy::cast_precision_loss)]
fn ratio(a: u64, b: u64) -> f64 {
    if b == 0 { 0.0 } else { a as f64 / b as f64 }
}

/// Compute a per-second rate as a u64.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn per_sec(count: u64, elapsed: Duration) -> u64 {
    let secs = elapsed.as_secs_f64();
    if secs == 0.0 {
        0
    } else {
        (count as f64 / secs) as u64
    }
}

/// Format a large number with thousands separators.
fn fmt_count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    let start = s.len() % 3;
    if start > 0 {
        out.push_str(&s[..start]);
    }
    for chunk in s.as_bytes()[start..].chunks(3) {
        if !out.is_empty() {
            out.push(',');
        }
        let _ = write!(out, "{}", std::str::from_utf8(chunk).unwrap_or(""));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fmt_count_examples() {
        assert_eq!(fmt_count(0), "0");
        assert_eq!(fmt_count(999), "999");
        assert_eq!(fmt_count(1000), "1,000");
        assert_eq!(fmt_count(912_849), "912,849");
        assert_eq!(fmt_count(1_000_000), "1,000,000");
    }
}
