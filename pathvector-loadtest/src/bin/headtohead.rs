//! `headtohead` — the same full-table workload against `pathvectord`, BIRD,
//! FRR and `GoBGP`.
//!
//! Every daemon gets the same input: `--peers` simulated eBGP peers, each
//! replaying a different collector peer's view of an MRT dump (peer `i`
//! sends RIB entry `i` of every prefix that has one), all at once, followed
//! by End-of-RIB and a sentinel route (`198.18.<i>.1/32`, RFC 2544
//! benchmarking space). The clock starts when the peers start writing
//! (UPDATEs built beforehand) and stops when a poll of the daemon's own
//! table shows every sentinel: each daemon applies one peer's UPDATEs in
//! order, so by then it has taken in every route before it.
//!
//! The replayed routes keep the `AS_PATH` the collector recorded, so its first
//! AS is not the simulated peer's; FRR's default `enforce-first-as` (an
//! optional check, RFC 4271 §6.3 "MAY") would reject them all and is turned
//! off, matching the other three, which do not make the check by default.
//!
//! Configuration is matched as closely as each daemon allows: listen on
//! 127.0.0.1:1179, host networking, passive sessions, import everything,
//! export nothing, no kernel route installation, next hops resolvable
//! through the host's default route. Memory and CPU are read from the BGP
//! process (`/proc/<pid>`): `bird`, `bgpd` (FRR's zebra is reported too),
//! `gobgpd`, `pathvectord`.
//!
//! Requires Docker and the images named by `--bird-image`, `--frr-image`,
//! `--gobgp-image`; pathvectord runs from `--pathvectord-bin`. Linux only
//! (host networking, `/proc`).

use std::{
    collections::BTreeSet,
    fmt::Write as _,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    process::{ExitCode, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use clap::Parser;
use pathvector_client::{DaemonClient, PathvectorClient};
use pathvector_loadtest::peer::PeerHandle;
use pathvector_mrt::{
    mrt::RibEntry,
    read_mrt_views,
    speaker::{build_update_messages, end_of_rib_ipv4},
};
use tokio::{process::Command, time::sleep};

#[derive(Parser, Debug)]
#[command(
    name = "headtohead",
    about = "Full-table workload against pathvectord, BIRD, FRR and GoBGP"
)]
struct Args {
    /// MRT `TABLE_DUMP_V2` file (.mrt or .gz)
    #[arg(long)]
    mrt: PathBuf,

    /// Comma-separated peer counts to run, e.g. 1,4,8
    #[arg(long, default_value = "1,4,8", value_delimiter = ',')]
    peers: Vec<u8>,

    /// Runs per daemon and peer count
    #[arg(long, default_value_t = 3)]
    runs: u32,

    /// Comma-separated daemons: pathvectord,bird,frr,gobgp
    #[arg(
        long,
        default_value = "pathvectord,bird,frr,gobgp",
        value_delimiter = ','
    )]
    daemons: Vec<String>,

    #[arg(long, default_value = "target/release/pathvectord")]
    pathvectord_bin: PathBuf,
    #[arg(long, default_value = "h2h-bird:3.4.1")]
    bird_image: String,
    #[arg(long, default_value = "quay.io/frrouting/frr:10.7.1")]
    frr_image: String,
    #[arg(long, default_value = "h2h-gobgp:4.12.0")]
    gobgp_image: String,

    /// FRR only: set `bgp input-queue-limit` (default 10000 messages). With
    /// the default, FRR stops reading a peer while its input queue is full
    /// and, in these runs, took ~28 s to resume once it had drained.
    #[arg(long)]
    frr_input_queue_limit: Option<u32>,

    /// Seconds to wait for one run to converge
    #[arg(long, default_value_t = 900)]
    timeout_secs: u64,

    /// Address the daemons listen on and the peers connect to (default: the
    /// host's primary IPv4 address). Not 127.0.0.1: FRR's zebra does not
    /// track loopback addresses, and bgpd refuses a session whose local
    /// address it cannot place ("No path to specified Neighbor"). Peers still
    /// connect from 127.0.0.2.., and the traffic stays on the host.
    #[arg(long)]
    daemon_addr: Option<Ipv4Addr>,

    /// Configs, logs and results
    #[arg(long, default_value = "target/headtohead")]
    work_dir: PathBuf,
}

