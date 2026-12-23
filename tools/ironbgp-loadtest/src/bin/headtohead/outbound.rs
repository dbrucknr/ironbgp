//! `--mode outbound`: how long each daemon takes to send a full table of N
//! originated routes to one BIRD receiver.
//!
//! Per run: the sender starts with no session up and is given the N routes
//! in its own way (its gRPC API, `ExaBGP`'s process API, or static
//! configuration); once its own table holds all N (`ExaBGP` keeps none to
//! read), the receiver starts and connects. The receiver's log, written with
//! microsecond times (`debug { states, events, packets }`), gives the
//! session's establishment, the first UPDATE and End-of-RIB; polls of its
//! protocol give the moment it holds all N, which ends the send; its table,
//! read once after that, must be exactly the N prefixes sent. End-of-RIB is
//! recorded where the sender sends it, not required. The verdicts rest on
//! the receiver, never on the sender's own account.
//!
//! The routes are `capacity`'s base set (`tools/ironbgp-stress/src/shared/
//! workload.rs`): one /24 in 32 from 128.0.0.0 up, the rest /32 host routes
//! from 16.0.0.0 up, ORIGIN IGP, next hop the sender itself.

use std::{
    fmt::Write as _,
    net::Ipv4Addr,
    path::Path,
    time::{Duration, Instant},
};

use ironbgp_client::IronbgpClient;
use tokio::{
    process::Command,
    time::{Instant as TInstant, sleep, timeout_at},
};

use crate::{
    Args, Cooling, POLL, QUERY_TIMEOUT, Res, bounded,
    configs::{DAEMON_AS, File, Kind, PORT, file},
    cool_down, ensure_port_free, exec_in, exited, label, proc_cpu, proc_status, remove_container,
    run_ok, save_container_log, start_process, stop, table_size, wait_pids, wait_ready_until,
    workload::{Afi, base_prefix_of, cidr},
    write_files,
};

/// The receiver: BIRD, connecting from this address and port.
pub const RECEIVER_ADDR: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);
pub const RECEIVER_PORT: u16 = 1180;
/// Private (RFC 6996).
pub const RECEIVER_AS: u32 = 65101;
pub const RECEIVER_CONTAINER: &str = "h2h-receiver";
/// The next hop originated routes are given; every sender rewrites it to
/// itself toward eBGP (RFC 5737 documentation space).
pub const ORIGINATED_NEXT_HOP: &str = "192.0.2.1";

/// The first `n` prefixes of `capacity`'s base set, as `a.b.c.d/len`.
pub fn prefixes(n: u32) -> Vec<String> {
    (0..n).map(|i| cidr(base_prefix_of(Afi::Ipv4, i))).collect()
}

/// How the sender is given its routes, as the report and HEADTOHEAD.md say.
pub fn loading(kind: Kind) -> &'static str {
    match kind {
        Kind::Ironbgpd => "gRPC OriginateRoutes",
        Kind::Gobgp | Kind::Rustybgp => "gRPC AddPathStream",
        Kind::Exabgp => "process API (announce route)",
        Kind::Bird => "static config (protocol static)",
        Kind::Frr | Kind::Openbgpd => "static config (network)",
        Kind::Holo => unreachable!("Holo does not run outbound"),
    }
}

/// The sender's files: one eBGP session to the receiver, passive (the
/// receiver connects), export everything, import nothing; and for the
/// daemons loaded by configuration, every route.
pub fn sender_files(kind: Kind, addr: Ipv4Addr, routes: &[String]) -> Vec<File> {
    let (rx, rx_as) = (RECEIVER_ADDR, RECEIVER_AS);
    match kind {
        Kind::Ironbgpd => vec![file(
            "ironbgpd.toml",
            None,
            format!(
                "[daemon]\nlocal_as = {DAEMON_AS}\nbgp_id = \"10.255.255.2\"\nbgp_port = {PORT}\n\
                 grpc_port = 51200\nfib_install = false\n\n\
                 [[peers]]\naddress = \"{rx}\"\nremote_as = {rx_as}\n\
                 import_default = \"reject\"\nexport_default = \"accept\"\n"
            ),
        )],
        Kind::Bird => bird_sender(addr, routes),
        Kind::Frr => frr_sender(routes),
        Kind::Gobgp | Kind::Rustybgp => vec![file(
            "gobgpd.conf",
            Some("/etc/gobgp/gobgpd.conf"),
            format!(
                "[global.config]\n  as = {DAEMON_AS}\n  router-id = \"10.255.255.2\"\n  port = {PORT}\n\
                 \x20 local-address-list = [\"{addr}\"]\n\
                 [global.apply-policy.config]\n  default-export-policy = \"accept-route\"\n\n\
                 [[neighbors]]\n  [neighbors.config]\n    neighbor-address = \"{rx}\"\n    peer-as = {rx_as}\n\
                 \x20 [neighbors.transport.config]\n    passive-mode = true\n    local-address = \"{addr}\"\n\
                 \x20 [neighbors.ebgp-multihop.config]\n    enabled = true\n    multihop-ttl = 2\n"
            ),
        )],
        Kind::Openbgpd => {
            let mut c = format!(
                "AS {DAEMON_AS}\nrouter-id 10.255.255.2\nlisten on {addr} port {PORT}\nfib-update no\n\n"
            );
            for p in routes {
                let _ = writeln!(c, "network {p}");
            }
            let _ = write!(
                c,
                "\nneighbor {rx} {{\n\tremote-as {rx_as}\n\tpassive\n\tmultihop 2\n}}\n\n\
                 allow to any\n"
            );
            vec![file("bgpd.conf", Some("/etc/bgpd.conf"), c)]
        }
        Kind::Exabgp => exabgp_sender(addr, routes),
        Kind::Holo => unreachable!("Holo does not run outbound"),
    }
}

/// BIRD: every route a `blackhole` static route, the simplest BIRD exports
/// without a real next hop.
fn bird_sender(addr: Ipv4Addr, routes: &[String]) -> Vec<File> {
    let (rx, rx_as) = (RECEIVER_ADDR, RECEIVER_AS);
    let mut c = String::from(
        "router id 10.255.255.2;\nlog stderr { warning, error, fatal };\n\
         protocol device { }\n\
         protocol static originated {\n  ipv4;\n",
    );
    for p in routes {
        let _ = writeln!(c, "  route {p} blackhole;");
    }
    let _ = write!(
        c,
        "}}\nprotocol bgp receiver {{\n  local {addr} port {PORT} as {DAEMON_AS};\n\
         \x20 neighbor {rx} as {rx_as};\n  multihop;\n  passive on;\n\
         \x20 ipv4 {{ import none; export all; }};\n}}\n"
    );
    vec![file("bird.conf", Some("/etc/bird/bird.conf"), c)]
}

