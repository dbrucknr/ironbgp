//! One soak: write the plan, deploy, run the workload under watch, stop
//! everything in order, destroy the lab, and judge what was recorded.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::json;
use tokio::sync::watch;

use super::fault::Fault;
use super::judge::{self, Judged};
use super::logs::reviewed;
use super::model::{
    BULK_MAX, HELD, HELD_CONTROL, IN_LOAD_MAX, POOL_MAX, TOGGLE, TOGGLE_CONTROL, net,
};
use super::monitor::{METRICS, Monitor, PROCMON, watched};
use super::plan::{self, Limits, Params, Plan};
use super::records::{self as rec, End, ProcessEvent};
use super::router::{self, Router};
use super::workload::{Shared, complete_replay};
use crate::catalogue::{Category, SOAK, Suite, router_name};
use crate::evidence::{RunDir, first_line};
use crate::exec::{docker_exec, now, run};
use crate::judge::junos::Cli;
use crate::judge::router::Kind;
use crate::judge::run::junos_router_config;
use crate::lab::{Helper, Lab};
use crate::record::{self, What};
use crate::verdict::Failure;

/// `ironbgp-lab soak`'s parameters. The defaults are the 15-minute stage at
/// a million routes; `lab/soak/README.md` gives each stage's command.
#[derive(clap::Args, Clone, Debug)]
pub struct Args {
    /// The ironbgpd image to test, a release build, uniquely tagged.
    #[arg(long, env = "IRONBGP_LAB_SPEAKER_IMAGE")]
    pub speaker_image: String,
    /// The receiving router: `frr`, or `vjunos` with --router-image.
    #[arg(long, value_enum, default_value = "frr")]
    pub router: Kind,
    /// The router's image. vJunos: the tag of the one you built, which is
    /// Juniper's and never pushed or committed (lab/vjunos-judge/README.md).
    #[arg(long, env = "IRONBGP_LAB_ROUTER_IMAGE")]
    pub router_image: Option<String>,
    /// Where run directories are created; must be outside the repository.
    #[arg(long, env = "IRONBGP_LAB_OUT")]
    pub out: Option<PathBuf>,
    /// IPv4 routes of the full table, up to 4,194,304 (vJunos: 150,000).
    #[arg(long, default_value_t = 1_000_000)]
    pub routes: usize,
    /// Seconds of cycles; the one under way at the end is completed.
    #[arg(long, default_value_t = 900.0)]
    pub duration: f64,
    /// Seconds of steady single changes in each cycle.
    #[arg(long, default_value_t = 45.0)]
    pub steady: f64,
    /// Seconds of bursts in each cycle.
    #[arg(long, default_value_t = 20.0)]
    pub burst: f64,
    /// Seconds without changes in each cycle, the settling time included.
    #[arg(long, default_value_t = 30.0)]
    pub quiet: f64,
    /// Seconds from the last request to the reading of the router's table.
    #[arg(long, default_value_t = 10.0)]
    pub settle: f64,
    /// Single blocks and unblocks per second: the latency's samples.
    #[arg(long, default_value_t = 50.0)]
    pub rate: f64,
    /// Addresses the single changes take turns over.
    #[arg(long, default_value_t = 2000)]
    pub pool: usize,
    /// Send them by the urgent calls, not the single-change ones.
    #[arg(long)]
    pub urgent: bool,
    /// Routes withdrawn and announced again by each burst, taken in turn.
    #[arg(long, value_delimiter = ',', default_value = "100,1000,10000,100000")]
    pub burst_sizes: Vec<usize>,
    /// Seconds between bursts.
    #[arg(long, default_value_t = 2.0)]
    pub burst_gap: f64,
    /// Routes per request in a load or a burst.
    #[arg(long, default_value_t = 2000)]
    pub batch: usize,
    /// Send a load at no more than this many routes a second, not as fast as
    /// ironbgpd takes them. Bursts are not slowed.
    #[arg(long)]
    pub load_rate: Option<f64>,
    #[arg(long, default_value_t = 1)]
    pub seed: u64,
    /// Seconds between samples of the daemon and its process.
    #[arg(long, default_value_t = 1.0)]
    pub sample: f64,
    /// Seconds between reads of the router's session.
    #[arg(long, default_value_t = 10.0)]
    pub router_read: f64,
    /// Probes per second to each probe address.
    #[arg(long, default_value_t = 20.0)]
    pub probe_rate: f64,
    /// Seconds the toggled probe address stays blocked, then unblocked.
    #[arg(long, default_value_t = 5.0)]
    pub toggle: f64,
    /// Another p99 limit at rest, in milliseconds. The report then says the
    /// limits are not the agreed ones; so for the next two.
    #[arg(long)]
    pub rest_p99_ms: Option<f64>,
    /// Another p99 limit during a load.
    #[arg(long)]
    pub load_p99_ms: Option<f64>,
    /// Another least number of changes to take a p99 over.
    #[arg(long)]
    pub latency_samples: Option<usize>,
    /// Growth of RSS allowed between similar cycles, in percent. Only for
    /// small runs: the RSS of some 25 MiB that 20,000 routes take moves by a
    /// tenth from one cycle to the next.
    #[arg(long)]
    pub rss_growth_pct: Option<f64>,
}