type Res<T> = Result<T, String>;

const DAEMON_AS: u32 = 65002;
const PORT: u16 = 1179;
const POLL: Duration = Duration::from_millis(100);

fn loader_addr(i: usize) -> Ipv4Addr {
    Ipv4Addr::new(127, 0, 0, 2 + u8::try_from(i).expect("at most 250 peers"))
}
fn loader_as(i: usize) -> u32 {
    65101 + u32::try_from(i).expect("peer index")
}
fn sentinel(i: usize) -> Ipv4Addr {
    Ipv4Addr::new(198, 18, u8::try_from(i).expect("peer index"), 1)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Pathvectord,
    Bird,
    Frr,
    Gobgp,
}

impl Kind {
    fn parse(s: &str) -> Res<Self> {
        match s {
            "pathvectord" => Ok(Self::Pathvectord),
            "bird" => Ok(Self::Bird),
            "frr" => Ok(Self::Frr),
            "gobgp" => Ok(Self::Gobgp),
            _ => Err(format!("unknown daemon {s:?}")),
        }
    }
    fn container(self) -> &'static str {
        match self {
            Self::Pathvectord => "",
            Self::Bird => "h2h-bird",
            Self::Frr => "h2h-frr",
            Self::Gobgp => "h2h-gobgp",
        }
    }
    /// The BGP process's name, as `pgrep -x` sees it.
    fn process(self) -> &'static str {
        match self {
            Self::Pathvectord => "pathvectord",
            Self::Bird => "bird",
            Self::Frr => "bgpd",
            Self::Gobgp => "gobgpd",
        }
    }
}

/// One measured run.
#[derive(Debug, Clone)]
struct Outcome {
    daemon: String,
    peers: usize,
    prefixes_sent: u64,
    converge: Duration,
    best_routes: u64,
    stable: bool,
    peak_rss_kib: u64,
    cpu_secs: f64,
    extra: String,
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(Args::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(2)
        }
    }
}

async fn run(mut args: Args) -> Res<()> {
    if args.daemon_addr.is_none() {
        args.daemon_addr = Some(host_address().await?);
    }
    println!(
        "daemons listen on {}:{PORT}",
        args.daemon_addr.unwrap_or(Ipv4Addr::LOCALHOST)
    );
    let kinds: Vec<Kind> = args
        .daemons
        .iter()
        .map(|d| Kind::parse(d))
        .collect::<Res<_>>()?;
    let max_peers = usize::from(*args.peers.iter().max().ok_or("no --peers")?);
    println!("Parsing {} …", args.mrt.display());
    let table = read_mrt_views(&args.mrt, max_peers).map_err(|e| e.to_string())?;
    let views: Vec<Vec<RibEntry>> = (0..max_peers)
        .map(|i| table.iter().filter_map(|v| v.get(i).cloned()).collect())
        .collect();
    drop(table);
    for (i, v) in views.iter().enumerate() {
        println!("  view {i}: {} prefixes", v.len());
    }
    // Built once: the same bytes for every daemon.
    let msgs: Vec<Arc<Vec<Vec<u8>>>> = views
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let mut m = build_update_messages(v).messages;
            m.push(end_of_rib_ipv4());
            m.extend(sentinel_update(i));
            Arc::new(m)
        })
        .collect();

    std::fs::create_dir_all(&args.work_dir).map_err(|e| e.to_string())?;
    let mut results = Vec::new();
    for &peers in &args.peers {
        let peers = usize::from(peers);
        for &kind in &kinds {
            for r in 0..args.runs {
                print!("▶ {kind:?} × {peers} peers, run {} … ", r + 1);
                let o = one_run(&args, kind, peers, &msgs, &views).await;
                stop(kind).await;
                match o {
                    Ok(o) => {
                        println!(
                            "{:.2}s, {} best routes{}, peak RSS {} MiB, CPU {:.1}s {}",
                            o.converge.as_secs_f64(),
                            o.best_routes,
                            if o.stable { "" } else { " (still changing)" },
                            o.peak_rss_kib / 1024,
                            o.cpu_secs,
                            o.extra
                        );
                        results.push(o);
                    }
                    Err(e) => println!("FAILED: {e}"),
                }
            }
        }
    }

    let report = render(&results);
    println!("\n{report}");
    std::fs::write(args.work_dir.join("results.md"), report).map_err(|e| e.to_string())?;
    Ok(())
}