/// FRR: one `network` per route; `no bgp network import-check`, since by
/// default FRR announces a `network` only if its RIB holds the prefix.
fn frr_sender(routes: &[String]) -> Vec<File> {
    let (rx, rx_as) = (RECEIVER_ADDR, RECEIVER_AS);
    let daemons = "bgpd=yes\nvtysh_enable=yes\nzebra_options=\"  -A 127.0.0.1 -s 90000000\"\n\
                   mgmtd_options=\"  -A 127.0.0.1\"\nbgpd_options=\"   -A 127.0.0.1 -p 1179\"\n";
    let mut c = format!(
        "frr defaults traditional\nhostname h2h\nbgp no-rib\n!\n\
         router bgp {DAEMON_AS}\n bgp router-id 10.255.255.2\n no bgp ebgp-requires-policy\n\
         \x20no bgp network import-check\n\
         \x20neighbor {rx} remote-as {rx_as}\n neighbor {rx} passive\n neighbor {rx} ebgp-multihop 2\n\
         \x20address-family ipv4 unicast\n"
    );
    for p in routes {
        let _ = writeln!(c, "  network {p}");
    }
    c.push_str(" exit-address-family\n!\n");
    vec![
        file("daemons", Some("/etc/frr/daemons"), daemons.into()),
        file("frr.conf", Some("/etc/frr/frr.conf"), c),
        file(
            "vtysh.conf",
            Some("/etc/frr/vtysh.conf"),
            "service integrated-vtysh-config\n".into(),
        ),
    ]
}

/// `ExaBGP`: a helper process writes one `announce route` line per route.
fn exabgp_sender(addr: Ipv4Addr, routes: &[String]) -> Vec<File> {
    let (rx, rx_as) = (RECEIVER_ADDR, RECEIVER_AS);
    let conf = format!(
        "process loader {{\n  run /etc/exabgp/announce.sh;\n  encoder text;\n}}\n\n\
         neighbor {rx} {{\n  router-id 10.255.255.2;\n  local-address {addr};\n\
         \x20 local-as {DAEMON_AS};\n  peer-as {rx_as};\n  passive true;\n\
         \x20 family {{\n    ipv4 unicast;\n  }}\n  api {{\n    processes [ loader ];\n  }}\n}}\n"
    );
    let mut lines = String::new();
    for p in routes {
        let _ = writeln!(lines, "announce route {p} next-hop self");
    }
    vec![
        file("exabgp.conf", Some("/etc/exabgp/exabgp.conf"), conf),
        file("routes.txt", Some("/etc/exabgp/routes.txt"), lines),
        // Writes every route to ExaBGP once, then stays (ExaBGP
        // restarts a process that exits).
        file(
            "announce.sh",
            Some("/etc/exabgp/announce.sh"),
            "#!/bin/sh\ncat /etc/exabgp/routes.txt\nexec sleep 2147483647\n".into(),
        ),
    ]
}

/// `ExaBGP`'s environment: listen where the others do, and no
/// acknowledgement per command on the process's input, which `announce.sh`
/// does not read. Its log at warnings, as `BIRD's`.
pub const EXABGP_ENV: [&str; 4] = [
    "exabgp_tcp_port=1179",
    "exabgp_api_ack=false",
    "exabgp_log_level=WARNING",
    "exabgp_daemon_daemonize=false",
];

/// The receiver's BIRD configuration: connect to the sender at `addr`,
/// import everything, export nothing, and log each session event and each
/// End-of-RIB with microsecond epoch times. `debug { packets }` logs one line
/// per BGP message except UPDATEs, which BIRD rate-limits (`rl_rcv_update`),
/// so the log stays small whatever the table size.
pub fn receiver_config(addr: Ipv4Addr) -> String {
    format!(
        "router id 10.255.255.11;\ntimeformat log \"%s.%6f\";\nlog stderr all;\n\
         protocol device {{ }}\n\
         # Host routes, so the next hop resolves; nothing exported.\n\
         protocol kernel {{ ipv4 {{ import all; export none; }}; learn; }}\n\
         protocol bgp dut {{\n  debug {{ states, events, packets }};\n\
         \x20 local {RECEIVER_ADDR} port {RECEIVER_PORT} as {RECEIVER_AS};\n\
         \x20 neighbor {addr} port {PORT} as {DAEMON_AS};\n  multihop;\n\
         \x20 connect delay time 1;\n  connect retry time 5;\n  error wait time 1, 10;\n\
         \x20 ipv4 {{ import all; export none; }};\n}}\n"
    )
}

/// What the receiver's log shows, in seconds since the epoch.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ReceiverLog {
    pub established: Option<f64>,
    /// The first UPDATE after the session came up.
    pub first_update: Option<f64>,
    pub end_of_rib: Option<f64>,
    /// The session ended after it came up: why, as BIRD logged it.
    pub closed: Option<String>,
}

/// Reads a log of [`receiver_config`]: lines `bird: <secs.micros> [<thread>]
/// <<class>> dut: <text>`. Only the first session counts; a second one is
/// reported through `closed`.
pub fn parse_receiver_log(log: &str) -> ReceiverLog {
    let mut r = ReceiverLog::default();
    let mut cause: Option<&str> = None;
    for line in log.lines() {
        let Some((head, text)) = line.split_once(" dut: ") else {
            continue;
        };
        let Some(at) = head
            .strip_prefix("bird: ")
            .and_then(|h| h.split_whitespace().next())
            .and_then(|t| t.parse::<f64>().ok())
        else {
            continue;
        };
        if text == "BGP session established" {
            if r.established.is_some() {
                r.closed
                    .get_or_insert_with(|| "a second session came up".into());
            }
            r.established.get_or_insert(at);
        } else if r.established.is_none() || r.closed.is_some() {
        } else if text.starts_with("Got UPDATE") {
            r.first_update.get_or_insert(at);
        } else if text.starts_with("Got END-OF-RIB") {
            r.end_of_rib.get_or_insert(at);
        } else if text == "BGP session closed" || text.starts_with("State changed to stop") {
            r.closed = Some(cause.unwrap_or("no cause logged").to_string());
        } else if ["Received: ", "Error: ", "Connection "]
            .iter()
            .any(|c| text.starts_with(c))
        {
            cause = Some(text);
        }
    }
    r
}

/// One poll of the receiver's protocol, stamped with the wall clock when it
/// was launched and when it returned, so it compares with the log's times.
#[derive(Debug, Clone, PartialEq)]
pub struct Poll {
    pub at: f64,
    pub done: f64,
    pub state: String,
    pub imported: u64,
}

/// Reads `birdc show protocols all dut`: the BGP state and the routes
/// imported ("Routes: N imported, ...").
pub fn parse_protocol(out: &str) -> (String, u64) {
    let mut state = "?".to_string();
    let mut imported = 0;
    for line in out.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("BGP state:") {
            state = rest.trim().to_string();
        } else if let Some(rest) = t.strip_prefix("Routes:") {
            imported = rest
                .split_whitespace()
                .next()
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
        }
    }
    (state, imported)
}

/// Where the receiver stands after `polls`.
#[derive(Debug, PartialEq)]
pub enum Step {
    Waiting,
    /// It holds exactly `n`: the index of the first poll that showed it.
    Full(usize),
    Failed(String),
}

/// Judges the polls so far: a session that came up and then left
/// Established, or more routes than were sent, fails the run.
pub fn step(n: u64, polls: &[Poll]) -> Step {
    let mut up = false;
    for (i, p) in polls.iter().enumerate() {
        if p.state == "Established" {
            up = true;
        } else if up {
            return Step::Failed(format!(
                "the receiver's session left Established ({}) with {} of {n} routes",
                p.state, p.imported
            ));
        }
        if p.imported > n {
            return Step::Failed(format!(
                "the receiver holds {} routes, more than the {n} sent",
                p.imported
            ));
        }
        if up && p.imported == n {
            return Step::Full(i);
        }
    }
    Step::Waiting
}