impl Args {
    fn params(&self) -> Params {
        Params {
            routes: self.routes,
            duration: self.duration,
            steady: self.steady,
            burst: self.burst,
            quiet: self.quiet,
            settle: self.settle,
            rate: self.rate,
            pool: self.pool,
            urgent: self.urgent,
            burst_sizes: self.burst_sizes.clone(),
            burst_gap: self.burst_gap,
            batch: self.batch,
            seed: self.seed,
            sample: self.sample,
            router_read: self.router_read,
            probe_rate: self.probe_rate,
            toggle: self.toggle,
            in_load: IN_LOAD_MAX,
            load_rate: self.load_rate.unwrap_or(0.0),
        }
    }

    fn limits(&self) -> Limits {
        let mut l = Limits::agreed(&self.params());
        l.rest_p99_ms = self.rest_p99_ms.unwrap_or(l.rest_p99_ms);
        l.load_p99_ms = self.load_p99_ms.unwrap_or(l.load_p99_ms);
        l.latency_samples = self.latency_samples.unwrap_or(l.latency_samples);
        l.rss_growth_pct = self.rss_growth_pct.unwrap_or(l.rss_growth_pct);
        l
    }

    /// What the workload cannot be.
    ///
    /// # Errors
    ///
    /// On the first such parameter.
    pub fn check(&self) -> Result<(), String> {
        let numbers = [
            self.duration,
            self.rate,
            self.burst_gap,
            self.sample,
            self.router_read,
            self.probe_rate,
            self.toggle,
            self.settle,
        ];
        #[allow(clippy::cast_precision_loss)]
        let round = self.pool as f64 / self.rate;
        for (bad, why) in [
            (
                numbers.iter().any(|n| !n.is_finite() || *n <= 0.0),
                "durations and rates must be above 0".to_owned(),
            ),
            (
                self.load_rate.is_some_and(|r| !r.is_finite() || r < 1.0),
                "--load-rate: at least 1 route a second".into(),
            ),
            (
                !(10..=BULK_MAX).contains(&self.routes),
                format!("--routes: 10 to {BULK_MAX}"),
            ),
            (
                !(1..=POOL_MAX).contains(&self.pool) || round < 10.0,
                format!(
                    "--pool: at most {POOL_MAX}, and at least 10 s of --rate, so that an address's last change has been answered before its next"
                ),
            ),
            (
                self.quiet < 2.0 * self.settle,
                "--quiet: at least twice --settle".into(),
            ),
            (
                self.steady < 4.0 * self.toggle,
                "--steady: at least four times --toggle".into(),
            ),
            (
                self.toggle <= self.limits().traffic_secs,
                "--toggle: above the limit on a change's effect on traffic (2 s)".into(),
            ),
            (
                self.router == Kind::Vjunos && self.router_image.is_none(),
                "--router vjunos needs --router-image: the vJunos-router image you built (lab/vjunos-judge/README.md)".into(),
            ),
            (
                self.router == Kind::Vjunos && self.routes > router::JUNOS_ROUTES,
                format!(
                    "--routes: at most {} with vjunos, whose table is read as JSON",
                    router::JUNOS_ROUTES
                ),
            ),
        ] {
            if bad {
                return Err(why);
            }
        }
        Router::supported(self.router)
    }
}