async fn one_run(
    args: &Args,
    kind: Kind,
    peers: usize,
    msgs: &[Arc<Vec<Vec<u8>>>],
    views: &[Vec<RibEntry>],
) -> Res<Outcome> {
    stop(kind).await;
    let dir = args.work_dir.join(format!("{kind:?}").to_lowercase());
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    ensure_port_free(args.daemon_addr.unwrap_or(Ipv4Addr::LOCALHOST)).await?;
    let label = start(args, kind, peers, &dir).await?;
    let pid = wait_pid(kind).await?;
    wait_ready(kind).await?;

    let addr = args.daemon_addr.unwrap_or(Ipv4Addr::LOCALHOST);
    let bgp = SocketAddr::from((addr, PORT));
    let mut loaders = Vec::new();
    for i in 0..peers {
        loaders.push(connect_retry(i, bgp).await?);
    }
    let cpu0 = proc_cpu(pid).unwrap_or(0.0);
    let timeout = Duration::from_secs(args.timeout_secs);

    let start = Instant::now();
    let sends: Vec<_> = loaders
        .iter()
        .zip(msgs)
        .map(|(l, m)| l.send_all(Arc::clone(m), timeout))
        .collect();
    let send_all = futures::future::join_all(sends);
    tokio::pin!(send_all);
    let mut sends_done = None;
    let converge = loop {
        tokio::select! {
            r = &mut send_all, if sends_done.is_none() => {
                for x in r {
                    x.map_err(|e| format!("send: {e}"))?;
                }
                sends_done = Some(start.elapsed());
            }
            () = sleep(POLL) => {
                if sentinels_present(kind, peers).await? == peers {
                    break start.elapsed();
                }
                if start.elapsed() > timeout {
                    return Err(format!("not converged after {timeout:?}"));
                }
            }
        }
    };
    if !is_alive(pid) {
        return Err(format!(
            "the {} process (pid {pid}) is gone",
            kind.process()
        ));
    }
    let cpu = proc_cpu(pid).unwrap_or(0.0) - cpu0;
    let peak = proc_status(pid, "VmHWM:").unwrap_or(0);
    let best = best_routes(kind, peers).await?;
    sleep(Duration::from_secs(2)).await;
    let best_later = best_routes(kind, peers).await?;
    let mut extra = String::new();
    if kind == Kind::Frr
        && let Some(z) = pgrep("zebra").await
    {
        let _ = write!(
            extra,
            "(zebra peak {} MiB)",
            proc_status(z, "VmHWM:").unwrap_or(0) / 1024
        );
    }
    Ok(Outcome {
        daemon: label,
        peers,
        prefixes_sent: views[..peers].iter().map(|v| v.len() as u64).sum(),
        converge,
        best_routes: best_later,
        stable: best == best_later,
        peak_rss_kib: peak,
        cpu_secs: cpu,
        extra,
    })
}

// ── Daemon lifecycle ─────────────────────────────────────────────────────────