/// The measured times of one send, in seconds. A send ends when the
/// receiver holds every prefix; End-of-RIB is recorded where the sender
/// sends it, and does not decide the run.
#[derive(Debug, Clone, PartialEq)]
pub struct SendTimes {
    /// Session established (receiver's log) to the return of the first
    /// poll that showed all N: an upper bound, within one poll. The
    /// headline figure.
    pub to_full: f64,
    /// First UPDATE (receiver's log) to the same poll.
    pub first_to_full: f64,
    /// Session established to End-of-RIB (receiver's log), if it came.
    pub to_eor: Option<f64>,
    /// End-of-RIB came before the last route: a poll launched after it
    /// still showed fewer than N.
    pub eor_early: bool,
}

/// The times of a send that ended with poll `full` showing all N, or why
/// it cannot count: the session ended, or the log shows no session or no
/// UPDATE.
pub fn times(n: u64, polls: &[Poll], full: usize, log: &ReceiverLog) -> Result<SendTimes, String> {
    if let Some(why) = &log.closed {
        return Err(format!("the receiver's session ended: {why}"));
    }
    let est = log
        .established
        .ok_or("the receiver's log shows no session established")?;
    let first = log
        .first_update
        .ok_or("the receiver's log shows no UPDATE")?;
    let done = polls[full].done;
    Ok(SendTimes {
        to_full: done - est,
        first_to_full: done - first,
        to_eor: log.end_of_rib.map(|eor| eor - est),
        eor_early: log
            .end_of_rib
            .is_some_and(|eor| polls[..full].iter().any(|p| p.at > eor && p.imported < n)),
    })
}

/// Reads `birdc show route protocol dut` (one network per line, first
/// word, "Table master4:" and the banner aside) into prefixes.
pub fn parse_routes(out: &str) -> std::collections::BTreeSet<String> {
    out.lines()
        .filter_map(|l| l.split_whitespace().next())
        .filter(|w| w.contains('/') && w.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .map(str::to_string)
        .collect()
}

/// Why a receiver whose table is `got` does not hold exactly the prefixes
/// sent, if it does not: a count can match while a prefix is missing and
/// another one is there in its place.
pub fn wrong_prefixes(sent: &[String], got: &std::collections::BTreeSet<String>) -> Option<String> {
    let missing: Vec<&String> = sent.iter().filter(|p| !got.contains(*p)).collect();
    let sent_set: std::collections::BTreeSet<&String> = sent.iter().collect();
    let extra: Vec<&String> = got.iter().filter(|p| !sent_set.contains(p)).collect();
    if missing.is_empty() && extra.is_empty() {
        return None;
    }
    let show = |v: &[&String]| {
        v.iter()
            .take(3)
            .map(|p| p.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    Some(format!(
        "the receiver's table is not the {} prefixes sent: {} missing ({}), {} not sent ({})",
        sent.len(),
        missing.len(),
        show(&missing),
        extra.len(),
        show(&extra)
    ))
}

// ── Runs ─────────────────────────────────────────────────────────────────────

/// One measured send.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub daemon: String,
    pub kind: Kind,
    pub routes: u32,
    /// From the sender's start (static configuration) or the first API call
    /// until its own table held every route; `None` for `ExaBGP`.
    pub load: Option<f64>,
    pub times: SendTimes,
    pub peak_rss_kib: u64,
    pub cpu_load: f64,
    pub cpu_send: f64,
}

/// One send that produced no measurement.
#[derive(Debug, Clone)]
pub struct Failure {
    pub daemon: String,
    pub routes: u32,
    pub run: u32,
    pub error: String,
}

/// Runs every daemon at every table size; `Ok(false)` if any run failed.
pub async fn run(args: &Args, kinds: &[Kind], idle_c: Option<f64>, power: String) -> Res<bool> {
    std::fs::create_dir_all(&args.work_dir).map_err(|e| e.to_string())?;
    let mut results = Vec::new();
    let mut failures = Vec::new();
    for &n in &args.routes {
        let routes = prefixes(n);
        for &kind in kinds {
            for r in 0..args.runs {
                let start_temp_c = cool_down(args, idle_c).await;
                print!(
                    "▶ {kind:?} sends {n} routes, run {}{} … ",
                    r + 1,
                    start_temp_c
                        .map(|t| format!(" (CPU {t:.0} °C)"))
                        .unwrap_or_default()
                );
                let o = one_send(args, kind, n, &routes, r + 1).await;
                let o = match (o, stop(kind).await, remove_receiver().await) {
                    (o, Ok(()), Ok(())) => o,
                    (Ok(_), Err(c), _) | (Ok(_), _, Err(c)) => Err(format!("cleanup: {c}")),
                    (Err(e), Err(c), _) | (Err(e), _, Err(c)) => {
                        Err(format!("{}; cleanup: {c}", e.trim()))
                    }
                };
                match o {
                    Ok(o) => {
                        println!(
                            "{:.2}s to all routes, End-of-RIB {}{}, load {}, peak RSS {} MiB, CPU load {:.2}s, send {:.2}s",
                            o.times.to_full,
                            o.times
                                .to_eor
                                .map_or("not sent".into(), |t| format!("at {t:.2}s")),
                            if o.times.eor_early {
                                " (before the last route)"
                            } else {
                                ""
                            },
                            o.load.map_or("—".into(), |l| format!("{l:.2}s")),
                            o.peak_rss_kib / 1024,
                            o.cpu_load,
                            o.cpu_send
                        );
                        results.push(o);
                    }
                    Err(e) => {
                        let e = e.trim().to_string();
                        println!("FAILED: {e}");
                        failures.push(Failure {
                            daemon: label(args, kind),
                            routes: n,
                            run: r + 1,
                            error: e,
                        });
                    }
                }
            }
        }
    }
    let cooling = Cooling {
        min_secs: args.cooldown_secs,
        max_secs: args.cooldown_max_secs,
        idle_c,
        power,
    };
    let report = render(&results, &failures, args.runs, &cooling);
    println!("\n{report}");
    std::fs::write(args.work_dir.join("outbound-results.md"), report).map_err(|e| e.to_string())?;
    if !failures.is_empty() {
        eprintln!(
            "error: {} of {} runs failed; see the report",
            failures.len(),
            failures.len() + results.len()
        );
    }
    Ok(failures.is_empty())
}

async fn one_send(args: &Args, kind: Kind, n: u32, routes: &[String], run: u32) -> Res<Outcome> {
    stop(kind).await?;
    remove_receiver().await?;
    let dir = args
        .work_dir
        .join(format!("out-{kind:?}-{n}-run{run}").to_lowercase());
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let addr = args.daemon_addr.unwrap_or(Ipv4Addr::LOCALHOST);
    ensure_port_free(addr, PORT).await?;
    // The files (every route, for the senders loaded by configuration) are
    // the harness's work: the load starts when the sender does.
    let at = dir.as_path();
    let started = prepare_then_start(
        || write_files(at, &sender_files(kind, addr, routes)),
        |mounts| async move { start_process(args, kind, at, &mounts).await },
    )
    .await?;
    let r = send(args, kind, n, routes, &dir, started).await;
    if kind != Kind::Ironbgpd {
        save_container_log(kind, &dir).await;
    }
    if let Ok(log) = receiver_log().await {
        let _ = std::fs::write(dir.join("receiver.log"), log);
    }
    r
}

async fn send(
    args: &Args,
    kind: Kind,
    n: u32,
    routes: &[String],
    dir: &Path,
    started: Instant,
) -> Res<Outcome> {
    let addr = args.daemon_addr.unwrap_or(Ipv4Addr::LOCALHOST);
    let timeout = Duration::from_secs(args.timeout_secs);
    if kind != Kind::Exabgp {
        // A sender loaded by configuration answers only once it has read
        // every route: it has the whole load deadline, not a fixed wait.
        wait_ready_until(kind, tokio::time::Instant::from_std(started + timeout)).await?;
    }
    let pids = wait_pids(kind, kind.process()).await?;
    let cpu = |pids: &[u32]| -> f64 { pids.iter().map(|&p| proc_cpu(p).unwrap_or(0.0)).sum() };
    let cpu0 = load_cpu_baseline(kind, cpu(&pids));

    // Load: the API calls, or the static configuration, until the sender's
    // own table holds every route. A stalled call fails at the deadline.
    let load_from = match kind {
        Kind::Ironbgpd => {
            let t = Instant::now();
            within(t + timeout, originate_ironbgpd(routes, args.batch)).await?;
            Some(t)
        }
        Kind::Gobgp | Kind::Rustybgp => {
            let t = Instant::now();
            within(t + timeout, add_paths(routes, args.batch)).await?;
            Some(t)
        }
        Kind::Bird | Kind::Frr | Kind::Openbgpd => Some(started),
        Kind::Exabgp => None,
        Kind::Holo => return Err("Holo does not run outbound".into()),
    };
    if let Some(from) = load_from {
        wait_sender_table(kind, u64::from(n), from + timeout, &pids).await?;
    }
    let load = load_from.map(|t| t.elapsed().as_secs_f64());
    let cpu1 = cpu(&pids);

    // Send: the receiver connects; polls until it holds every route.
    start_receiver(args, addr, dir).await?;
    let deadline = TInstant::now() + timeout;
    let (polls, full) = poll_receiver(
        u64::from(n),
        deadline,
        || async {
            let out = exec_in(
                RECEIVER_CONTAINER,
                &["birdc", "show", "protocols", "all", "dut"],
            )
            .await
            .unwrap_or_default();
            parse_protocol(&out)
        },
        || exited(kind, &pids),
    )
    .await?;
    let cpu2 = cpu(&pids);
    let peak = pids
        .iter()
        .map(|&p| proc_status(p, "VmHWM:").unwrap_or(0))
        .sum();
    // Every prefix, not only the count: read once, after the timing.
    let table = exec_in(
        RECEIVER_CONTAINER,
        &["birdc", "show", "route", "protocol", "dut"],
    )
    .await?;
    if let Some(e) = wrong_prefixes(routes, &parse_routes(&table)) {
        return Err(e);
    }
    let log = wait_end_of_rib().await;
    // After End-of-RIB (or its wait): the count must still be exactly N on
    // an Established session, so a transient N with a surplus after it
    // fails.
    let out = exec_in(
        RECEIVER_CONTAINER,
        &["birdc", "show", "protocols", "all", "dut"],
    )
    .await?;
    let (state, imported) = parse_protocol(&out);
    settled(u64::from(n), &state, imported)?;
    let times = times(u64::from(n), &polls, full, &log)?;
    if let Some(e) = exited(kind, &pids) {
        return Err(e);
    }
    Ok(Outcome {
        daemon: label(args, kind),
        kind,
        routes: n,
        load,
        times,
        peak_rss_kib: peak,
        cpu_load: cpu1 - cpu0,
        cpu_send: cpu2 - cpu1,
    })
}

/// Runs `prepare`, then `start`, and returns the moment between the two:
/// where a sender's load, and its deadline, begin.
async fn prepare_then_start<T, Fut>(
    prepare: impl FnOnce() -> Res<T>,
    start: impl FnOnce(T) -> Fut,
) -> Res<Instant>
where
    Fut: Future<Output = Res<()>>,
{
    let prepared = prepare()?;
    let started = Instant::now();
    start(prepared).await?;
    Ok(started)
}

/// The CPU a sender's load is measured from: for one loaded by
/// configuration, its process start (0 s), since it parses its
/// configuration and loads every route before it answers; for one loaded
/// over its API, the CPU `sampled` just before the first call.
fn load_cpu_baseline(kind: Kind, sampled: f64) -> f64 {
    match kind {
        Kind::Bird | Kind::Frr | Kind::Openbgpd => 0.0,
        _ => sampled,
    }
}

/// `fut`, failed if it has not finished by `deadline`.
async fn within(deadline: Instant, fut: impl Future<Output = Res<()>>) -> Res<()> {
    tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), fut)
        .await
        .map_err(|_| {
            "the sender's API did not finish loading the routes by the deadline".to_string()
        })?
}