/// The originated-route limit: the list and half as much again, so that
/// ironbgpd does not warn of being near it (`originated_routes_warn_percent`).
fn speaker_config(template: &str, p: &Params) -> Result<String, String> {
    let key = "@MAX_ROUTES_V4@";
    if template.matches(key).count() != 1 {
        return Err(format!("ironbgpd.toml: want one {key}"));
    }
    let most = (p.routes + p.pool + 2 + p.in_load) / 2 * 3;
    Ok(template.replace(key, &most.to_string()))
}

/// The private half of the key made for the run, in the run directory until
/// the lab is destroyed: vJunos's CLI is reached with it.
const SSH_KEY: &str = "ssh-key";

/// vJunos: makes the run's key and writes the router's configuration with it.
async fn junos_config(lab_dir: &Path, dir: &RunDir) -> Result<(), String> {
    let (from, to) = (lab_dir.join("router/vjunos.conf"), dir.path("vjunos.conf"));
    let conf = std::fs::read_to_string(&from).map_err(|e| format!("{}: {e}", from.display()))?;
    let conf = junos_router_config(&conf, &Cli::make_key(&dir.path(SSH_KEY)).await?)?;
    std::fs::write(&to, conf).map_err(|e| format!("{}: {e}", to.display()))
}

/// What the optional dashboard scrapes (`lab/soak/dashboard.clab.yml`): the
/// same two endpoints as the sampler.
fn dashboard_targets(speaker: &str) -> String {
    format!(
        "global:\n  scrape_interval: 1s\n  scrape_timeout: 900ms\nscrape_configs:\n\
         \x20 - job_name: ironbgpd\n    static_configs:\n\
         \x20     - targets: [\"{speaker}:{METRICS}\"]\n        labels: {{node: speaker}}\n\
         \x20 - job_name: procmon\n    static_configs:\n\
         \x20     - targets: [\"{speaker}:{PROCMON}\"]\n        labels: {{node: speaker}}\n"
    )
}

async fn facts(a: &Args, repo: &Path) -> serde_json::Value {
    let repo = repo.display().to_string();
    let image = |name: String| async move {
        first_line("docker", &["inspect", "-f", "{{.Id}}", &name]).await
    };
    let mut facts = json!({
        "revision of the harness": first_line("git", &["-C", &repo, "describe", "--always", "--dirty", "--abbrev=40", "--exclude=*"]).await,
        "ironbgpd image": format!("{} {}", a.speaker_image, image(a.speaker_image.clone()).await),
        "kernel": first_line("uname", &["-sr"]).await,
        "processors": first_line("nproc", &["--all"]).await,
        "memory": first_line("grep", &["MemTotal", "/proc/meminfo"]).await,
    });
    if let Some(i) = &a.router_image {
        facts["router image"] = format!("{i} {}", image(i.clone()).await).into();
    }
    facts
}