#[allow(clippy::too_many_lines)] // one config template per daemon
async fn start(args: &Args, kind: Kind, peers: usize, dir: &Path) -> Res<String> {
    let addr = args.daemon_addr.unwrap_or(Ipv4Addr::LOCALHOST);
    let abs = std::fs::canonicalize(dir).map_err(|e| e.to_string())?;
    let docker = |image: &str, mounts: &[(&str, &str)], cmd: &[&str]| {
        let mut c = Command::new("docker");
        c.args([
            "run",
            "-d",
            "--rm",
            "--network",
            "host",
            "--name",
            kind.container(),
        ]);
        if kind == Kind::Frr {
            // FRR's daemons refuse to start without these. `bgp no-rib` keeps
            // BGP routes out of zebra, so nothing is installed in the host's
            // tables (and nothing else is configured).
            c.args(["--cap-add", "NET_ADMIN", "--cap-add", "SYS_ADMIN"]);
        }
        for (host, guest) in mounts {
            c.arg("-v").arg(format!("{}/{host}:{guest}", abs.display()));
        }
        c.arg(image).args(cmd);
        c
    };
    match kind {
        Kind::Pathvectord => {
            let mut s = format!(
                "[daemon]\nlocal_as = {DAEMON_AS}\nbgp_id = \"10.255.255.2\"\nbgp_port = {PORT}\n\
                 grpc_port = 51200\nfib_install = false\n"
            );
            for i in 0..peers {
                let _ = write!(
                    s,
                    "\n[[peers]]\naddress = \"{}\"\nremote_as = {}\nimport_default = \"accept\"\nexport_default = \"reject\"\n",
                    loader_addr(i),
                    loader_as(i)
                );
            }
            std::fs::write(dir.join("pathvectord.toml"), s).map_err(|e| e.to_string())?;
            let log = std::fs::File::create(dir.join("daemon.log")).map_err(|e| e.to_string())?;
            let child = std::process::Command::new(&args.pathvectord_bin)
                .arg(abs.join("pathvectord.toml"))
                .stdout(Stdio::from(log.try_clone().map_err(|e| e.to_string())?))
                .stderr(Stdio::from(log))
                .spawn()
                .map_err(|e| format!("pathvectord: {e}"))?;
            // Kept so `stop` can kill *and reap* it: a killed child that is
            // never waited for stays a zombie that `pgrep` still finds.
            *PATHVECTORD.lock().expect("lock") = Some(child);
            Ok(format!("pathvectord ({})", short_git_rev()))
        }
        Kind::Bird => {
            let mut s = String::from(
                "router id 10.255.255.2;\nlog stderr { warning, error, fatal };\n\
                 protocol device { }\n\
                 # Host routes, so recursive next hops resolve via the default route; nothing exported.\n\
                 protocol kernel { ipv4 { import all; export none; }; learn; }\n\
                 template bgp loader {\n  local ADDR port 1179 as 65002;\n  multihop;\n  passive on;\n\
                 \x20 ipv4 { import all; export none; };\n}\n",
            )
            .replace("ADDR", &addr.to_string());
            for i in 0..peers {
                let _ = writeln!(
                    s,
                    "protocol bgp l{i} from loader {{ neighbor {} as {}; }}",
                    loader_addr(i),
                    loader_as(i)
                );
            }
            std::fs::write(dir.join("bird.conf"), s).map_err(|e| e.to_string())?;
            run_ok(docker(
                &args.bird_image,
                &[("bird.conf", "/etc/bird/bird.conf")],
                &[],
            ))
            .await?;
            Ok(format!(
                "BIRD {}",
                args.bird_image.rsplit(':').next().unwrap_or("?")
            ))
        }
        Kind::Frr => {
            let daemons = "bgpd=yes\nvtysh_enable=yes\nzebra_options=\"  -A 127.0.0.1 -s 90000000\"\n\
                           mgmtd_options=\"  -A 127.0.0.1\"\nbgpd_options=\"   -A 127.0.0.1 -p 1179\"\n";
            let mut s = String::from(
                "frr defaults traditional\nhostname h2h\nip nht resolve-via-default\nbgp no-rib\nINPUTQ\
                 route-map DENY deny 10\n!\n\
                 router bgp 65002\n bgp router-id 10.255.255.2\n no bgp ebgp-requires-policy\n\
                 \x20neighbor LOADERS peer-group\n neighbor LOADERS remote-as external\n\
                 \x20neighbor LOADERS passive\n neighbor LOADERS ebgp-multihop 2\n\
                 \x20no neighbor LOADERS enforce-first-as\n",
            )
            .replace(
                "INPUTQ",
                &args
                    .frr_input_queue_limit
                    .map(|n| format!("bgp input-queue-limit {n}\n"))
                    .unwrap_or_default(),
            );
            for i in 0..peers {
                let _ = writeln!(s, " neighbor {} peer-group LOADERS", loader_addr(i));
            }
            s.push_str(" address-family ipv4 unicast\n  neighbor LOADERS route-map DENY out\n exit-address-family\n!\n");
            std::fs::write(dir.join("daemons"), daemons).map_err(|e| e.to_string())?;
            std::fs::write(dir.join("frr.conf"), s).map_err(|e| e.to_string())?;
            std::fs::write(dir.join("vtysh.conf"), "service integrated-vtysh-config\n")
                .map_err(|e| e.to_string())?;
            run_ok(docker(
                &args.frr_image,
                &[
                    ("daemons", "/etc/frr/daemons"),
                    ("frr.conf", "/etc/frr/frr.conf"),
                    ("vtysh.conf", "/etc/frr/vtysh.conf"),
                ],
                &[],
            ))
            .await?;
            Ok(format!(
                "FRR {}{}",
                args.frr_image.rsplit(':').next().unwrap_or("?"),
                args.frr_input_queue_limit
                    .map(|n| format!(", input-queue-limit {n}"))
                    .unwrap_or_default()
            ))
        }
        Kind::Gobgp => {
            let mut s = format!(
                "[global.config]\n  as = {DAEMON_AS}\n  router-id = \"10.255.255.2\"\n  port = {PORT}\n\
                 \x20 local-address-list = [\"{addr}\"]\n\
                 [global.apply-policy.config]\n  default-import-policy = \"accept-route\"\n\
                 \x20 default-export-policy = \"reject-route\"\n"
            );
            for i in 0..peers {
                let _ = write!(
                    s,
                    "\n[[neighbors]]\n  [neighbors.config]\n    neighbor-address = \"{}\"\n    peer-as = {}\n\
                     \x20 [neighbors.transport.config]\n    passive-mode = true\n    local-address = \"{}\"\n\
                     \x20 [neighbors.ebgp-multihop.config]\n    enabled = true\n    multihop-ttl = 2\n",
                    loader_addr(i),
                    loader_as(i),
                    addr
                );
            }
            std::fs::write(dir.join("gobgpd.conf"), s).map_err(|e| e.to_string())?;
            run_ok(docker(
                &args.gobgp_image,
                &[("gobgpd.conf", "/etc/gobgp/gobgpd.conf")],
                &[],
            ))
            .await?;
            Ok(format!(
                "GoBGP {}",
                args.gobgp_image.rsplit(':').next().unwrap_or("?")
            ))
        }
    }
}