/// The receiver after End-of-RIB: still Established with exactly `n`
/// routes.
fn settled(n: u64, state: &str, imported: u64) -> Res<()> {
    if state != "Established" {
        return Err(format!(
            "after End-of-RIB the receiver's session is {state}, with {imported} of {n} routes"
        ));
    }
    if imported != n {
        return Err(format!(
            "after End-of-RIB the receiver holds {imported} routes, not the {n} sent"
        ));
    }
    Ok(())
}

/// How long a receiver that holds every route is given to log End-of-RIB,
/// which is recorded but not required.
const EOR_WAIT: Duration = Duration::from_secs(5);

/// The receiver's log, read again until it shows End-of-RIB or an ended
/// session, for at most [`EOR_WAIT`].
async fn wait_end_of_rib() -> ReceiverLog {
    let until = Instant::now() + EOR_WAIT;
    loop {
        let log = parse_receiver_log(&receiver_log().await.unwrap_or_default());
        if log.end_of_rib.is_some() || log.closed.is_some() || Instant::now() > until {
            return log;
        }
        sleep(Duration::from_millis(500)).await;
    }
}

/// Seconds since the epoch: the receiver's log is stamped on this clock.
fn wall() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Polls the sender's own table until it holds exactly `n` routes.
async fn wait_sender_table(kind: Kind, n: u64, deadline: Instant, pids: &[u32]) -> Res<()> {
    wait_table(
        n,
        TInstant::from_std(deadline),
        || async {
            if kind == Kind::Ironbgpd {
                ironbgpd_originated().await
            } else {
                table_size(kind).await
            }
        },
        || exited(kind, pids),
    )
    .await
}

/// Polls the receiver until [`step`] finds it holding every route. Each
/// poll is bounded by `deadline`, and an answer that comes back after it
/// does not count: the send has then taken longer than the deadline.
async fn poll_receiver<P, Fut>(
    n: u64,
    deadline: TInstant,
    mut poll: P,
    exited: impl Fn() -> Option<String>,
) -> Res<(Vec<Poll>, usize)>
where
    P: FnMut() -> Fut,
    Fut: Future<Output = (String, u64)>,
{
    let mut polls: Vec<Poll> = Vec::new();
    loop {
        if let Some(e) = exited() {
            return Err(e);
        }
        let at = wall();
        let answer = timeout_at(deadline, poll()).await;
        if TInstant::now() >= deadline {
            let have = match (&answer, polls.last()) {
                (Ok((_, imported)), _) => *imported,
                (Err(_), Some(p)) => p.imported,
                (Err(_), None) => 0,
            };
            return Err(format!(
                "not sent by the deadline: the receiver holds {have} of {n} routes"
            ));
        }
        let Ok((state, imported)) = answer else {
            unreachable!("a poll cut off by the deadline is past it");
        };
        polls.push(Poll {
            at,
            done: wall(),
            state,
            imported,
        });
        match step(n, &polls) {
            Step::Waiting => sleep(POLL).await,
            Step::Full(i) => return Ok((polls, i)),
            Step::Failed(e) => return Err(e),
        }
    }
}