/// Runs one soak and judges it.
///
/// # Errors
///
/// When it could not be set up. A run that began is judged, whatever
/// happened to it.
pub async fn soak(
    a: &Args,
    repo: &Path,
    fault: Option<Fault>,
) -> Result<(Judged, PathBuf), String> {
    a.check()?;
    let out = a
        .out
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join("ironbgp-lab"));
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let name = format!("ironbgp-soak-{}-{}", now() as u64, std::process::id());
    let lab_dir = repo.join("lab/soak");
    let topology = lab_dir.join(router::topology(a.router));
    let mut dir = RunDir::create(&out.join(&name), repo)?;
    for d in ["state", "logs", "tables", "capture", "probes"] {
        let path = dir.path(d);
        std::fs::create_dir(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        // The router writes its tables as its own user.
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o777))
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    let params = a.params();
    let disk = plan::disk(&params, router::table_route(a.router));
    let expected: u64 = disk.iter().map(|d| d.bytes).sum();
    let plan = Plan {
        schema: plan::SCHEMA.into(),
        started: now(),
        limits: a.limits(),
        fault: fault.map(Fault::name),
        disk,
        disk_limit: 2 * expected + (64 << 20),
        facts: facts(a, repo).await,
        params,
    };
    let text =
        |rel: &str| std::fs::read_to_string(lab_dir.join(rel)).map_err(|e| format!("{rel}: {e}"));
    let list = text(rec::REVIEWED)?;
    let reviewed = reviewed(&list)?;
    dir.write(rec::REVIEWED, &list);
    let config = speaker_config(&text("speaker/ironbgpd.toml")?, &plan.params)?;
    dir.write("ironbgpd.toml", config);
    let mut lab = Lab::new(
        name.clone(),
        topology.clone(),
        environment(a, &name, &dir.root, fault == Some(Fault::LogLoss)),
    );
    dir.write(
        "prometheus.yml",
        dashboard_targets(&lab.container(router::speaker_node(a.router))),
    );
    dir.write_json(rec::PLAN, &plan);
    dir.write(
        "report.md",
        format!("{}\n## Result: not judged yet\n", judge::render_plan(&plan)),
    );
    if let Some(e) = dir.write_errors.first() {
        return Err(e.clone());
    }
    // Found out now: a run that could not have a record is not started.
    let what = what(a, &plan, &name);
    let identity = record::identify(repo, &topology, &a.speaker_image, what).await?;
    dir.write_json(record::IDENTITY, &identity);
    free_space(&dir.root, plan.disk_limit).await?;
    if a.router == Kind::Vjunos {
        junos_config(&lab_dir, &dir).await?;
    }
    eprintln!("soak: run directory {}", dir.root.display());

    let plan = Arc::new(plan);
    let ended = deployed(&mut lab, &dir, &plan, a.router, fault, reviewed).await;
    let destroyed = lab.destroy().await;
    // Of no use once the router is gone; there is none with FRR.
    let _ = std::fs::remove_file(dir.path(SSH_KEY));
    if let Err(e) = &ended {
        // No end.json: the judge reports a run that did not get to its end.
        eprintln!("soak: {e}");
        dir.write("error.txt", e);
    }
    let root = dir.root.clone();
    let (judged, root) = tokio::task::spawn_blocking(move || {
        let j = judge::judge(&root);
        (j, root)
    })
    .await
    .map_err(|e| e.to_string())?;
    let judged = judged?;
    dir.write_json("report.json", &judged);
    dir.write("report.md", judge::render(&plan, &judged));
    if let Some(e) = dir.write_errors.first() {
        return Err(e.clone());
    }
    destroyed?;
    record::finish(&root, repo).await.map_err(|e| {
        format!(
            "{e}\nThe run is judged ({}); once the cause is gone, make its record with \
             `ironbgp-lab record --dir {}`",
            root.join("report.md").display(),
            root.display()
        )
    })?;
    Ok((judged, root))
}

/// The version of the soak's workload: raised when a cycle does something
/// else.
const SCENARIO_VERSION: u32 = 1;

/// What the run's evidence record says about it.
fn what(a: &Args, plan: &Plan, run: &str) -> What {
    let p = &plan.params;
    let other_limits = if plan.limits == Limits::agreed(p) {
        vec![]
    } else {
        vec!["not the agreed ones (plan.json)".to_owned()]
    };
    What {
        run: run.to_owned(),
        category: Category::SustainedLoad,
        suite: Suite::Soak,
        scenario: SOAK.into(),
        scenario_version: SCENARIO_VERSION,
        implementation: router_name(a.router).into(),
        workload: format!("{} routes for {} s", p.routes, p.duration),
        seed: Some(p.seed),
        parameters: json!(p),
        control: plan.fault.clone(),
        other_limits,
    }
}