/// The pathvectord this harness started, if it is running.
static PATHVECTORD: std::sync::Mutex<Option<std::process::Child>> = std::sync::Mutex::new(None);

async fn stop(kind: Kind) {
    if kind == Kind::Pathvectord {
        let child = PATHVECTORD.lock().expect("lock").take();
        if let Some(mut child) = child {
            let _ = child.kill();
            let _ = child.wait();
        }
    } else {
        let _ = Command::new("docker")
            .args(["rm", "-f", kind.container()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    for _ in 0..100 {
        if pgrep(kind.process()).await.is_none() {
            return;
        }
        sleep(Duration::from_millis(100)).await;
    }
}

async fn wait_pid(kind: Kind) -> Res<u32> {
    for _ in 0..300 {
        if let Some(pid) = pgrep(kind.process()).await {
            return Ok(pid);
        }
        sleep(Duration::from_millis(100)).await;
    }
    Err(format!("no {} process appeared", kind.process()))
}

async fn wait_ready(kind: Kind) -> Res<()> {
    for _ in 0..300 {
        if best_routes(kind, 0).await.is_ok() {
            return Ok(());
        }
        sleep(Duration::from_millis(100)).await;
    }
    Err(format!("{kind:?} control interface never answered"))
}

async fn connect_retry(i: usize, bgp: SocketAddr) -> Res<PeerHandle> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match PeerHandle::connect(
            &format!("loader{i}"),
            loader_addr(i),
            bgp,
            loader_as(i),
            90,
            false,
        )
        .await
        {
            Ok(p) => return Ok(p),
            Err(e) if Instant::now() > deadline => return Err(format!("loader{i}: {e}")),
            Err(_) => sleep(Duration::from_millis(250)).await,
        }
    }
}

// ── Queries ──────────────────────────────────────────────────────────────────

/// How many of the peers' sentinel routes the daemon's table holds.
async fn sentinels_present(kind: Kind, peers: usize) -> Res<usize> {
    if kind == Kind::Pathvectord {
        let mut c =
            PathvectorClient::connect("http://127.0.0.1:51200").map_err(|e| e.to_string())?;
        let mut n = 0;
        for i in 0..peers {
            if c.get_best_route(&format!("{}/32", sentinel(i)))
                .await
                .map_err(|e| e.to_string())?
                .is_some()
            {
                n += 1;
            }
        }
        return Ok(n);
    }
    // Exact lookups of each sentinel, one `docker exec` per poll: a query
    // that walks the table (`longer-prefixes`, a `where` filter) would load
    // the daemon being measured on every poll.
    let script: String = (0..peers)
        .map(|i| {
            let p = format!("{}/32", sentinel(i));
            match kind {
                Kind::Bird => format!("birdc show route {p};"),
                Kind::Frr => format!("vtysh -c 'show bgp ipv4 unicast {p}';"),
                Kind::Gobgp => format!("gobgp global rib {p};"),
                Kind::Pathvectord => unreachable!(),
            }
        })
        .collect();
    let out = exec(kind, &["sh", "-c", &format!("{script} true")]).await?;
    let want: BTreeSet<String> = (0..peers).map(|i| sentinel(i).to_string()).collect();
    Ok(want
        .iter()
        .filter(|s| out.contains(&format!("{s}/32")))
        .count())
}

/// Best routes (one per destination) in the daemon's table.
async fn best_routes(kind: Kind, peers: usize) -> Res<u64> {
    let number_after = |text: &str, key: &str| -> Option<u64> {
        let rest = &text[text.find(key)? + key.len()..];
        rest.trim_start()
            .split(|c: char| !c.is_ascii_digit())
            .next()?
            .parse()
            .ok()
    };
    match kind {
        Kind::Pathvectord => {
            let mut c =
                PathvectorClient::connect("http://127.0.0.1:51200").map_err(|e| e.to_string())?;
            let ps = c.list_peers().await.map_err(|e| e.to_string())?;
            let _ = peers;
            Ok(ps.iter().map(|p| u64::from(p.prefixes_accepted)).sum())
        }
        Kind::Bird => {
            // "N of M routes for K networks in table master4"
            let out = exec(kind, &["birdc", "show", "route", "count"]).await?;
            let line = out
                .lines()
                .find(|l| l.contains("master4"))
                .ok_or_else(|| out.clone())?;
            number_after(line, "routes for").ok_or(out)
        }
        Kind::Frr => {
            let out = exec(kind, &["vtysh", "-c", "show bgp ipv4 unicast summary json"]).await?;
            number_after(&out, "\"ribCount\":").ok_or(out)
        }
        Kind::Gobgp => {
            let out = exec(kind, &["gobgp", "global", "rib", "summary"]).await?;
            number_after(&out, "Destination:").ok_or(out)
        }
    }
}

async fn exec(kind: Kind, cmd: &[&str]) -> Res<String> {
    let out = Command::new("docker")
        .arg("exec")
        .arg(kind.container())
        .args(cmd)
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

async fn run_ok(mut c: Command) -> Res<()> {
    let out = c.output().await.map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).into_owned())
    }
}