/// Polls the sender's own table until it holds exactly `n` routes, each
/// query bounded by `deadline`; a count that comes back after it does not
/// count.
async fn wait_table<Q, Fut>(
    n: u64,
    deadline: TInstant,
    mut query: Q,
    exited: impl Fn() -> Option<String>,
) -> Res<()>
where
    Q: FnMut() -> Fut,
    Fut: Future<Output = Res<u64>>,
{
    let mut have = None;
    loop {
        if let Some(e) = exited() {
            return Err(e);
        }
        let size = timeout_at(deadline, query()).await;
        if TInstant::now() >= deadline {
            if let Ok(Ok(h)) = size {
                have = Some(h);
            }
            return Err(format!(
                "the sender's table holds {} of {n} routes at the deadline",
                have.map_or("?".into(), |h: u64| h.to_string())
            ));
        }
        let Ok(size) = size else {
            unreachable!("a query cut off by the deadline is past it");
        };
        match size {
            Ok(h) if h == n => return Ok(()),
            Ok(h) if h > n => {
                return Err(format!(
                    "the sender's table holds {h} routes, more than {n}"
                ));
            }
            Ok(h) => have = Some(h),
            Err(_) => {}
        }
        sleep(POLL).await;
    }
}

async fn ironbgpd_originated() -> Res<u64> {
    let mut c = IronbgpClient::connect("http://127.0.0.1:51200").map_err(|e| e.to_string())?;
    let routes = bounded(c.list_originated_routes())
        .await?
        .map_err(|e| e.to_string())?;
    Ok(routes.len() as u64)
}

/// ironbgpd: `OriginateRoutes`, `batch` routes per call; each call must
/// accept every route it carries.
async fn originate_ironbgpd(routes: &[String], batch: usize) -> Res<()> {
    use ironbgp_client::types::{NextHopRequirement, Origin, OriginateRouteParams};
    let mut c = IronbgpClient::connect("http://127.0.0.1:51200").map_err(|e| e.to_string())?;
    for chunk in routes.chunks(batch) {
        let params = chunk
            .iter()
            .map(|p| OriginateRouteParams {
                prefix: p.clone(),
                next_hop: ORIGINATED_NEXT_HOP.into(),
                origin: Origin::Igp,
                communities: vec![],
                large_communities: vec![],
                extended_communities: vec![],
                local_pref: None,
                med: None,
                // Rewritten to the session's own address toward eBGP, as
                // every other sender does.
                next_hop_requirement: NextHopRequirement::ExportPolicy,
            })
            .collect();
        let n = c
            .originate_routes(params)
            .await
            .map_err(|e| format!("OriginateRoutes: {e}"))?
            .count;
        if n as usize != chunk.len() {
            return Err(format!("OriginateRoutes accepted {n} of {}", chunk.len()));
        }
    }
    Ok(())
}

/// `GoBGP` and `RustyBGP`: `AddPathStream`, `batch` paths per message, as
/// `capacity` loads `GoBGP`.
async fn add_paths(routes: &[String], batch: usize) -> Res<()> {
    use crate::gobgp_api::{
        AddPathStreamRequest, AsPathAttribute, Attribute, Family, IpAddressPrefix,
        NextHopAttribute, Nlri, OriginAttribute, Path as GoPath, attribute::Attr,
        go_bgp_service_client::GoBgpServiceClient, nlri::Nlri as NlriOneof,
    };
    let path = |p: &String| -> Res<GoPath> {
        let (prefix, len) = p.split_once('/').ok_or("prefix without length")?;
        Ok(GoPath {
            nlri: Some(Nlri {
                nlri: Some(NlriOneof::Prefix(IpAddressPrefix {
                    prefix_len: len.parse().map_err(|_| "bad prefix length")?,
                    prefix: prefix.into(),
                })),
            }),
            pattrs: vec![
                Attribute {
                    attr: Some(Attr::Origin(OriginAttribute { origin: 0 })),
                },
                Attribute {
                    attr: Some(Attr::AsPath(AsPathAttribute { segments: vec![] })),
                },
                Attribute {
                    attr: Some(Attr::NextHop(NextHopAttribute {
                        next_hop: ORIGINATED_NEXT_HOP.into(),
                    })),
                },
            ],
            family: Some(Family { afi: 1, safi: 1 }),
            ..Default::default()
        })
    };
    let msgs = routes
        .chunks(batch)
        .map(|chunk| {
            Ok(AddPathStreamRequest {
                table_type: 1,
                vrf_id: String::new(),
                paths: chunk.iter().map(path).collect::<Res<_>>()?,
            })
        })
        .collect::<Res<Vec<_>>>()?;
    let mut c = GoBgpServiceClient::connect("http://127.0.0.1:50051")
        .await
        .map_err(|e| format!("GoBGP API: {e}"))?
        .max_decoding_message_size(usize::MAX);
    c.add_path_stream(tokio_stream::iter(msgs))
        .await
        .map(|_| ())
        .map_err(|e| format!("AddPathStream: {e}"))
}

async fn start_receiver(args: &Args, addr: Ipv4Addr, dir: &Path) -> Res<()> {
    let conf = dir.join("receiver.conf");
    std::fs::write(&conf, receiver_config(addr)).map_err(|e| e.to_string())?;
    let conf = std::fs::canonicalize(conf).map_err(|e| e.to_string())?;
    let mut c = Command::new("docker");
    c.args([
        "run",
        "-d",
        "--network",
        "host",
        "--name",
        RECEIVER_CONTAINER,
        "-v",
    ])
    .arg(format!("{}:/etc/bird/bird.conf:ro", conf.display()))
    .arg(&args.bird_image);
    run_ok(c).await
}

async fn receiver_log() -> Res<String> {
    let out = bounded(
        Command::new("docker")
            .args(["logs", RECEIVER_CONTAINER])
            .kill_on_drop(true)
            .output(),
    )
    .await?
    .map_err(|e| e.to_string())?;
    // BIRD logs to standard error.
    let mut log = String::from_utf8_lossy(&out.stdout).into_owned();
    log.push_str(&String::from_utf8_lossy(&out.stderr));
    Ok(log)
}

async fn remove_receiver() -> Res<()> {
    let mut cmd = Command::new("docker");
    cmd.args(["rm", "-f", RECEIVER_CONTAINER]);
    remove_container(cmd, QUERY_TIMEOUT)
        .await
        .map_err(|e| format!("removing {RECEIVER_CONTAINER}: {e}"))
}

// ── Report ───────────────────────────────────────────────────────────────────

