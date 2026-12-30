//! `--mode reference`: the same scripted BGP events into `ironbgpd`, BIRD,
//! FRR and `GoBGP`, and what each sends on compared with the outcome the RFCs
//! fix. Differential testing of behaviour, not speed.
//!
//! - `cases`: the scenarios, each with the RFC text its expectation comes
//!   from, and the negative controls.
//! - `wire`: the UPDATEs, malformed ones included, and reading what the
//!   receiver is sent, independently of ironbgpd's codec.
//! - `verdict`: the comparison, a pure function.
//! - `daemons`: configurations and addresses.
//!
//! Each scenario gets a fresh daemon in a container of its own, linked to
//! the harness by one Docker network per speaker. So every session is one
//! hop, every next hop is on a shared subnet, and nothing listens on the
//! host. The daemons run side by side; one daemon's scenarios run in turn.

mod cases;
mod daemons;
mod verdict;
mod wire;

use std::{
    fmt::Write as _,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use cases::{Event, NAMES, RECEIVER_AS, RECEIVER_ID, SENDERS, Scenario, Sender, Speaker, Step};
use daemons::{LINKS, Link, RECEIVER};
use ironbgp_loadtest::peer::PeerHandle;
use ironbgp_session::message::{Capability, OpenMessage};
use ironbgp_types::AfiSafi;
use tokio::{process::Command, time::sleep};
use verdict::{Diff, Seen, Session, SessionWant, Verdict};
use wire::{NextHops, Route};

use crate::{
    Args, QUERY_TIMEOUT, Res,
    configs::{Kind, PORT},
    image, label, remove_container, run_container, run_ok, save_container_log, write_files,
};

/// What ironbgpd's container runs; `run` mounts the binary there.
pub const IRONBGPD_COMMAND: [&str; 2] = ["/usr/local/bin/ironbgpd", "/etc/ironbgpd.toml"];

/// How long a daemon may take to start and bring a session up.
const START: Duration = Duration::from_secs(60);
/// How long a step's outcome may take to appear. The outcomes are not
/// timed: a slower one is only reported as missing.
const STEP: Duration = Duration::from_secs(20);
/// How long an outcome must hold, once every marker has arrived, so that a
/// change still on its way is not missed.
const SETTLE: Duration = Duration::from_secs(1);
const TICK: Duration = Duration::from_millis(50);
/// Hold time offered; no scenario depends on its expiry.
const HOLD: u16 = 90;

/// One scenario's result for one daemon.
struct Row {
    scenario: Scenario,
    verdict: Verdict,
}

struct Column {
    kind: Kind,
    rows: Vec<Row>,
    /// What could not be removed afterwards.
    leftover: Option<String>,
}

/// Runs every scenario on every daemon of `kinds`, writes the report, and
/// returns whether it is clean: every control caught, every scenario run,
/// and no difference in ironbgpd. Another daemon's difference is reported
/// without failing the run.
pub async fn run(args: &Args, kinds: &[Kind]) -> Res<bool> {
    let scenarios: Vec<Scenario> = cases::all()
        .into_iter()
        .filter(|s| {
            args.scenario
                .as_ref()
                .is_none_or(|wanted| s.name.contains(wanted.as_str()))
        })
        .collect();
    if scenarios.is_empty() {
        return Err("no scenario's name contains --scenario".into());
    }
    std::fs::create_dir_all(&args.work_dir).map_err(|e| e.to_string())?;
    let builds = builds(args, kinds).await?;
    println!("{builds}");

    let columns = futures::future::join_all(
        kinds
            .iter()
            .enumerate()
            .map(|(i, &kind)| column(args, kind, i, &scenarios)),
    );
    let columns = tokio::select! {
        c = columns => c,
        _ = tokio::signal::ctrl_c() => {
            for (i, &kind) in kinds.iter().enumerate() {
                clean_up(&Site::new(kind, i)).await?;
            }
            return Err("interrupted; containers and networks removed".into());
        }
    };

    let report = render(args, &columns, &builds);
    println!("\n{report}");
    std::fs::write(args.work_dir.join("reference-results.md"), report)
        .map_err(|e| e.to_string())?;
    Ok(columns.iter().all(clean))
}

/// Whether a daemon's column leaves the run successful (see [`run`]).
fn clean(c: &Column) -> bool {
    c.leftover.is_none()
        && c.rows
            .iter()
            .all(|r| match (&r.verdict, &r.scenario.control) {
                (Verdict::NotExpressible(_), _) | (Verdict::Matches, None) => true,
                (Verdict::CouldNotRun(_), _) => false,
                (v, Some(control)) => verdict::caught(control, v),
                (Verdict::Differs(..), None) => c.kind != Kind::Ironbgpd,
            })
}

/// The container and networks of one daemon, named after this process.
struct Site {
    container: String,
    networks: [String; LINKS],
    links: [Link; LINKS],
}

impl Site {
    fn new(kind: Kind, index: usize) -> Self {
        let name = format!("h2h-ref-{}-{}", std::process::id(), kind.name());
        Self {
            networks: std::array::from_fn(|i| format!("{name}-{i}")),
            links: daemons::links(index),
            container: name,
        }
    }
}

async fn column(args: &Args, kind: Kind, index: usize, scenarios: &[Scenario]) -> Column {
    let site = Site::new(kind, index);
    let created = create_networks(&site).await;
    let mut rows = Vec::new();
    for (n, s) in scenarios.iter().enumerate() {
        let verdict = match (&created, daemons::not_expressible(kind, s.policy)) {
            (Err(e), _) => Verdict::CouldNotRun(e.clone()),
            (_, Some(why)) => Verdict::NotExpressible(why),
            _ => one(args, kind, &site, n, s)
                .await
                .unwrap_or_else(Verdict::CouldNotRun),
        };
        println!("{:<9} {}: {}", kind.name(), s.name, describe(s, &verdict));
        rows.push(Row {
            scenario: s.clone(),
            verdict,
        });
    }
    Column {
        kind,
        rows,
        leftover: clean_up(&site).await.err(),
    }
}

async fn create_networks(site: &Site) -> Res<()> {
    for (name, link) in site.networks.iter().zip(&site.links) {
        let [v4, v6] = link.subnets();
        let mut c = Command::new("docker");
        // Internal: the daemon reaches the harness and nothing else.
        c.args(["network", "create", "--internal", "--ipv6"])
            .args(["--subnet", &v4, "--subnet", &v6])
            .args(["--gateway", &link.harness_v4().to_string()])
            .args(["--gateway", &link.harness_v6().to_string()])
            .arg(name);
        run_ok(c)
            .await
            .map_err(|e| format!("network {name}: {}", e.trim()))?;
    }
    Ok(())
}

async fn remove(container: &str) -> Res<()> {
    let mut c = Command::new("docker");
    c.args(["rm", "-f", container]);
    remove_container(c, QUERY_TIMEOUT)
        .await
        .map_err(|e| format!("removing {container}: {e}"))
}

async fn clean_up(site: &Site) -> Res<()> {
    let mut result = remove(&site.container).await;
    for name in &site.networks {
        let mut c = Command::new("docker");
        c.args(["network", "rm", name]);
        if let Err(e) = run_ok(c).await
            && !e.contains("not found")
        {
            result = Err(format!("removing network {name}: {}", e.trim()));
        }
    }
    result
}

/// Starts the daemon, plays `s`, and removes the daemon again.
async fn one(args: &Args, kind: Kind, site: &Site, n: usize, s: &Scenario) -> Res<Verdict> {
    let dir = args.work_dir.join(format!("{}-{n:02}", kind.name()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    remove(&site.container).await?;

    let mut mounts = write_files(&dir, &daemons::files(kind, s, site.links))?;
    if kind == Kind::Ironbgpd {
        let to = dir.join("ironbgpd");
        std::fs::hard_link(&args.ironbgpd_bin, &to)
            .or_else(|_| std::fs::copy(&args.ironbgpd_bin, &to).map(|_| ()))
            .map_err(|e| format!("{}: {e}", args.ironbgpd_bin.display()))?;
        mounts.push(("ironbgpd", IRONBGPD_COMMAND[0]));
    }
    let mut c = Command::new("docker");
    c.args(["run", "-d", "--name", &site.container]);
    for (name, link) in site.networks.iter().zip(&site.links) {
        c.arg("--network").arg(format!(
            "name={name},ip={},ip6={}",
            link.daemon_v4(),
            link.daemon_v6()
        ));
    }
    let abs = std::fs::canonicalize(&dir).map_err(|e| e.to_string())?;
    let mut trace = format!("{}\n{}: {}\n", s.name, s.clause, s.quote);
    let outcome = match run_container(args, kind, c, &abs, &mounts).await {
        Ok(()) => play(site, s, &mut trace).await,
        Err(e) => Err(format!("docker run: {}", e.trim())),
    };
    save_container_log(&site.container, &dir).await;
    let removed = remove(&site.container).await;
    if kind == Kind::Ironbgpd {
        let _ = std::fs::remove_file(dir.join("ironbgpd"));
    }
    let _ = writeln!(trace, "\nresult: {outcome:?}");
    std::fs::write(dir.join("trace.txt"), trace).map_err(|e| e.to_string())?;
    removed?;
    outcome
}

/// Connects speaker `who` over `link`, trying again until `START` passes.
async fn connect(who: &str, speaker: Speaker, link: Link) -> Res<PeerHandle> {
    let deadline = Instant::now() + START;
    let to = SocketAddr::from((link.daemon_v4(), PORT));
    loop {
        let open = OpenMessage {
            version: 4,
            // AS_TRANS (RFC 6793 §9); every AS here fits.
            my_as: u16::try_from(speaker.asn).unwrap_or(23456),
            hold_time: HOLD,
            bgp_id: speaker.id,
            capabilities: vec![
                Capability::FourByteAsn(speaker.asn),
                Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
                Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
            ],
        };
        match PeerHandle::connect_with_open(who, link.harness_v4(), to, open).await {
            Ok(p) => return Ok(p),
            Err(e) if Instant::now() > deadline => {
                return Err(format!("session {who} not up after {START:?}: {e}"));
            }
            Err(_) => sleep(Duration::from_millis(250)).await,
        }
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().fold(String::new(), |mut s, x| {
        let _ = write!(s, "{x:02x}");
        s
    })
}

/// The scenario's speakers, and what the receiver has been sent.
struct Table<'a> {
    site: &'a Site,
    scenario: &'a Scenario,
    senders: [Option<PeerHandle>; SENDERS],
    receiver: PeerHandle,
    seen: Seen,
    trace: &'a mut String,
}

impl Table<'_> {
    async fn send(&mut self, from: Sender, message: Vec<u8>) {
        let _ = writeln!(self.trace, "{} > {}", NAMES[from], hex(&message));
        let Some(peer) = &self.senders[from] else {
            return;
        };
        // A session the daemon has ended refuses the write. That shows in
        // the session's state, which the comparison reads.
        if let Err(e) = peer.send_all(Arc::new(vec![message]), STEP).await {
            let _ = writeln!(self.trace, "{} send: {e}", NAMES[from]);
        }
    }

    fn next_hops(&self, from: Sender) -> NextHops {
        let link = self.site.links[from];
        NextHops {
            v4: link.harness_v4(),
            v6: link.harness_v6(),
        }
    }

    /// `Err`: the step could not be played.
    async fn play(&mut self, event: &Event) -> Res<()> {
        match event {
            Event::Announce {
                from,
                prefix,
                route,
                defect,
            } => {
                let m = wire::announce(&[*prefix], route, self.next_hops(*from), defect.as_ref());
                self.send(*from, m).await;
            }
            Event::AnnounceTogether {
                from,
                prefixes,
                route,
            } => {
                let m = wire::announce(prefixes, route, self.next_hops(*from), None);
                self.send(*from, m).await;
            }
            Event::Withdraw { from, prefix } => self.send(*from, wire::withdraw(*prefix)).await,
            Event::Drop(from) => {
                let _ = writeln!(self.trace, "{} closes its connection", NAMES[*from]);
                if let Some(p) = self.senders[*from].take() {
                    p.close_abruptly().await;
                }
            }
            Event::Connect(from) => {
                let p = connect(
                    NAMES[*from],
                    self.scenario.speakers[*from],
                    self.site.links[*from],
                )
                .await?;
                let _ = writeln!(self.trace, "{} is up again", NAMES[*from]);
                self.senders[*from] = Some(p);
            }
        }
        Ok(())
    }

    /// Plays a step; how its outcome differs from what must hold.
    async fn step(&mut self, n: usize, step: &Step) -> Res<Vec<Diff>> {
        let _ = writeln!(self.trace, "\nstep {}: {}", n + 1, step.what);
        for e in &step.events {
            self.play(e).await?;
        }
        for from in 0..SENDERS {
            if step.want.sessions[from] != SessionWant::Up {
                continue;
            }
            let marker = Route {
                origin: wire::IGP,
                path: vec![self.scenario.speakers[from].asn],
                med: None,
                communities: vec![],
                extra: vec![],
            };
            for p in verdict::markers(n, from) {
                let m = wire::announce(&[p], &marker, self.next_hops(from), None);
                self.send(from, m).await;
            }
        }
        let deadline = Instant::now() + STEP;
        let mut met_since = None;
        loop {
            for body in self.receiver.stats.take_updates() {
                let _ = writeln!(self.trace, "receiver < {}", hex(&body));
                self.seen.apply(&body);
            }
            let sessions = std::array::from_fn(|i| state(self.senders[i].as_ref()));
            let diffs = verdict::compare(
                n,
                &step.want,
                &self.seen,
                &sessions,
                state(Some(&self.receiver)),
            );
            if !diffs.is_empty() {
                met_since = None;
                if Instant::now() > deadline {
                    return Ok(diffs);
                }
            } else if met_since.get_or_insert_with(Instant::now).elapsed() >= SETTLE {
                return Ok(diffs);
            }
            sleep(TICK).await;
        }
    }
}

fn state(p: Option<&PeerHandle>) -> Session {
    p.map_or(
        Session {
            up: false,
            notification: None,
        },
        |p| Session {
            up: !p.stats.is_closed(),
            notification: p.stats.notification(),
        },
    )
}

async fn play(site: &Site, s: &Scenario, trace: &mut String) -> Res<Verdict> {
    let receiver = Speaker {
        asn: RECEIVER_AS,
        id: RECEIVER_ID,
    };
    // The receiver first: it is there for everything the daemon sends.
    let receiver = connect("receiver", receiver, site.links[RECEIVER]).await?;
    let mut senders = [const { None }; SENDERS];
    for (i, slot) in senders.iter_mut().enumerate() {
        *slot = Some(connect(NAMES[i], s.speakers[i], site.links[i]).await?);
    }
    let mut table = Table {
        site,
        scenario: s,
        senders,
        receiver,
        seen: Seen::default(),
        trace,
    };
    let mut failed = None;
    for (n, step) in s.steps.iter().enumerate() {
        let diffs = table.step(n, step).await?;
        if !diffs.is_empty() {
            failed = Some((n, diffs));
            break;
        }
    }
    Ok(verdict::judge(failed, s.steps.len(), &table.seen))
}

/// What ran: image IDs, and the ironbgpd binary's hash.
async fn builds(args: &Args, kinds: &[Kind]) -> Res<String> {
    let mut out = String::new();
    for &kind in kinds {
        let mut c = Command::new("docker");
        c.args(["image", "inspect", "-f", "{{.Id}}", image(args, kind)]);
        let id = output(c).await?;
        let _ = write!(
            out,
            "- {}: image {} `{id}`",
            label(args, kind),
            image(args, kind)
        );
        if kind == Kind::Ironbgpd {
            let mut c = Command::new("sha256sum");
            c.arg(&args.ironbgpd_bin);
            let sum = output(c).await?;
            let _ = write!(
                out,
                ", binary {} SHA-256 `{}`",
                args.ironbgpd_bin.display(),
                sum.split(' ').next().unwrap_or("?")
            );
        }
        out.push('\n');
    }
    Ok(out)
}

async fn output(mut c: Command) -> Res<String> {
    let out = c.output().await.map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn describe(s: &Scenario, v: &Verdict) -> String {
    match v {
        Verdict::Matches => "matches".into(),
        Verdict::CouldNotRun(e) => format!("could not run: {e}"),
        Verdict::NotExpressible(why) => format!("not run: {why}"),
        Verdict::Differs(step, diffs) => {
            let diffs: Vec<String> = diffs.iter().map(ToString::to_string).collect();
            format!(
                "differs in step {} ({}): {}",
                step + 1,
                s.steps[*step].what,
                diffs.join("; ")
            )
        }
    }
}

fn cell(r: &Row) -> &'static str {
    match (&r.verdict, &r.scenario.control) {
        (Verdict::NotExpressible(_), _) => "not run",
        (Verdict::CouldNotRun(_), _) => "**could not run**",
        (v, Some(c)) if verdict::caught(c, v) => "caught",
        (_, Some(_)) => "**MISSED**",
        (Verdict::Matches, None) => "matches",
        (Verdict::Differs(..), None) => "**differs**",
    }
}

fn render(args: &Args, columns: &[Column], builds: &str) -> String {
    let mut out = format!("# Reference scenarios\n\n{builds}\n");
    let Some(first) = columns.first() else {
        return out;
    };
    for (title, controls) in [("Scenarios", false), ("Negative controls", true)] {
        let _ = write!(out, "## {title}\n\n| Scenario | RFC |");
        for c in columns {
            let _ = write!(out, " {} |", label(args, c.kind));
        }
        let _ = writeln!(out, "\n|---|---|{}", "---|".repeat(columns.len()));
        for (i, r) in first.rows.iter().enumerate() {
            if r.scenario.control.is_some() != controls {
                continue;
            }
            let _ = write!(out, "| {} | {} |", r.scenario.name, r.scenario.clause);
            for c in columns {
                let _ = write!(out, " {} |", cell(&c.rows[i]));
            }
            out.push('\n');
        }
        out.push('\n');
    }
    for (title, controls) in [("Details", false), ("Details of the controls", true)] {
        let _ = write!(out, "## {title}\n\n");
        for c in columns {
            for r in &c.rows {
                if r.verdict != Verdict::Matches && r.scenario.control.is_some() == controls {
                    let _ = writeln!(
                        out,
                        "- {}, {}: {}",
                        label(args, c.kind),
                        r.scenario.name,
                        describe(&r.scenario, &r.verdict)
                    );
                }
            }
        }
        out.push('\n');
    }
    for c in columns {
        if let Some(e) = &c.leftover {
            let _ = writeln!(out, "- {}: left behind: {e}", label(args, c.kind));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    fn column(kind: Kind, name: &str, verdict: Verdict) -> Column {
        let scenario = cases::all().into_iter().find(|s| s.name == name).unwrap();
        Column {
            kind,
            rows: vec![Row { scenario, verdict }],
            leftover: None,
        }
    }

    const PLAIN: &str = "best path: shortest AS_PATH";
    const CONTROL: &str = "control: the withdrawal never sent";

    /// Which outcomes fail the run: ironbgpd's differences, a control that
    /// is not caught, and anything that could not run.
    #[test]
    fn only_a_trustworthy_run_without_ironbgpd_differences_is_clean() {
        let missing = |step| {
            Verdict::Differs(
                step,
                vec![Diff::Missing(wire::Prefix::new(Ipv4Addr::LOCALHOST, 32))],
            )
        };
        let caught = Verdict::Differs(
            1,
            vec![Diff::Unexpected {
                prefix: wire::Prefix::new(Ipv4Addr::LOCALHOST, 32),
                as_path: String::new(),
            }],
        );
        let failed = || Verdict::CouldNotRun("no session".into());
        for (kind, name, verdict, want, text) in [
            (Kind::Ironbgpd, PLAIN, Verdict::Matches, true, "matches"),
            (Kind::Ironbgpd, PLAIN, missing(0), false, "**differs**"),
            (Kind::Bird, PLAIN, missing(0), true, "**differs**"),
            (Kind::Bird, PLAIN, failed(), false, "**could not run**"),
            (Kind::Bird, CONTROL, caught, true, "caught"),
            (Kind::Bird, CONTROL, missing(1), false, "**MISSED**"),
            (Kind::Bird, CONTROL, Verdict::Matches, false, "**MISSED**"),
            (Kind::Bird, CONTROL, failed(), false, "**could not run**"),
        ] {
            let c = column(kind, name, verdict);
            assert_eq!(cell(&c.rows[0]), text);
            assert_eq!(clean(&c), want, "{kind:?} {name}: {text}");
        }
        let mut left = column(Kind::Bird, PLAIN, Verdict::Matches);
        left.leftover = Some("network".into());
        assert!(!clean(&left));
    }

    #[test]
    fn a_container_is_named_after_this_process() {
        let s = Site::new(Kind::Frr, 2);
        assert!(s.container.contains(&std::process::id().to_string()));
        assert_ne!(s.container, Kind::Frr.container());
        assert_eq!(s.networks[3], format!("{}-3", s.container));
    }
}