/// A live (not zombie) process named exactly `name`.
async fn pgrep(name: &str) -> Option<u32> {
    let out = Command::new("pgrep")
        .arg("-x")
        .arg(name)
        .output()
        .await
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .find(|pid| is_alive(*pid))
}

/// Whether `pid` exists and is not a zombie.
fn is_alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rfind(')')
            .and_then(|i| stat[i + 2..].split_whitespace().next())
            .is_some_and(|state| state != "Z")
    })
}

/// Waits until nothing listens on `addr:PORT`, so the peers cannot reach a
/// daemon left over from an earlier run instead of the one under test.
async fn ensure_port_free(addr: Ipv4Addr) -> Res<()> {
    for _ in 0..150 {
        if std::net::TcpListener::bind((addr, PORT)).is_ok() {
            return Ok(());
        }
        sleep(Duration::from_millis(100)).await;
    }
    Err(format!("{addr}:{PORT} is still in use by another process"))
}

fn proc_status(pid: u32, field: &str) -> Option<u64> {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix(field))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

#[allow(clippy::cast_precision_loss)]
fn proc_cpu(pid: u32) -> Option<f64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let f: Vec<&str> = stat[stat.rfind(')')? + 2..].split_whitespace().collect();
    let ticks: u64 = f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?;
    Some(ticks as f64 / 100.0)
}