/// What a record needs from the lab while it is up.
async fn describe(lab: &Lab, router: &Router, dir: &RunDir) -> Result<(), String> {
    let images = record::node_images(lab).await?;
    let mut dir = RunDir::existing(&dir.root);
    dir.write_json(record::IMAGES, &images);
    dir.write(record::ROUTER_VERSION, router.version().await?);
    dir.write_errors.first().cloned().map_or(Ok(()), Err)
}

/// What the topology file reads. `stall` is the log-loss fault's.
fn environment(a: &Args, name: &str, run: &Path, stall: bool) -> Vec<(String, String)> {
    let run = run.display().to_string();
    let mut env = [
        ("IRONBGP_LAB_NAME", name),
        ("IRONBGP_LAB_SPEAKER_IMAGE", &a.speaker_image),
        ("IRONBGP_SOAK_RUN", &run),
        ("CLAB_LABDIR_BASE", &run),
        (
            "IRONBGP_LAB_RUST_LOG",
            if stall { "ironbgpd=debug" } else { "info" },
        ),
        ("IRONBGP_SOAK_STALL_LOG", if stall { "1" } else { "" }),
    ]
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .to_vec();
    if let Some(i) = &a.router_image {
        env.push(("IRONBGP_LAB_ROUTER_IMAGE".to_owned(), i.clone()));
    }
    env
}

async fn free_space(dir: &Path, want: u64) -> Result<(), String> {
    let o = run(
        "df",
        &["-B1", "--output=avail", &dir.display().to_string()],
        Duration::from_secs(10),
    )
    .await?;
    match o.stdout.lines().last().and_then(|l| l.trim().parse().ok()) {
        Some(free) if want < free => Ok(()),
        free => Err(format!(
            "the run may take {want} bytes of disk; free: {free:?}"
        )),
    }
}

async fn signalled() -> String {
    let term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate());
    let Ok(mut term) = term else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => "SIGINT".to_owned(),
        _ = term.recv() => "SIGTERM".to_owned(),
    }
}