fn render(results: &[Outcome], failures: &[Failure], runs: u32, cooling: &Cooling) -> String {
    let mut s = String::from(
        "| Daemon | Loaded by | Routes | Established → all routes (median) | First UPDATE → all routes | \
         Established → End-of-RIB | Runs | Load | Peak RSS | CPU (send) | CPU (load) |\n\
         |---|---|---|---|---|---|---|---|---|---|---|\n",
    );
    let mut seen = std::collections::BTreeSet::new();
    let med = |mut v: Vec<f64>| {
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    };
    for o in results {
        if !seen.insert((o.routes, o.daemon.clone())) {
            continue;
        }
        let rs: Vec<&Outcome> = results
            .iter()
            .filter(|x| x.routes == o.routes && x.daemon == o.daemon)
            .collect();
        let full: Vec<f64> = rs.iter().map(|o| o.times.to_full).collect();
        let (lo, hi) = (
            full.iter().copied().fold(f64::INFINITY, f64::min),
            full.iter().copied().fold(0.0, f64::max),
        );
        let eors: Vec<f64> = rs.iter().filter_map(|o| o.times.to_eor).collect();
        let eor = if eors.len() < rs.len() {
            format!("not sent in {} of {} runs", rs.len() - eors.len(), rs.len())
        } else {
            format!(
                "{:.2} s{}",
                med(eors),
                if rs.iter().any(|o| o.times.eor_early) {
                    " (before the last route)"
                } else {
                    ""
                }
            )
        };
        let loads: Vec<f64> = rs.iter().filter_map(|o| o.load).collect();
        #[allow(clippy::cast_precision_loss)]
        let _ = writeln!(
            s,
            "| {} | {} | {} | {:.2} s ({lo:.2}–{hi:.2}) | {:.2} s | {eor} | {} of {runs} | {} | {:.0} MiB | {:.2} s | {:.2} s |",
            o.daemon,
            loading(o.kind),
            o.routes,
            med(full.clone()),
            med(rs.iter().map(|o| o.times.first_to_full).collect()),
            rs.len(),
            if loads.is_empty() {
                "—".to_string()
            } else {
                format!("{:.2} s", med(loads))
            },
            med(rs.iter().map(|o| o.peak_rss_kib as f64 / 1024.0).collect()),
            med(rs.iter().map(|o| o.cpu_send).collect()),
            med(rs.iter().map(|o| o.cpu_load).collect()),
        );
    }
    let _ = writeln!(s, "\nCPU power: {}.", cooling.power);
    if !failures.is_empty() {
        let _ = writeln!(
            s,
            "\n**{} failed run(s)**, not in the table above:\n",
            failures.len()
        );
        for f in failures {
            let error = f.error.split_whitespace().collect::<Vec<_>>().join(" ");
            let _ = writeln!(
                s,
                "- {} × {} routes, run {}: {error}",
                f.daemon, f.routes, f.run
            );
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(kind: Kind, name: &str, routes: &[String]) -> String {
        sender_files(kind, Ipv4Addr::new(192, 0, 2, 10), routes)
            .into_iter()
            .find(|f| f.name == name)
            .unwrap_or_else(|| panic!("{kind:?} writes no {name}"))
            .text
    }

    #[test]
    fn prefixes_are_capacitys_base_set_and_distinct() {
        let p = prefixes(64);
        assert_eq!(p[0], "16.0.0.0/32");
        assert_eq!(p[30], "16.0.0.30/32");
        assert_eq!(p[31], "128.0.0.0/24");
        assert_eq!(p[63], "128.0.1.0/24");
        let set: std::collections::BTreeSet<&String> = p.iter().collect();
        assert_eq!(set.len(), 64);
    }

    /// The daemons loaded by configuration carry every route, once; the
    /// ones loaded by API carry none.
    #[test]
    fn static_configs_carry_every_route_once() {
        let routes = prefixes(40);
        for (kind, name, form) in [
            (Kind::Bird, "bird.conf", "route {} blackhole;"),
            (Kind::Frr, "frr.conf", "network {}\n"),
            (Kind::Openbgpd, "bgpd.conf", "network {}\n"),
            (
                Kind::Exabgp,
                "routes.txt",
                "announce route {} next-hop self\n",
            ),
        ] {
            let c = text(kind, name, &routes);
            for p in &routes {
                let line = form.replace("{}", p);
                assert_eq!(c.matches(&line).count(), 1, "{kind:?}: {line:?}");
            }
        }
        for (kind, name) in [
            (Kind::Ironbgpd, "ironbgpd.toml"),
            (Kind::Gobgp, "gobgpd.conf"),
            (Kind::Rustybgp, "gobgpd.conf"),
        ] {
            let c = text(kind, name, &routes);
            assert!(
                !c.contains("16.0.0.1/32"),
                "{kind:?} is loaded over gRPC: {c}"
            );
        }
    }

    /// Every sender exports to the receiver and imports nothing, with the
    /// receiver as its only neighbour.
    #[test]
    fn every_sender_exports_to_the_receiver_only() {
        let r = prefixes(1);
        let ib = text(Kind::Ironbgpd, "ironbgpd.toml", &r);
        assert!(ib.contains("address = \"127.0.0.2\"\nremote_as = 65101\nimport_default = \"reject\"\nexport_default = \"accept\""), "{ib}");
        let bird = text(Kind::Bird, "bird.conf", &r);
        assert!(bird.contains("neighbor 127.0.0.2 as 65101;"), "{bird}");
        assert!(
            bird.contains("ipv4 { import none; export all; };"),
            "{bird}"
        );
        assert!(
            !bird.contains("protocol kernel"),
            "no host routes to export: {bird}"
        );
        let frr = text(Kind::Frr, "frr.conf", &r);
        assert!(frr.contains("no bgp network import-check"), "{frr}");
        assert!(frr.contains("neighbor 127.0.0.2 remote-as 65101"), "{frr}");
        let go = text(Kind::Gobgp, "gobgpd.conf", &r);
        assert!(
            go.contains("default-export-policy = \"accept-route\""),
            "{go}"
        );
        // GoBGP applies its global import policy to paths added over the
        // API too: a reject would discard every originated route.
        assert!(!go.contains("default-import-policy"), "{go}");
        // GoBGP runs at its defaults (no graceful restart), and RustyBGP
        // from GoBGP's file unchanged.
        assert!(!go.contains("graceful-restart"), "{go}");
        assert_eq!(text(Kind::Rustybgp, "gobgpd.conf", &r), go);
        let ob = text(Kind::Openbgpd, "bgpd.conf", &r);
        assert!(
            ob.contains("neighbor 127.0.0.2 {\n\tremote-as 65101\n\tpassive\n"),
            "{ob}"
        );
        assert!(
            ob.contains("\nallow to any\n") && !ob.contains("allow from"),
            "{ob}"
        );
        let exa = text(Kind::Exabgp, "exabgp.conf", &r);
        assert!(
            exa.contains("neighbor 127.0.0.2 {") && exa.contains("peer-as 65101;"),
            "{exa}"
        );
        assert!(
            exa.contains("passive true;") && exa.contains("processes [ loader ];"),
            "{exa}"
        );
    }

    #[test]
    fn the_receiver_connects_to_the_sender_and_logs_end_of_rib() {
        let c = receiver_config(Ipv4Addr::new(192, 0, 2, 10));
        assert!(c.contains("local 127.0.0.2 port 1180 as 65101;"), "{c}");
        assert!(c.contains("neighbor 192.0.2.10 port 1179 as 65002;"), "{c}");
        assert!(c.contains("debug { states, events, packets };"), "{c}");
        assert!(c.contains("timeformat log \"%s.%6f\";"), "{c}");
        assert!(c.contains("ipv4 { import all; export none; };"), "{c}");
    }

    /// BIRD 3.4.1's lines, as `receiver_config` makes it write them.
    const LOG: &str = "\
bird: 1766400000.000100 [0001] <TRACE> dut: Initializing
bird: 1766400001.000000 [0001] <TRACE> dut: Started
bird: 1766400001.100000 [0001] <TRACE> dut: Sending OPEN(ver=4,as=65101,hold=240,id=0a ff ff 0b)
bird: 1766400001.120000 [0001] <TRACE> dut: Got OPEN(as=65002,hold=90,id=10.255.255.2)
bird: 1766400001.200000 [0001] <TRACE> dut: BGP session established
bird: 1766400001.250000 [0001] <TRACE> dut: State changed to up
bird: 1766400001.300000 [0001] <TRACE> dut: Got UPDATE
bird: 1766400003.500000 [0001] <TRACE> dut: Got END-OF-RIB
bird: 1766400004.000000 [0001] <TRACE> dut: Got KEEPALIVE
";

    #[test]
    fn the_receiver_log_gives_each_moment() {
        let r = parse_receiver_log(LOG);
        assert_eq!(r.established, Some(1_766_400_001.2));
        assert_eq!(r.first_update, Some(1_766_400_001.3));
        assert_eq!(r.end_of_rib, Some(1_766_400_003.5));
        assert_eq!(r.closed, None);
    }

    #[test]
    fn a_session_that_ends_is_reported_with_its_cause() {
        let log = format!(
            "{LOG}bird: 1766400005.000000 [0001] <TRACE> dut: Connection closed\n\
             bird: 1766400005.000100 [0001] <TRACE> dut: BGP session closed\n"
        );
        assert_eq!(
            parse_receiver_log(&log).closed.as_deref(),
            Some("Connection closed")
        );
        let twice =
            format!("{LOG}bird: 1766400009.0 [0001] <TRACE> dut: BGP session established\n");
        assert_eq!(
            parse_receiver_log(&twice).closed.as_deref(),
            Some("a second session came up")
        );
    }

    #[test]
    fn parse_protocol_reads_state_and_imported_routes() {
        let out = "BIRD 3.4.1 ready.\nName       Proto      Table      State  Since         Info\n\
                   dut        BGP        ---        up     12:00:01.200  Established\n\
                   \x20 BGP state:          Established\n    Neighbor address: 192.0.2.10\n\
                   \x20 Channel ipv4\n    State:          UP\n\
                   \x20   Routes:         1000000 imported, 0 exported, 1000000 preferred\n";
        assert_eq!(parse_protocol(out), ("Established".into(), 1_000_000));
        assert_eq!(
            parse_protocol("Unable to connect to server control socket"),
            ("?".into(), 0)
        );
    }

    fn poll(at: f64, state: &str, imported: u64) -> Poll {
        Poll {
            at,
            done: at + 0.01,
            state: state.into(),
            imported,
        }
    }

    #[test]
    fn step_waits_then_finds_the_full_table() {
        let mut ps = vec![poll(0.0, "Connect", 0), poll(1.0, "Established", 10)];
        assert_eq!(step(100, &ps), Step::Waiting);
        ps.push(poll(2.0, "Established", 100));
        assert_eq!(step(100, &ps), Step::Full(2));
        // Not full before the session is up, whatever the count says.
        assert_eq!(step(0, &[poll(0.0, "Active", 0)]), Step::Waiting);
    }

    /// Negative controls: a dropped session and a surplus of routes fail
    /// the run instead of waiting for its deadline.
    #[test]
    fn step_fails_a_dropped_session_or_extra_routes() {
        let ps = [poll(0.0, "Established", 10), poll(1.0, "Active", 0)];
        let Step::Failed(e) = step(100, &ps) else {
            panic!()
        };
        assert!(e.contains("left Established (Active) with 0 of 100"), "{e}");
        let ps = [poll(0.0, "Established", 101)];
        let Step::Failed(e) = step(100, &ps) else {
            panic!()
        };
        assert!(e.contains("101 routes, more than the 100 sent"), "{e}");
    }

    #[test]
    fn times_come_from_the_receivers_clock() {
        let log = parse_receiver_log(LOG);
        let ps = [
            poll(1_766_400_001.0, "Connect", 0),
            poll(1_766_400_002.0, "Established", 50),
            poll(1_766_400_003.6, "Established", 100),
        ];
        let t = times(100, &ps, 2, &log).unwrap();
        assert!((t.to_full - 2.41).abs() < 1e-6, "{t:?}");
        assert!((t.first_to_full - 2.31).abs() < 1e-6, "{t:?}");
        assert!((t.to_eor.unwrap() - 2.3).abs() < 1e-6, "{t:?}");
        assert!(!t.eor_early);
        // A poll launched after End-of-RIB that still lacked routes.
        let ps = [
            poll(1_766_400_002.0, "Established", 50),
            poll(1_766_400_003.55, "Established", 99),
            poll(1_766_400_003.7, "Established", 100),
        ];
        assert!(times(100, &ps, 2, &log).unwrap().eor_early);
    }

    fn outcome(daemon: &str, kind: Kind, to_full: f64, eor: Option<bool>) -> Outcome {
        Outcome {
            daemon: daemon.into(),
            kind,
            routes: 100,
            load: (kind != Kind::Exabgp).then_some(1.5),
            times: SendTimes {
                to_full,
                first_to_full: to_full - 0.1,
                to_eor: eor.map(|_| to_full - 0.05),
                eor_early: eor == Some(true),
            },
            peak_rss_kib: 2048,
            cpu_load: 1.0,
            cpu_send: 0.5,
        }
    }

    #[test]
    fn the_report_names_the_loading_method_and_lists_failures() {
        let cooling = Cooling {
            min_secs: 30,
            max_secs: 300,
            idle_c: None,
            power: "governor performance, EPP performance".into(),
        };
        let results = [
            outcome("BIRD 3.4.1", Kind::Bird, 2.0, Some(false)),
            outcome("BIRD 3.4.1", Kind::Bird, 3.0, Some(false)),
            outcome("ExaBGP 5.0.15", Kind::Exabgp, 9.0, Some(true)),
            outcome("GoBGP 4.12.0", Kind::Gobgp, 4.0, None),
        ];
        let failures = [Failure {
            daemon: "FRR 10.7.1".into(),
            routes: 100,
            run: 1,
            error: "not sent after 60s: the receiver\nholds 99 of 100 routes".into(),
        }];
        let r = render(&results, &failures, 2, &cooling);
        let bird = r.lines().find(|l| l.starts_with("| BIRD")).unwrap();
        assert!(
            bird.contains("| static config (protocol static) | 100 | 3.00 s (2.00–3.00) |"),
            "{bird}"
        );
        assert!(bird.contains("| 2 of 2 | 1.50 s |"), "{bird}");
        let exa = r.lines().find(|l| l.starts_with("| ExaBGP")).unwrap();
        assert!(
            bird.contains("| 2.95 s | 2 of 2"),
            "End-of-RIB recorded: {bird}"
        );
        assert!(exa.contains("| 8.95 s (before the last route) |"), "{exa}");
        let go = r.lines().find(|l| l.starts_with("| GoBGP")).unwrap();
        assert!(
            go.contains("| 4.00 s (4.00–4.00) | 3.90 s | not sent in 1 of 1 runs |"),
            "{go}"
        );
        assert!(
            exa.contains("| 1 of 2 | — |"),
            "no load time for ExaBGP: {exa}"
        );
        assert!(r.contains("- FRR 10.7.1 × 100 routes, run 1: not sent after 60s: the receiver holds 99 of 100 routes"), "{r}");
    }

    /// Negative control: a table that was full at one poll but takes an
    /// extra route after it fails the run, as does a session gone down.
    #[test]
    fn an_extra_route_after_the_full_table_fails_the_run() {
        let ps = [poll(0.0, "Established", 100)];
        assert_eq!(step(100, &ps), Step::Full(0));
        let e = settled(100, "Established", 101).unwrap_err();
        assert!(e.contains("holds 101 routes, not the 100 sent"), "{e}");
        assert!(
            settled(100, "Active", 0)
                .unwrap_err()
                .contains("session is Active")
        );
        assert_eq!(settled(100, "Established", 100), Ok(()));
    }

    /// Senders loaded by configuration count their load CPU from process
    /// start, so parsing the configuration is in it; API-loaded senders
    /// from just before their first call.
    #[test]
    fn config_loaded_senders_count_load_cpu_from_process_start() {
        for kind in [Kind::Bird, Kind::Frr, Kind::Openbgpd] {
            assert!(
                load_cpu_baseline(kind, 2.5).abs() < f64::EPSILON,
                "{kind:?}"
            );
        }
        for kind in [Kind::Ironbgpd, Kind::Gobgp, Kind::Rustybgp, Kind::Exabgp] {
            assert!(
                (load_cpu_baseline(kind, 2.5) - 2.5).abs() < f64::EPSILON,
                "{kind:?}"
            );
        }
    }

    /// A sender whose API never completes a request fails at the load
    /// deadline instead of holding the run; a finished load passes.
    #[tokio::test(start_paused = true)]
    async fn a_stalled_load_call_fails_at_the_deadline() {
        let deadline = Instant::now() + Duration::from_secs(900);
        // Bounded from outside too, so a `within` that does not time out
        // fails this test instead of hanging it.
        let stalled = within(deadline, std::future::pending::<Res<()>>());
        let e = tokio::time::timeout(Duration::from_secs(1000), stalled)
            .await
            .expect("a stalled load must end at its deadline")
            .unwrap_err();
        assert!(
            e.contains("did not finish loading the routes by the deadline"),
            "{e}"
        );
        assert_eq!(within(deadline, async { Ok(()) }).await, Ok(()));
        let failed = within(deadline, async {
            Err("OriginateRoutes: refused".to_string())
        });
        assert_eq!(failed.await, Err("OriginateRoutes: refused".to_string()));
    }

    /// Negative control for the send deadline: a poll that starts before
    /// the deadline but returns the full table after it fails the run; a
    /// full table in time passes.
    #[tokio::test(start_paused = true)]
    async fn a_full_table_reported_after_the_deadline_fails_the_run() {
        let deadline = TInstant::now() + Duration::from_secs(60);
        let slow = || async {
            sleep(Duration::from_secs(90)).await;
            ("Established".to_string(), 100)
        };
        let e = poll_receiver(100, deadline, slow, || None)
            .await
            .unwrap_err();
        assert!(e.contains("not sent by the deadline"), "{e}");
        let deadline = TInstant::now() + Duration::from_secs(60);
        let quick = || async { ("Established".to_string(), 100) };
        let (polls, full) = poll_receiver(100, deadline, quick, || None).await.unwrap();
        assert_eq!((polls.len(), full), (1, 0));
    }

    /// The same for the sender's own table during the load.
    #[tokio::test(start_paused = true)]
    async fn a_sender_table_reported_full_after_the_deadline_fails() {
        let deadline = TInstant::now() + Duration::from_secs(60);
        let slow = || async {
            sleep(Duration::from_secs(90)).await;
            Ok(100)
        };
        let e = wait_table(100, deadline, slow, || None).await.unwrap_err();
        // Cut off at the deadline, the late answer never counts.
        assert!(e.contains("holds ? of 100 routes at the deadline"), "{e}");
        let deadline = TInstant::now() + Duration::from_secs(60);
        assert_eq!(
            wait_table(100, deadline, || async { Ok(100) }, || None).await,
            Ok(())
        );
    }

    /// Slow file preparation (formatting and writing N routes) is not in
    /// the load: the load starts after it, just before the sender.
    #[tokio::test]
    async fn file_preparation_is_not_counted_in_the_load() {
        let started = prepare_then_start(
            || {
                std::thread::sleep(Duration::from_millis(300));
                Ok(())
            },
            |()| async { Ok(()) },
        )
        .await
        .unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "{:?}",
            started.elapsed()
        );
        let e =
            prepare_then_start(|| Err::<(), _>("disk full".into()), |()| async { Ok(()) }).await;
        assert_eq!(e, Err("disk full".to_string()));
    }

    /// End-of-RIB is recorded, not required: a sender that never sends
    /// it (`GoBGP` without graceful restart) is timed to its last prefix. A
    /// log without the session or an UPDATE still fails.
    #[test]
    fn a_send_without_end_of_rib_counts_to_its_last_prefix() {
        let log = parse_receiver_log(&LOG.replace("Got END-OF-RIB", "Got KEEPALIVE"));
        let ps = [poll(1_766_400_003.6, "Established", 100)];
        let t = times(100, &ps, 0, &log).unwrap();
        assert_eq!(t.to_eor, None);
        assert!(!t.eor_early);
        assert!((t.to_full - 2.41).abs() < 1e-6, "{t:?}");
        let none = parse_receiver_log("");
        assert!(
            times(100, &ps, 0, &none)
                .unwrap_err()
                .contains("no session established")
        );
    }

    fn sent(n: u32) -> Vec<String> {
        prefixes(n)
    }

    /// `birdc show route protocol dut`, BIRD 3.4.1.
    #[test]
    fn parse_routes_reads_each_network() {
        let out = "BIRD 3.4.1 ready.\nTable master4:\n16.0.0.0/32          unicast [dut 12:00:01.200] * (100) [AS65002i]\n\
                   \tvia 192.0.2.10 on eth0\n128.0.0.0/24         unicast [dut 12:00:01.200] * (100) [AS65002i]\n\
                   \tvia 192.0.2.10 on eth0\n";
        let got = parse_routes(out);
        assert_eq!(
            got.into_iter().collect::<Vec<_>>(),
            vec!["128.0.0.0/24".to_string(), "16.0.0.0/32".to_string()]
        );
    }

    /// Negative control for the end of a send: a receiver missing one
    /// prefix fails the run, also when another prefix stands in its place
    /// and the count matches.
    #[test]
    fn a_receiver_missing_one_prefix_fails_the_run() {
        let routes = sent(40);
        let all: std::collections::BTreeSet<String> = routes.iter().cloned().collect();
        assert_eq!(wrong_prefixes(&routes, &all), None);
        let mut short = all.clone();
        short.remove("16.0.0.5/32");
        let e = wrong_prefixes(&routes, &short).unwrap();
        assert!(e.contains("1 missing (16.0.0.5/32), 0 not sent"), "{e}");
        let mut swapped = short;
        swapped.insert("203.0.113.0/24".into());
        let e = wrong_prefixes(&routes, &swapped).unwrap();
        assert!(
            e.contains("1 missing (16.0.0.5/32), 1 not sent (203.0.113.0/24)"),
            "{e}"
        );
        // Short by one by count: the polls never show all N, so the run
        // ends at its deadline, failed, never Full.
        let ps = [poll(0.0, "Established", 39), poll(1.0, "Established", 39)];
        assert_eq!(step(40, &ps), Step::Waiting);
    }
}