fn short_git_rev() -> String {
    std::process::Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// The host's primary IPv4 address: the source of its route to 192.0.2.1.
async fn host_address() -> Res<Ipv4Addr> {
    let out = Command::new("ip")
        .args(["-4", "route", "get", "192.0.2.1"])
        .output()
        .await
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout);
    let src = text
        .split_whitespace()
        .skip_while(|w| *w != "src")
        .nth(1)
        .ok_or_else(|| format!("no source address in {text:?}; pass --daemon-addr"))?;
    src.parse()
        .map_err(|_| format!("bad source address {src:?}"))
}

/// ORIGIN IGP, `AS_PATH` of the peer's AS, `NEXT_HOP` 192.0.2.1 (resolvable
/// through the default route; a loopback next hop is not a host address).
fn sentinel_update(i: usize) -> Vec<Vec<u8>> {
    let mut attrs = vec![0x40, 1, 1, 0, 0x40, 2, 6, 2, 1];
    attrs.extend(loader_as(i).to_be_bytes());
    attrs.extend([0x40, 3, 4, 192, 0, 2, 1]);
    build_update_messages(&[RibEntry {
        prefix: sentinel(i),
        prefix_len: 32,
        attrs,
    }])
    .messages
}

// ── Report ───────────────────────────────────────────────────────────────────

fn render(results: &[Outcome]) -> String {
    let mut s = String::from(
        "| Daemon | Peers | Prefixes sent | Converge (median) | Runs | Best routes | Peak RSS (median) | CPU (median) |\n\
         |---|---|---|---|---|---|---|---|\n",
    );
    let mut keys: Vec<(usize, String)> = results
        .iter()
        .map(|o| (o.peers, o.daemon.clone()))
        .collect();
    keys.dedup();
    let mut seen = BTreeSet::new();
    for (peers, daemon) in keys {
        if !seen.insert((peers, daemon.clone())) {
            continue;
        }
        let rs: Vec<&Outcome> = results
            .iter()
            .filter(|o| o.peers == peers && o.daemon == daemon)
            .collect();
        let med = |mut v: Vec<f64>| {
            v.sort_by(f64::total_cmp);
            v[v.len() / 2]
        };
        #[allow(clippy::cast_precision_loss)]
        let _ = writeln!(
            s,
            "| {daemon} | {peers} | {} | {:.2} s ({:.2}–{:.2}) | {} | {}{} | {:.0} MiB | {:.1} s |",
            rs[0].prefixes_sent,
            med(rs.iter().map(|o| o.converge.as_secs_f64()).collect()),
            rs.iter()
                .map(|o| o.converge.as_secs_f64())
                .fold(f64::INFINITY, f64::min),
            rs.iter()
                .map(|o| o.converge.as_secs_f64())
                .fold(0.0, f64::max),
            rs.len(),
            rs[0].best_routes,
            if rs.iter().all(|o| o.stable) {
                ""
            } else {
                " (unstable)"
            },
            med(rs.iter().map(|o| o.peak_rss_kib as f64 / 1024.0).collect()),
            med(rs.iter().map(|o| o.cpu_secs).collect()),
        );
    }
    s
}