/// vJunos: waits until the router forwards from the source to the sink. The
/// session can be up before it does, and the probes must be seen to arrive
/// before the first block.
async fn path_open(source: &str) -> Result<(), String> {
    let give_up = now() + 60.0;
    let to = HELD_CONTROL.to_string();
    let ping = ["ping", "-c", "1", "-W", "1", &to];
    while let Err(e) = docker_exec(source, &ping, Duration::from_secs(10)).await {
        if now() > give_up {
            return Err(format!("no path through the router in 60 s: {e}"));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Ok(())
}

/// Deploys the lab, runs the workload and stops everything in order, so that
/// `end.json` is the last record written.
#[allow(clippy::too_many_lines)]
async fn deployed(
    lab: &mut Lab,
    dir: &RunDir,
    plan: &Arc<Plan>,
    kind: Kind,
    fault: Option<Fault>,
    reviewed: Vec<super::logs::Reviewed>,
) -> Result<(), String> {
    let (stop, stopped) = watch::channel(None);
    let stop = Arc::new(stop);
    let on_signal = {
        let stop = stop.clone();
        tokio::spawn(async move {
            let s = signalled().await;
            stop.send_replace(Some(s));
        })
    };
    lab.deploy().await?;
    let ip = lab.mgmt_ipv4(router::speaker_node(kind)).await?;
    let junos = match kind {
        Kind::Vjunos => Some(Cli::new(lab.mgmt_ipv4("router").await?, dir.path(SSH_KEY))),
        _ => None,
    };
    let router = Arc::new(Router::new(lab.container("router"), junos));
    let (done, pause) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let shared = Arc::new(Shared::new(
        plan.clone(),
        fault,
        dir.root.clone(),
        ip.clone(),
        router.clone(),
        stopped,
        pause.clone(),
    )?);
    let mut client = shared.client()?;
    complete_replay(&mut client).await?;
    let within = router::starts_within(kind);
    let give_up = now() + within;
    while let Err(e) = router.ready().await {
        if now() > give_up {
            return Err(format!(
                "the session was not established in {within} s: {e}"
            ));
        }
        if let Some(why) = stop.borrow().clone() {
            return Err(format!("stopped before the session was up: {why}"));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    if kind == Kind::Vjunos {
        path_open(&lab.container("source")).await?;
    }

    describe(lab, &router, dir).await?;

    let rate = plan.params.probe_rate.to_string();
    let to: Vec<String> = [HELD, HELD_CONTROL, TOGGLE, TOGGLE_CONTROL]
        .iter()
        .map(ToString::to_string)
        .chain((0..plan.params.in_load).map(|i| net(rec::Set::InLoad, i).addr.to_string()))
        .collect();
    let probe = "/lab/probe.py";
    let mut sink = Helper::start(
        "sink",
        &lab.container("sink"),
        "probe.py sink",
        &["python3", probe, "sink"],
        &dir.path(rec::RECV),
    )?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut args = vec!["python3", probe, "send", "--rate", &rate];
    args.extend(to.iter().map(String::as_str));
    let mut source = Helper::start(
        "source",
        &lab.container("source"),
        "probe.py send",
        &args,
        &dir.path(rec::SENT),
    )?;
    // Some probes first, so that the block is seen to take effect.
    tokio::time::sleep(Duration::from_secs(1)).await;
    shared.hold(true).await?;

    let mut nodes = vec![
        "speaker",
        "procmon",
        "heartbeat",
        "router",
        "capture",
        "source",
        "sink",
    ];
    if !nodes.contains(&router::speaker_node(kind)) {
        nodes.push(router::speaker_node(kind));
    }
    let monitor = Arc::new(Monitor {
        plan: plan.clone(),
        dir: dir.root.clone(),
        ip,
        router,
        containers: nodes.into_iter().map(|n| lab.container(n)).collect(),
        reviewed,
        stop: stop.clone(),
        done: done.clone(),
        pause,
        reading: std::sync::Mutex::default(),
    });
    let tasks = [
        tokio::spawn(watched("samples", stop.clone(), monitor.clone().samples())),
        tokio::spawn(watched("router reads", stop, monitor.clone().reads())),
    ];
    tokio::time::sleep(Duration::from_secs_f64(2.0 * plan.params.sample)).await;
    let from = now();
    let (cycles, why) = shared.run().await;
    if let Some(why) = &why {
        monitor.evidence(99, &format!("stopped: {why}")).await;
    }
    let until = now();
    done.store(true, Ordering::Relaxed);
    let mut problems = Vec::new();
    for task in tasks {
        if let Err(e) = task.await.unwrap_or_else(|e| Err(e.to_string())) {
            problems.push(e);
        }
    }
    monitor.evidence_read().await;
    on_signal.abort();
    // The probes go on until the fate of those around the last unblock is
    // final, which takes a probe received that long after it. Then the
    // daemon, then the capture.
    tokio::time::sleep(Duration::from_secs_f64(judge::SETTLE + 1.0)).await;
    for h in [&mut source, &mut sink] {
        if let Err(e) = h.stop().await {
            problems.push(e);
        }
    }
    if let Err(e) = stop_speaker(&lab.container("speaker"), &dir.root).await {
        problems.push(e);
    }
    if let Err(e) = stop_capture(&lab.container("capture"), &dir.root).await {
        problems.push(e);
    }
    let end = End {
        from,
        until,
        cycles,
        stopped: why.or_else(|| problems.first().cloned()),
    };
    let text = serde_json::to_vec(&end).map_err(|e| e.to_string())?;
    std::fs::write(dir.path(rec::END), text).map_err(|e| format!("{}: {e}", rec::END))
}

/// SIGTERM, and up to 30 s for the entrypoint to record the exit.
async fn stop_speaker(container: &str, dir: &Path) -> Result<(), String> {
    // Already gone under `kill-daemon`: the judge sees the early exit.
    let script = "kill -TERM $(cat /tmp/ironbgpd.pid) || true";
    docker_exec(container, &["sh", "-c", script], Duration::from_secs(20)).await?;
    for _ in 0..150 {
        let ev = rec::read::<ProcessEvent>(dir, rec::PROCESS)?;
        if ev.iter().any(|e| e.event == "exit") {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err("ironbgpd did not exit within 30 s of SIGTERM".into())
}

/// Stops tcpdump and waits for the drop counts it prints last.
async fn stop_capture(container: &str, dir: &Path) -> Result<(), String> {
    let script = "pkill -TERM tcpdump || true";
    docker_exec(container, &["sh", "-c", script], Duration::from_secs(20)).await?;
    for _ in 0..50 {
        let text = std::fs::read_to_string(dir.join(rec::TCPDUMP)).unwrap_or_default();
        if judge::tcpdump_drops(&text).is_some() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err("tcpdump did not stop within 10 s".into())
}

/// Prints how a run ended.
pub fn summary(j: &Judged, dir: &Path) {
    println!(
        "soak: {} ({})",
        match (j.passed, j.incomplete) {
            (_, true) => "INCOMPLETE",
            (true, _) => "PASS",
            _ => "FAIL",
        },
        dir.join("report.md").display()
    );
    for f in &j.findings {
        if let Some(p) = &f.problem {
            println!("  {} {}: {p}", f.verdict, f.what);
        }
    }
}

/// What is wrong with a control's outcome: it must fail its own verdict, and
/// no other but those the fault really breaks too. A run that never got as far
/// as its end record fails everything, and shows nothing.
///
/// # Errors
///
/// When it does not.
pub fn control(fault: Fault, failures: &[Failure], dir: &Path) -> Result<(), String> {
    rec::read_one::<End>(dir, rec::END).map_err(|e| format!("the run did not end: {e}"))?;
    let failed: BTreeSet<&str> = failures.iter().filter_map(Failure::assertion).collect();
    if !failed.contains(&fault.must_fail()) {
        return Err(format!(
            "{} did not fail; failed: {failed:?}",
            fault.must_fail()
        ));
    }
    let other: Vec<&&str> = failed
        .iter()
        .filter(|f| **f != fault.must_fail() && !fault.may_fail().contains(f))
        .collect();
    if other.is_empty() {
        Ok(())
    } else {
        Err(format!("failed besides: {other:?}"))
    }
}

/// A run that must pass, if `baseline`, then one per fault, each of which must fail its
/// verdict. Returns whether all did.
///
/// # Errors
///
/// When a run could not be set up.
pub async fn controls(
    a: &Args,
    repo: &Path,
    faults: &[Fault],
    baseline: bool,
) -> Result<bool, String> {
    let (mut ok, mut rows) = (true, Vec::new());
    if baseline {
        let (base, dir) = soak(a, repo, None).await?;
        summary(&base, &dir);
        ok = base.passed;
        rows.push(format!(
            "baseline: {} ({})",
            if ok { "passed" } else { "WRONG: did not pass" },
            dir.display()
        ));
    } else {
        rows.push("baseline: not run".to_owned());
    }
    for f in faults {
        let (j, dir) = soak(a, repo, Some(*f)).await?;
        summary(&j, &dir);
        let outcome = control(*f, &j.failures, &dir);
        ok &= outcome.is_ok();
        rows.push(format!(
            "{}: {} ({})",
            f.name(),
            outcome.map_or_else(
                |e| format!("WRONG: {e}"),
                |()| format!("failed {} as it must", f.must_fail())
            ),
            dir.display()
        ));
    }
    println!("\nControls:");
    for r in &rows {
        println!("  {r}");
    }
    Ok(ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(clap::Parser)]
    struct Cli {
        #[command(flatten)]
        a: Args,
    }

    fn args(more: &[&str]) -> Args {
        let mut all = vec!["x", "--speaker-image", "i"];
        all.extend(more);
        <Cli as clap::Parser>::parse_from(all).a
    }

    #[test]
    fn the_defaults_can_run_by_the_agreed_limits() {
        let a = args(&[]);
        a.check().unwrap();
        assert_eq!(a.limits(), Limits::agreed(&a.params()));
        assert_ne!(args(&["--rest-p99-ms", "200"]).limits(), a.limits());
    }

    #[test]
    fn a_workload_that_could_not_be_judged_is_refused() {
        for bad in [
            ["--rate", "0"],
            ["--routes", "5000000"],
            ["--pool", "100"],
            ["--quiet", "15"],
            ["--toggle", "2"],
            ["--steady", "10"],
            ["--router", "xrd"],
        ] {
            assert!(args(&bad).check().is_err(), "{bad:?}");
        }
    }

    /// vJunos: with an image, and no more routes than its table can be read
    /// at.
    #[test]
    fn a_vjunos_run_needs_its_image_and_a_table_that_can_be_read() {
        let with = |routes: &str, image: Option<&str>| {
            let mut a = args(&["--router", "vjunos", "--routes", routes]);
            // Not what the environment may hold.
            a.router_image = image.map(str::to_owned);
            a.check()
        };
        with("100000", Some("i")).unwrap();
        with("150000", Some("i")).unwrap();
        assert!(with("150001", Some("i")).unwrap_err().contains("--routes"));
        assert!(with("100000", None).unwrap_err().contains("--router-image"));
    }

    #[test]
    fn the_run_key_goes_into_the_junos_configuration() {
        let conf = include_str!("../../../../lab/soak/router/vjunos.conf");
        let out = junos_router_config(conf, "ssh-ed25519 AAAAtest lab").unwrap();
        assert!(out.contains("ssh-ed25519 \"ssh-ed25519 AAAAtest lab\";"));
    }

    #[test]
    fn a_control_must_have_run_and_fail_its_own_verdict() {
        let failed = |ids: &[&str]| -> Vec<Failure> {
            let one = |id: &&str| Failure::Failed {
                id: (*id).to_owned(),
                reason: String::new(),
            };
            ids.iter().map(one).collect()
        };
        let dir = std::env::temp_dir().join(format!("soak-control-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fault = Fault::RemoveAtRouter;
        assert!(control(fault, &failed(&[judge::ROUTES]), &dir).is_err());
        let end = r#"{"from": 1, "until": 2, "cycles": 1, "stopped": null}"#;
        std::fs::write(dir.join(rec::END), end).unwrap();
        for (ids, good) in [
            (&[judge::ROUTES][..], true),
            (&[judge::ROUTES, judge::LATENCY], true),
            (&[judge::ROUTES, judge::MEMORY], false),
            (&[judge::LATENCY], false),
            (&[], false),
        ] {
            assert_eq!(control(fault, &failed(ids), &dir).is_ok(), good, "{ids:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_route_limit_fits_the_whole_list() {
        let p = args(&["--routes", "100", "--pool", "500"]).params();
        let c = speaker_config("a = @MAX_ROUTES_V4@\n", &p).unwrap();
        assert_eq!(c, "a = 915\n");
        assert!(speaker_config("a = 1\n", &p).is_err());
        let lab = include_str!("../../../../lab/soak/speaker/ironbgpd.toml");
        let c = speaker_config(lab, &p).unwrap();
        assert!(c.contains("max_originated_routes_v4     = 915\n"), "{c}");
    }

    #[test]
    fn the_reviewed_list_can_be_read() {
        let list = include_str!("../../../../lab/soak/reviewed-log-types.tsv");
        assert!(!reviewed(list).unwrap().is_empty());
    }
}
