//! One judged run: deploy `lab/frr-judge`, drive a scenario, wait for the
//! router to settle, collect both views, judge, and always tear down.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::json;

use super::bmp;
use super::checks::{self, Inputs};
use super::driver::{Driver, Mutant};
use super::junos;
use super::limit;
use super::model::{Expected, Family, Net, refused};
use super::router::{self, BmpListener, Router};
use super::scenarios::{Ctx, Scenario};
use super::wire;
use crate::catalogue::{Suite, judge_category, router_name};
use crate::evidence::{RunDir, first_line, output};
use crate::exec::{now, run, run_ok};
use crate::lab::Lab;
use crate::record::{self, What};
use crate::verdict::{AssertionResult, Outcome, Report, Verdict};

/// The pinned netshoot image of the topology, which also runs tshark.
pub const TSHARK_IMAGE: &str =
    "nicolaka/netshoot@sha256:7c6d613e96cbd29bc74f2d1d35035eeb2ec5e7b1cfbbc3277bd697bc3db7b40a";

/// Everything a run needs.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Opts {
    pub repo: PathBuf,
    pub lab_dir: PathBuf,
    pub out: PathBuf,
    pub speaker_image: String,
    /// The receiving router: FRR (`lab/frr-judge`), `XRd`
    /// (`lab/xrd-judge`) or vJunos-router (`lab/vjunos-judge`).
    pub router: router::Kind,
    /// The router's image, when the topology does not pin one (`XRd`,
    /// vJunos).
    pub router_image: Option<String>,
    /// `XRd`: prefixes per family checked one by one in BGP, RIB and CEF.
    /// vJunos: addresses per family probed through the router, with and
    /// without a block.
    pub samples: usize,
    pub scenario: Scenario,
    pub mutant: Option<Mutant>,
    /// Seconds from a request to its UPDATE on the wire: a correctness
    /// bound, generous on purpose.
    pub latency_limit: f64,
    /// The same for a withdrawal, which ironbgpd does not hold for MRAI.
    pub withdraw_limit: f64,
    pub session_timeout: f64,
    /// IPv4 routes in the load scenarios (IPv6: a quarter, at least 1).
    pub routes: usize,
    pub routes_v6: Option<usize>,
    pub batch: usize,
    pub gap: f64,
    pub soak: f64,
    pub soak_rate: f64,
    pub seed: u64,
    /// Graceful Restart with the pilot's settings on both ends
    /// (`GR_SPEAKER`, `gr_router_config`), and the Graceful Restart
    /// verdicts (`checks::Gr`).
    pub graceful_restart: bool,
    /// IPv4 routes in the restart scenarios' table, past their caps
    /// (`Scenario::takes_restart_routes`); IPv6 `routes_v6` or a quarter.
    pub restart_routes: Option<usize>,
    /// The speaker's `replay_timeout` with Graceful Restart, below
    /// `GR_RESTART_TIME`.
    pub replay_timeout: u64,
}

/// The pilot's Graceful Restart settings (#283), added to the speaker's
/// `[daemon]` section: a Restart Time of 120 s, sessions held for the
/// controller's replay (ADR-019) and End-of-RIB only after `CompleteReplay`
/// (ADR-062), `retain` stops (ADR-026), the Forwarding State bit after a
/// crash once `CompleteReplay` came before any session (ADR-073's
/// amendment, #569), and the restart marker that sets the Restart State
/// bit after any restart (#531). `fib_install = false` is already in the
/// common file. The marker is in the speaker's state directory, a
/// directory of the run on the lab's host (`speaker-state`), which outlives
/// the container: every restart in the run is a restart, `host-loss`'s
/// new container included.
pub const GR_SPEAKER: &str = "\
# Graceful Restart, the pilot's settings (ironbgp-lab judge --graceful-restart).
graceful_restart_time        = 120
replay_timeout               = 60
shutdown_mode                = \"retain\"
forwarding_state_after_crash = \"replay\"
restart_marker               = \"/var/lib/ironbgpd/restart-marker\"
planned_restart_record       = \"/var/lib/ironbgpd/planned-restart\"
";

/// `--latency-limit` and `--withdraw-limit`, unless given.
pub const LATENCY_LIMIT: f64 = 60.0;
pub const WITHDRAW_LIMIT: f64 = 10.0;

/// The Restart Time `GR_SPEAKER` sets.
pub const GR_RESTART_TIME: u64 = 120;

/// The `replay_timeout` `GR_SPEAKER` sets, in seconds, unless
/// `--replay-timeout` says otherwise: `slow-replay` replays for longer.
pub const GR_REPLAY_TIMEOUT: u64 = 60;

/// The cargo profile `image`'s ironbgpd was built with, from the binary's
/// COPY step in the image's history (`Dockerfile.ironbgpd`); "unknown" when
/// the history does not say.
async fn image_profile(image: &str) -> String {
    let args = ["history", "--no-trunc", "--format", "{{.CreatedBy}}", image];
    output("docker", &args)
        .await
        .map_or_else(|_| "unknown".to_owned(), |h| profile_in(&h).to_owned())
}

/// `image_profile`, from the text of `docker history`.
fn profile_in(history: &str) -> &'static str {
    let built = |p: &str| history.contains(&format!("/target/{p}/ironbgpd "));
    match (built("release"), built("debug")) {
        (true, false) => "release",
        (false, true) => "debug",
        _ => "unknown",
    }
}

/// A large table needs a release build: a debug one replays it several times
/// slower, so its replay outlasts `replay_timeout` and the run tests the
/// expired hold (F clear, the router's routes flushed), not the restart.
fn check_profile(restart_routes: Option<usize>, profile: &str) -> Result<(), String> {
    if restart_routes.is_some() && profile != "release" {
        return Err(format!(
            "--restart-routes needs a release image, and this one's profile is {profile}: build it with --build-arg CARGO_PROFILE=release (`just lab-judge` does)"
        ));
    }
    Ok(())
}

/// The speaker's configuration with `GR_SPEAKER` in its `[daemon]` section.
///
/// # Errors
///
/// When the common file has no `[daemon]` section.
pub fn gr_speaker_config(common: &str) -> Result<String, String> {
    let at = common
        .find("[daemon]\n")
        .ok_or("the speaker's configuration has no [daemon] section")?
        + "[daemon]\n".len();
    Ok(format!("{}{GR_SPEAKER}{}", &common[..at], &common[at..]))
}

/// `text` with the line that sets `key` replaced by `key = value`, or with
/// that line added after the Graceful Restart settings when none does.
#[must_use]
pub fn set_setting(text: &str, key: &str, value: &str) -> String {
    set_setting_noted(text, key, value, "lab mutant")
}

/// `set_setting`, with `note` as the line's comment.
#[must_use]
pub fn set_setting_noted(text: &str, key: &str, value: &str, note: &str) -> String {
    let line = format!("{key} = {value} # {note}");
    let mut found = false;
    let mut out: Vec<String> = text
        .lines()
        .map(|l| {
            if !found && l.split_once('=').is_some_and(|(k, _)| k.trim() == key) {
                found = true;
                line.clone()
            } else {
                l.to_owned()
            }
        })
        .collect();
    if !found {
        let at = out
            .iter()
            .position(|l| l.starts_with("planned_restart_record"))
            .map_or(out.len(), |i| i + 1);
        out.insert(at, line);
    }
    out.join("\n") + "\n"
}

/// The router's configuration with Graceful Restart on: `bgp
/// graceful-restart`, a Restart Time of 120 s and a stale-path time of
/// 360 s (FRR's and XR's defaults, written out), after `bgp router-id` in
/// `router bgp 64497`.
///
/// # Errors
///
/// When the configuration has no `bgp router-id` line.
pub fn gr_router_config(conf: &str) -> Result<String, String> {
    let at = conf
        .find(" bgp router-id ")
        .ok_or("the router's configuration has no bgp router-id")?;
    let end = at + conf[at..].find('\n').ok_or("no end of line")? + 1;
    Ok(format!(
        "{} bgp graceful-restart\n bgp graceful-restart restart-time 120\n bgp graceful-restart stalepath-time 360\n{}",
        &conf[..end],
        &conf[end..]
    ))
}

/// vJunos's configuration with the run's public key in it.
///
/// # Errors
///
/// When the configuration does not have the placeholder exactly once as a
/// quoted value.
pub fn junos_router_config(conf: &str, public_key: &str) -> Result<String, String> {
    let at = format!("\"{}\"", junos::KEY_PLACEHOLDER);
    if conf.matches(&at).count() != 1 {
        return Err(format!("the router's configuration has no one {at}"));
    }
    Ok(conf.replace(&at, &format!("\"{public_key}\"")))
}

/// The router's configuration with the speaker's neighbour passive: the
/// router never dials it, so in `corrected-peer` only the speaker's own
/// retry can bring the session back (FRR: `neighbor <speaker> passive`; XR:
/// `session-open-mode passive-only`; Junos: `passive`).
///
/// # Errors
///
/// When the configuration does not name the neighbour where expected.
pub fn passive_router_config(conf: &str, kind: router::Kind) -> Result<String, String> {
    let (anchor, line) = match kind {
        router::Kind::Frr => (
            " neighbor 198.51.100.2 remote-as 64496\n",
            " neighbor 198.51.100.2 passive\n",
        ),
        router::Kind::Xrd => ("  remote-as 64496\n", "  session-open-mode passive-only\n"),
        router::Kind::Vjunos => ("            peer-as 64496;\n", "            passive;\n"),
    };
    let at = conf
        .find(anchor)
        .ok_or_else(|| format!("the router's configuration has no {:?}", anchor.trim()))?
        + anchor.len();
    Ok(format!("{}{line}{}", &conf[..at], &conf[at..]))
}

/// The harness's own assertions, beside the judge's verdicts.
pub mod id {
    pub const DEPLOY: &str = "harness.deploy";
    pub const SESSION: &str = "session.established";
    pub const API: &str = "api.reachable";
    pub const DRIVER: &str = "harness.driver";
    pub const SETTLED: &str = "harness.settle";
    pub const ROUTER_READ: &str = "harness.router_read";
    pub const CAPTURE: &str = "harness.capture";
    pub const STARTS: &str = "harness.speaker_starts";
    pub const COLLECTION: &str = "harness.collection";
    pub const TEARDOWN: &str = "harness.teardown";
}

struct Recorder {
    verdict: Verdict,
}

impl Recorder {
    fn put(&mut self, id: &str, ctx: &str, outcome: Result<(), String>, evidence: Vec<String>) {
        let o = match outcome {
            Ok(()) => Outcome::Pass,
            Err(e) => Outcome::Fail(e),
        };
        println!(
            "  {} {id}{}{}",
            if o == Outcome::Pass { "pass" } else { "FAIL" },
            if ctx.is_empty() {
                String::new()
            } else {
                format!(" [{ctx}]")
            },
            match &o {
                Outcome::Fail(r) => format!(": {r}"),
                Outcome::Pass => String::new(),
            }
        );
        self.verdict.record(AssertionResult {
            id: id.to_owned(),
            context: ctx.to_owned(),
            outcome: o,
            decided_at: now(),
            evidence,
        });
    }
}

async fn lose_session(ctx: &mut Ctx<'_>) -> Result<(), String> {
    ctx.driver.note(
        "lost-session",
        "lab mutant: neighbor shutdown at the router, undeclared",
    )?;
    ctx.router.shutdown_neighbor().await?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    Ok(())
}

/// Runs `program args` with stdout to `path`.
async fn run_to_file(
    program: &str,
    args: &[&str],
    path: &Path,
    timeout: Duration,
) -> Result<(), String> {
    let out = std::fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let err = std::fs::File::create(path.with_extension("stderr")).map_err(|e| e.to_string())?;
    let mut child = crate::exec::command(program, args)
        .stdout(std::process::Stdio::from(out))
        .stderr(std::process::Stdio::from(err))
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    match tokio::time::timeout(timeout, child.wait()).await {
        Err(_) => Err(format!("{program} did not finish within {timeout:?}")),
        Ok(Err(e)) => Err(e.to_string()),
        Ok(Ok(s)) if s.success() => Ok(()),
        Ok(Ok(s)) => Err(format!(
            "{program} exited {s}: {}",
            std::fs::read_to_string(path.with_extension("stderr"))
                .unwrap_or_default()
                .trim()
        )),
    }
}

/// One run. Returns the report and the run directory.
///
/// # Errors
///
/// Before anything is deployed: the run directory or images.
#[allow(clippy::too_many_lines)]
pub async fn one(opts: &Opts, tag: &str) -> Result<(Report, PathBuf), String> {
    super::scenarios::check_sizes(opts.scenario, opts.routes, opts.routes_v6)?;
    if let Some(n) = opts.restart_routes {
        super::scenarios::check_restart_routes(opts.scenario, n, opts.routes_v6)?;
    }
    if opts.replay_timeout == 0 || opts.replay_timeout >= GR_RESTART_TIME {
        return Err(format!(
            "--replay-timeout {}: from 1 to {} s, below the Restart Time",
            opts.replay_timeout,
            GR_RESTART_TIME - 1
        ));
    }
    if opts.scenario.needs_graceful_restart() && !opts.graceful_restart {
        return Err(format!(
            "--scenario {}: only with --graceful-restart",
            opts.scenario.name()
        ));
    }
    let topology = opts.lab_dir.join("topology.clab.yml");
    if !topology.is_file() {
        return Err(format!("no topology at {}", topology.display()));
    }
    let found = run(
        "docker",
        &[
            "image",
            "inspect",
            "--format",
            "{{.Id}}",
            &opts.speaker_image,
        ],
        Duration::from_secs(30),
    )
    .await
    .is_ok_and(|o| o.success());
    if !found {
        return Err(format!(
            "image {:?} is not available locally: `just lab-judge` builds one",
            opts.speaker_image
        ));
    }
    let profile = image_profile(&opts.speaker_image).await;
    check_profile(opts.restart_routes, &profile)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs();
    let name = format!("ironbgp-judge-{stamp}-{}{tag}", std::process::id());
    let mut dir = RunDir::create(&opts.out.join(&name), &opts.repo)?;
    // The speaker's state directory (/var/lib/ironbgpd): persistent storage
    // that outlives its container (`host-loss`).
    let state = dir.path("speaker-state");
    std::fs::create_dir_all(&state).map_err(|e| format!("{}: {e}", state.display()))?;
    // vJunos: the key its CLI is reached with, made for this run and
    // removed with the lab.
    let ssh_key = dir.path("ssh-key");
    let mut env = vec![
        (
            "IRONBGP_LAB_SPEAKER_STATE".to_owned(),
            state.display().to_string(),
        ),
        ("IRONBGP_LAB_NAME".to_owned(), name.clone()),
        (
            "IRONBGP_LAB_SPEAKER_IMAGE".to_owned(),
            opts.speaker_image.clone(),
        ),
        (
            "CLAB_LABDIR_BASE".to_owned(),
            dir.path("clab").display().to_string(),
        ),
    ];
    if let Some(image) = &opts.router_image {
        env.push(("IRONBGP_LAB_ROUTER_IMAGE".to_owned(), image.clone()));
    }
    if let Some(spec) = opts.mutant.and_then(Mutant::daemon_spec) {
        env.push(("IRONBGP_LAB_SPEAKER_ENV_MUTANT".to_owned(), spec));
    }
    let read =
        |p: PathBuf| std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()));
    let write = |p: &PathBuf, text: &str| -> Result<(), String> {
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
        }
        std::fs::write(p, text).map_err(|e| format!("{}: {e}", p.display()))
    };
    let limit = opts.scenario.limit();
    if limit.is_some() {
        // ironbgpd's default, so that `judge.limit.visible` reads what an
        // operator who sets nothing gets.
        env.push((
            "IRONBGP_LAB_RUST_LOG".to_owned(),
            "warn,ironbgpd::session=info,ironbgpd::route=info".to_owned(),
        ));
    }
    if opts.graceful_restart || limit.is_some() {
        let mut speaker = read(opts.lab_dir.join("../common/speaker/ironbgpd.toml"))?;
        if opts.graceful_restart {
            speaker = gr_speaker_config(&speaker)?;
            let note = format!("scenario {}", opts.scenario.name());
            for (k, v) in opts.scenario.gr_settings() {
                speaker = set_setting_noted(&speaker, k, v, &note);
            }
            if opts.replay_timeout != GR_REPLAY_TIMEOUT {
                speaker = set_setting_noted(
                    &speaker,
                    "replay_timeout",
                    &opts.replay_timeout.to_string(),
                    "--replay-timeout",
                );
            }
        }
        if let Some(mode) = limit {
            let own =
                mode == limit::Mode::Own && !matches!(opts.mutant, Some(Mutant::NoOwnLimit(_)));
            speaker = limit::speaker_config(&speaker, own)?;
        }
        for (k, v) in opts
            .mutant
            .map(Mutant::speaker_settings)
            .unwrap_or_default()
        {
            speaker = set_setting(&speaker, k, v);
        }
        let sp = dir.path("config/ironbgpd.toml");
        write(&sp, &speaker)?;
        env.push((
            "IRONBGP_LAB_SPEAKER_CONF".to_owned(),
            sp.display().to_string(),
        ));
    }
    if opts.router == router::Kind::Vjunos
        || opts.graceful_restart
        || opts.scenario == Scenario::CorrectedPeer
        || limit.is_some()
    {
        let router_file = match opts.router {
            router::Kind::Frr => "router/frr.conf",
            router::Kind::Xrd => "router/xrd.cfg",
            router::Kind::Vjunos => "router/vjunos.conf",
        };
        let mut router = read(opts.lab_dir.join(router_file))?;
        // Junos helps a restarting peer by default, and that default is
        // what its lab judges (lab/vjunos-judge/README.md).
        if opts.graceful_restart && opts.router != router::Kind::Vjunos {
            router = gr_router_config(&router)?;
        }
        if opts.router == router::Kind::Vjunos {
            router = junos_router_config(&router, &junos::Cli::make_key(&ssh_key).await?)?;
        }
        if opts.scenario == Scenario::CorrectedPeer {
            router = passive_router_config(&router, opts.router)?;
        }
        if let Some(mode) = limit {
            let want = (mode.router_action(), limit::statements(opts.router)[0]);
            let set = match opts.mutant {
                Some(Mutant::RouterLimit(1)) => None,
                Some(Mutant::RouterLimit(_)) => Some((limit::Action::Teardown, want.1)),
                _ => Some(want),
            };
            router = limit::router_config(&router, opts.router, set)?;
        }
        let rp = dir.path(&format!(
            "config/{}",
            router_file.trim_start_matches("router/")
        ));
        write(&rp, &router)?;
        env.push((
            "IRONBGP_LAB_ROUTER_CONF".to_owned(),
            rp.display().to_string(),
        ));
    }
    let repo = opts.repo.display().to_string();
    let facts = json!({
        "schema": "ironbgp-lab.judge/1",
        "lab": name,
        "commit": first_line("git", &["-C", &repo, "rev-parse", "HEAD"]).await,
        "dirty_files": output("git", &["-C", &repo, "status", "--porcelain"]).await.unwrap_or_else(|e| e),
        "speaker_image": opts.speaker_image,
        "speaker_image_id": first_line("docker", &["image", "inspect", "-f", "{{.Id}}", &opts.speaker_image]).await,
        "speaker_profile": profile,
        "router": opts.router,
        "router_image_id": match &opts.router_image {
            Some(i) => first_line("docker", &["image", "inspect", "-f", "{{.Id}}", i]).await,
            None => String::new(),
        },
        "opts": opts,
        "started": now(),
        "host": {
            "uname": first_line("uname", &["-a"]).await,
            "uptime": first_line("uptime", &[]).await,
            "nproc": first_line("nproc", &[]).await,
        },
        "tshark": first_line("docker", &["run", "--rm", "--network", "none", TSHARK_IMAGE, "tshark", "-v"]).await,
    });
    dir.write_json("run.json", &facts);
    let what = what(opts, &name);
    let identity = record::identify(&opts.repo, &opts.lab_dir, &opts.speaker_image, what).await?;
    dir.write_json(record::IDENTITY, &identity);
    println!(
        "run {name}: scenario {}, mutant {:?}, evidence in {}",
        opts.scenario.name(),
        opts.mutant,
        dir.root.display()
    );

    let mut rec = Recorder {
        verdict: Verdict::new(),
    };
    for d in declared(opts.scenario, opts.router, opts.graceful_restart) {
        rec.verdict.declare(&d);
    }

    let mut lab = Lab::new(name.clone(), topology, env);
    let body = async {
        match lab.deploy().await {
            Ok(text) => {
                let ev = dir.write("clab-deploy.log", text);
                rec.put(id::DEPLOY, "", Ok(()), vec![ev]);
                match record::node_images(&lab).await {
                    Ok(images) => {
                        dir.write_json(record::IMAGES, &images);
                    }
                    Err(e) => dir.write_errors.push(format!("images: {e}")),
                }
            }
            Err(e) => {
                rec.put(id::DEPLOY, "", Err(e), vec![]);
                return;
            }
        }
        drive_and_judge(opts, &lab, &mut dir, &mut rec).await;
    };
    let interrupted = tokio::select! {
        () = body => None,
        s = shutdown_signal() => Some(s),
    };
    if let Some(s) = &interrupted {
        rec.put(
            id::COLLECTION,
            "",
            Err(format!("interrupted by {s}")),
            vec![],
        );
    }
    // Logs of every node, whatever happened.
    let nodes: &[&str] = match opts.router {
        router::Kind::Vjunos => &["netns", "speaker", "router", "capture", "source", "sink"],
        _ => &["netns", "speaker", "router", "capture"],
    };
    for node in nodes {
        if let Ok(o) = run(
            "docker",
            &["logs", "-t", &lab.container(node)],
            Duration::from_secs(60),
        )
        .await
        {
            dir.write(
                &format!("logs/{node}.log"),
                format!("{}{}", o.stdout, o.stderr),
            );
        }
    }
    let destroyed = lab.destroy().await;
    let _ = std::fs::remove_file(&ssh_key);
    // The speaker wrote its state directory as root: give it to the user
    // who ran the lab, so that the run directory can be removed.
    let owned = own_state(&dir.root).await;
    match destroyed.and_then(|text| owned.map(|()| text)) {
        Ok(text) => {
            let ev = dir.write("clab-destroy.log", text);
            rec.put(id::TEARDOWN, "", Ok(()), vec![ev]);
        }
        Err(e) => rec.put(id::TEARDOWN, "", Err(e), vec![]),
    }
    if dir.write_errors.is_empty() {
        rec.put(id::COLLECTION, "", Ok(()), vec![]);
    } else {
        let e = dir.write_errors.join("; ");
        rec.put(id::COLLECTION, "", Err(e), vec![]);
    }
    let mut report = rec.verdict.finish();
    dir.write_json("results.json", &report);
    let made = if dir.write_errors.is_empty() {
        record::finish(&dir.root, &opts.repo).await.map(|_| ())
    } else {
        Err(dir.write_errors.join("; "))
    };
    if let Err(why) = made {
        report = crate::scenario::without_record(report, &why);
        dir.write_json("results.json", &report);
    }
    println!(
        "run {name}: {}",
        if report.passed { "PASS" } else { "FAIL" }
    );
    for f in &report.failures {
        println!("  {}", serde_json::to_string(f).unwrap_or_default());
    }
    Ok((report, dir.root.clone()))
}

/// Every assertion a run of `scenario` against `router` has to make. A new one
/// raises `Suite::Judge`'s catalogue version.
#[must_use]
pub fn declared(scenario: Scenario, router: router::Kind, graceful_restart: bool) -> Vec<String> {
    let limit = scenario.limit();
    let mut out: Vec<String> = [
        id::DEPLOY,
        id::SESSION,
        id::API,
        id::DRIVER,
        id::SETTLED,
        id::ROUTER_READ,
        id::CAPTURE,
        id::STARTS,
    ]
    .map(str::to_owned)
    .to_vec();
    let gr = graceful_restart.then_some(checks::GrDeclared {
        outage_reads: outage_is_read(graceful_restart, router, scenario),
        reconcile: scenario.reconciles(),
        replay_margin: scenario != Scenario::SlowReplay,
    });
    let judged = checks::declared(scenario.refusal(), scenario.partition(), gr)
        .into_iter()
        .chain(Family::ALL.into_iter().map(super::coverage::id))
        .filter(|d| limit.is_none_or(|m| m.keeps(d)));
    out.extend(judged);
    let mut more = |ids: &[&str]| out.extend(ids.iter().map(|i| (*i).to_owned()));
    more(limit.map(limit::Mode::declared).unwrap_or_default());
    if scenario == Scenario::HostLoss {
        more(&[HOST_LOSS, RECOVERY]);
    }
    if scenario == Scenario::CorrectedPeer {
        more(&[super::corrected::REFUSED, super::corrected::RECOVERED]);
    }
    for f in Family::ALL {
        if router != router::Kind::Frr {
            out.push(installed_id(f));
        }
        if router == router::Kind::Vjunos {
            out.push(forwarding_id(f));
        }
    }
    out.extend([id::COLLECTION.to_owned(), id::TEARDOWN.to_owned()]);
    out
}

/// The version of the judge's scenarios: raised when one asks for something
/// else.
const SCENARIO_VERSION: u32 = 1;

/// What the run's evidence record says about it.
fn what(opts: &Opts, run: &str) -> What {
    let restarting = opts
        .restart_routes
        .map_or_else(String::new, |n| format!(", {n} restarting"));
    let gr = if opts.graceful_restart {
        ", graceful restart"
    } else {
        ""
    };
    let other_limits = [
        ("latency_limit", opts.latency_limit, LATENCY_LIMIT),
        ("withdraw_limit", opts.withdraw_limit, WITHDRAW_LIMIT),
    ]
    .into_iter()
    .filter(|(_, is, usual)| is.total_cmp(usual).is_ne())
    .map(|(name, is, usual)| format!("{name} {is} s, not {usual}"))
    .collect();
    What {
        run: run.to_owned(),
        category: judge_category(opts.scenario),
        suite: Suite::Judge,
        scenario: opts.scenario.name(),
        scenario_version: SCENARIO_VERSION,
        implementation: router_name(opts.router).into(),
        workload: format!("--routes {}{restarting}{gr}", opts.routes),
        seed: Some(opts.seed),
        parameters: json!(opts),
        control: opts.mutant.map(|m| format!("{m:?}")),
        other_limits,
    }
}

/// The id of the host-loss verdicts (`recovery`).
const HOST_LOSS: &str = "judge.host_loss";
const RECOVERY: &str = "judge.recovery";

/// Gives the speaker's state directories of the run in `root` (written as
/// root by the containers) to the user running the lab.
async fn own_state(root: &Path) -> Result<(), String> {
    let uid = first_line("id", &["-u"]).await;
    let gid = first_line("id", &["-g"]).await;
    let mount = format!("{}:/r", root.display());
    let o = run(
        "docker",
        &[
            "run",
            "--rm",
            "--network",
            "none",
            "-v",
            &mount,
            TSHARK_IMAGE,
            "sh",
            "-c",
            &format!(
                "for d in /r/speaker-state*; do [ -e \"$d\" ] && chown -R {}:{} \"$d\"; done; true",
                uid.trim(),
                gid.trim()
            ),
        ],
        Duration::from_secs(60),
    )
    .await?;
    if o.success() {
        Ok(())
    } else {
        Err(format!("chown of the speaker's state: {}", o.stderr.trim()))
    }
}

async fn shutdown_signal() -> String {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => "SIGINT".to_owned(),
        _ = term.recv() => "SIGTERM".to_owned(),
    }
}

/// The verdict id of XRd's installed state for `f`.
#[must_use]
pub fn installed_id(f: Family) -> String {
    format!("judge.installed.{}", f.name())
}

/// The verdict id of the probes through vJunos-router for `f`.
#[must_use]
pub fn forwarding_id(f: Family) -> String {
    format!("judge.forwarding.{}", f.name())
}

/// Probes through vJunos-router, from the source to the sink: each address
/// under a block must go unanswered, every other one must answer
/// (`junos::targets`).
async fn forwarding(
    lab: &Lab,
    dir: &mut RunDir,
    f: Family,
    targets: &[junos::Target],
) -> Result<String, String> {
    let addrs: Vec<String> = targets.iter().map(|t| t.addr.to_string()).collect();
    let source = lab.container("source");
    let mut args = vec![
        "exec", &source, "fping", "-q", "-c", "3", "-p", "500", "-t", "1000",
    ];
    args.extend(addrs.iter().map(String::as_str));
    // fping exits 1 when an address does not answer, which a block wants.
    let o = run("docker", &args, Duration::from_secs(120)).await?;
    dir.write(&format!("router/forwarding-{}.txt", f.name()), &o.stderr);
    dir.write_json(
        &format!("router/forwarding-{}-targets.json", f.name()),
        &targets,
    );
    junos::judge_probes(targets, &o.stderr)
}

/// The controller's connection to the speaker's API, once it answers with
/// nothing originated (`api.reachable`).
async fn connect(opts: &Opts, lab: &Lab, dir: &mut RunDir, rec: &mut Recorder) -> Option<Driver> {
    // The `netns` node holds the speaker's network namespace, and so its
    // management address, which outlives the speaker's container.
    let ip = match lab.mgmt_ipv4("netns").await {
        Ok(ip) => ip,
        Err(e) => {
            rec.put(id::API, "", Err(e), vec![]);
            return None;
        }
    };
    let url = format!("http://{ip}:51200");
    let mut driver = match Driver::new(
        &url,
        &dir.path("ledger.jsonl"),
        opts.mutant,
        opts.latency_limit,
    ) {
        Ok(d) => d,
        Err(e) => {
            rec.put(id::API, &url, Err(e), vec![]);
            return None;
        }
    };
    driver.batch = opts.batch;
    if let Err(e) = driver.wait_api_empty(30.0).await {
        rec.put(id::API, &url, Err(e), vec![]);
        return None;
    }
    rec.put(id::API, &url, Ok(()), vec![]);
    Some(driver)
}

#[allow(clippy::too_many_lines)]
async fn drive_and_judge(opts: &Opts, lab: &Lab, dir: &mut RunDir, rec: &mut Recorder) {
    let junos = match opts.router {
        router::Kind::Vjunos => match lab.mgmt_ipv4("router").await {
            Ok(address) => Some(junos::Cli::new(address, dir.path("ssh-key"))),
            Err(e) => {
                rec.put(id::SESSION, "", Err(e), vec![]);
                return;
            }
        },
        _ => None,
    };
    let bmp = match opts.router {
        router::Kind::Frr | router::Kind::Vjunos => None,
        // The management network exists once deployed; XRd's BMP client
        // retries until the listener is there.
        router::Kind::Xrd => match BmpListener::start(&dir.root).await {
            Ok(l) => Some(l),
            Err(e) => {
                rec.put(id::SESSION, "", Err(e), vec![]);
                return;
            }
        },
    };
    let router = Router {
        kind: opts.router,
        container: lab.container("router"),
        bmp,
        junos,
        short_read: match opts.mutant {
            Some(Mutant::ShortRead(how)) => Some(how),
            _ => None,
        },
    };
    // With Graceful Restart the daemon holds its sessions for the
    // controller's replay (ADR-019): the controller, which has nothing to
    // replay at the first start, says so before any session, as the pilot's
    // controller does, so that the Forwarding State bit is set (ADR-073's
    // amendment) and End-of-RIB is sent (ADR-062).
    let early = if opts.graceful_restart {
        let Some(mut d) = connect(opts, lab, dir, rec).await else {
            return;
        };
        if let Err(e) = d.complete_replay("start").await {
            rec.put(
                id::DRIVER,
                "",
                Err(format!("CompleteReplay at start: {e}")),
                vec![],
            );
            return;
        }
        Some(d)
    } else {
        None
    };
    // Session up in both families, read from the router.
    let deadline = now() + opts.session_timeout;
    let mut last;
    loop {
        if opts.router == router::Kind::Xrd
            && let Ok(Some(refused)) = router.failed_startup_config().await
        {
            let ev = dir.observation(id::SESSION, "", "txt", &refused);
            rec.put(
                id::SESSION,
                "",
                Err("XR refused part of its startup configuration".into()),
                vec![ev],
            );
            return;
        }
        let r = router.summary().await;
        last = format!("{r:?}");
        if let Ok(s) = &r
            && Family::ALL
                .iter()
                .all(|f| s.get(f).is_some_and(|x| x.0 == "Established"))
        {
            break;
        }
        if now() > deadline {
            let ev = dir.observation(id::SESSION, "", "json", &last);
            rec.put(
                id::SESSION,
                "",
                Err(format!(
                    "not Established in both families within {} s",
                    opts.session_timeout
                )),
                vec![ev],
            );
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    match router.version().await {
        Ok(v) => {
            dir.write(record::ROUTER_VERSION, v);
        }
        Err(e) => dir.write_errors.push(format!("router version: {e}")),
    }
    // XRd can reset a session it has just established while it finishes
    // booting (seen in the lab: a TCP reset, no NOTIFICATION, about a
    // second after Established). A session counts as up once XR reports it
    // Established for STABLE_S, and the sessions the router had by then are
    // the run's starting count for `judge.sessions`, from XR's own record.
    // vJunos brings the session up before its link's IPv6 address is usable
    // and hides the IPv6 routes until it is, so it is waited for the same
    // way (`Router::stable_for`).
    let mut initial_sessions = 1;
    if opts.router != router::Kind::Frr {
        const STABLE_S: u64 = 20;
        loop {
            match router.stable_for(STABLE_S).await {
                Ok(Some(n)) => {
                    initial_sessions = n;
                    break;
                }
                Ok(None) => {}
                Err(e) => last = e,
            }
            if now() > deadline {
                let ev = dir.observation(id::SESSION, "", "txt", &last);
                rec.put(
                    id::SESSION,
                    "",
                    Err(format!(
                        "not Established for {STABLE_S} s within the session timeout"
                    )),
                    vec![ev],
                );
                return;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    let ev = dir.observation(id::SESSION, "", "json", &last);
    rec.put(
        id::SESSION,
        "ipv4+ipv6",
        Ok(()),
        vec![
            ev,
            format!("{initial_sessions} session(s) before the scenario"),
        ],
    );

    let driver = match early {
        Some(d) => d,
        None => match connect(opts, lab, dir, rec).await {
            Some(d) => d,
            None => return,
        },
    };

    let mut ctx = Ctx {
        driver,
        lab,
        router: &router,
        opts,
        sessions: initial_sessions,
        starts: 1,
        outage_reads: Vec::new(),
        run_dir: dir.root.clone(),
        lost_speaker_logs: String::new(),
        host_loss: None,
        corrected: None,
        limited: None,
    };
    let t0 = now();
    let drove = opts.scenario.run(&mut ctx).await;
    let drove = match drove {
        Ok(()) => ctx.driver.flush_late().await,
        e => e,
    };
    // The lost-session control: the session goes down for good, and the
    // scenario's session count does not know.
    let drove = match (drove, opts.mutant) {
        (Ok(()), Some(Mutant::LostSession(_))) => lose_session(&mut ctx).await,
        (d, _) => d,
    };
    let rpcs = dir.write_json("driver-rpcs.json", &ctx.driver.rpcs);
    let mutated = dir.write_json("driver-mutations.json", &ctx.driver.mutated);
    let _ = ctx.driver.flush();
    println!(
        "  drove {} requests in {:.1} s",
        ctx.driver.entries.len(),
        now() - t0
    );
    rec.put(
        id::DRIVER,
        "",
        drove,
        vec!["ledger.jsonl".into(), rpcs, mutated],
    );

    // Settle: wait until the router holds the expected table, or until the
    // latency limit after the last request has passed. Only a wait: the
    // verdicts are judged from what is read after it.
    let expected = Expected::fold(&ctx.driver.entries);
    let until = ctx.driver.last_request() + opts.latency_limit;
    let want: BTreeMap<Family, usize> = Family::ALL
        .iter()
        .map(|f| (*f, expected.end(*f).keys().filter(|p| !refused(p)).count()))
        .collect();
    let mut settled = None;
    let mut next_full = 0.0;
    while now() < until {
        if let Ok(s) = router.summary().await
            && Family::ALL
                .iter()
                .all(|f| s.get(f).map(|x| x.1) == Some(want[f] as u64))
            && now() >= next_full
            // XRd: its BMP stream has caught up (nothing for 2 s).
            && router.bmp_quiet().is_none_or(|q| q >= 2.0)
        {
            // Counts match; compare the whole table (attributes can lag).
            next_full = now()
                + match opts.router {
                    router::Kind::Frr | router::Kind::Vjunos => 5.0,
                    router::Kind::Xrd => 15.0,
                };
            // The refused routes too, as the router received them: the
            // accepted table alone could match while a refused route's
            // change is still on its way.
            if let Ok((ribs, filtered)) = router.read(None, "poll").await
                && Family::ALL.iter().all(|f| {
                    let (refd, acc): (BTreeMap<_, _>, BTreeMap<_, _>) =
                        expected.end(*f).into_iter().partition(|(p, _)| refused(p));
                    // XRd's refused routes are read once, at the end
                    // (`router.rs`), so only its Loc-RIB is compared here.
                    ribs[f].routes == acc
                        && (opts.router == router::Kind::Xrd || filtered[f] == refd)
                })
            {
                settled = Some(now());
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // A grace period for anything still in flight (duplicates, noise).
    tokio::time::sleep(Duration::from_secs(3)).await;
    rec.put(
        id::SETTLED,
        "",
        Ok(()),
        vec![match settled {
            Some(t) => format!(
                "router matched the ledger {:.3} s after the last request",
                t - ctx.driver.last_request()
            ),
            None => {
                "router did not match the ledger within the latency limit; judged as it is".into()
            }
        }],
    );

    // The router's view.
    let router_view = router.read(Some(dir), "final").await;
    match &router_view {
        Ok(_) => rec.put(id::ROUTER_READ, "", Ok(()), vec!["router/".into()]),
        Err(e) => rec.put(id::ROUTER_READ, "", Err(e.clone()), vec![]),
    }
    let (ribs, filtered) = router_view.unwrap_or_default();

    // The wire's view: stop the capture so tcpdump reports its drops, copy
    // the pcap out, decode it with tshark.
    let capture = capture_view(lab, dir).await;
    let cap = match capture {
        Ok(c) => {
            rec.put(id::CAPTURE, "", Ok(()), vec!["captures/".into()]);
            c
        }
        Err(e) => {
            rec.put(id::CAPTURE, "", Err(e), vec!["captures/".into()]);
            wire::Capture::default()
        }
    };

    // Speaker starts: one, plus the restarts the scenario made, in every
    // container the run had (`host-loss` destroys one).
    if !ctx.lost_speaker_logs.is_empty() {
        dir.write("logs/speaker-lost.log", ctx.lost_speaker_logs.clone());
    }
    if let Some(h) = &ctx.host_loss {
        dir.write_json("host-loss.json", h);
    }
    if let Some(c) = &ctx.corrected {
        dir.write_json("corrected-peer.json", c);
    }
    if let Some(c) = &ctx.limited {
        dir.write_json("limit.json", c);
    }
    let start_times = run(
        "docker",
        &["logs", &lab.container("speaker")],
        Duration::from_secs(60),
    )
    .await
    .map(|o| start_times(&format!("{}{}", ctx.lost_speaker_logs, o.stdout)));
    let starts = start_times.as_ref().map(Vec::len).map_err(Clone::clone);
    match starts {
        Ok(n) if n == ctx.starts => rec.put(id::STARTS, "", Ok(()), vec![format!("{n} start(s)")]),
        Ok(n) => rec.put(
            id::STARTS,
            "",
            Err(format!(
                "ironbgpd started {n} times, the scenario restarted it {} times",
                ctx.starts - 1
            )),
            vec![],
        ),
        Err(e) => rec.put(id::STARTS, "", Err(e), vec![]),
    }

    // XRd, vJunos: what it installed, against the accepted routes expected.
    if opts.router != router::Kind::Frr {
        for f in Family::ALL {
            let accepted: std::collections::BTreeSet<Net> = expected
                .end(f)
                .into_keys()
                .filter(|p| !refused(p))
                .collect();
            let r = router.installed(f, &accepted, opts.samples, dir).await;
            let ev = format!("router/installed-{}-*", f.name());
            match r {
                Ok(note) => rec.put(&installed_id(f), "", Ok(()), vec![ev, note]),
                Err(e) => rec.put(&installed_id(f), "", Err(e), vec![ev]),
            }
            if opts.router == router::Kind::Vjunos {
                let asked = expected
                    .changes
                    .keys()
                    .filter(|p| p.family() == f)
                    .copied()
                    .collect();
                let targets = junos::targets(f, &accepted, &asked, opts.samples);
                let ev = format!("router/forwarding-{}*", f.name());
                match forwarding(lab, dir, f, &targets).await {
                    Ok(note) => rec.put(&forwarding_id(f), "", Ok(()), vec![ev, note]),
                    Err(e) => rec.put(&forwarding_id(f), "", Err(e), vec![ev]),
                }
            }
        }
    }

    let checks = checks::judge(&Inputs {
        expected: &expected,
        capture: &cap,
        rib: &ribs,
        filtered: &filtered,
        latency_limit: opts.latency_limit,
        withdraw_limit: opts.withdraw_limit,
        expect_sessions: ctx.sessions,
        refusal: opts.scenario.refusal(),
        partition: opts.scenario.partition(),
        ends_sessions: opts.scenario.ends_sessions(),
        gr: opts.graceful_restart.then(|| checks::Gr {
            restart_time: GR_RESTART_TIME,
            starts: start_times.as_deref().unwrap_or_default(),
            replays: &ctx.driver.replays,
            reset: reset_of(opts.scenario),
            replay_f: opts.scenario.replay_f(),
            outage_reads: &ctx.outage_reads,
            reconcile: opts.scenario.reconciles(),
            replay_timeout: opts.replay_timeout,
            replay_margin: opts.scenario != Scenario::SlowReplay,
        }),
    });
    let mut checks = checks;
    checks.extend(super::coverage::checks(
        &ctx.driver.entries,
        &cap,
        start_times.as_deref().unwrap_or_default(),
        opts.scenario == Scenario::Replace,
    ));
    if opts.scenario == Scenario::HostLoss {
        checks.extend(host_loss_checks(
            ctx.host_loss.as_ref(),
            &cap,
            start_times.as_deref().unwrap_or_default(),
            &ctx.driver.replays,
            opts.graceful_restart,
        ));
    }
    if opts.scenario == Scenario::CorrectedPeer {
        checks.extend(corrected_check(ctx.corrected.as_ref(), &cap));
    }
    if let Some(mode) = opts.scenario.limit() {
        checks.retain(|c| mode.keeps(&c.id));
        checks.extend(limit::checks(mode, opts.router, ctx.limited.as_ref(), &cap));
    }
    let ev = dir.write_json("judge.json", &checks);
    for c in &checks {
        rec.put(
            &c.id,
            "",
            if c.pass {
                Ok(())
            } else {
                Err(c.reason.clone())
            },
            vec![ev.clone()],
        );
    }
    print_summary(&checks);
}

/// `judge.host_loss` and `judge.recovery` for a `host-loss` run, from the
/// harness's record of the loss; both fail if the scenario did not get as
/// far as recording it.
fn host_loss_checks(
    h: Option<&super::recovery::HostLoss>,
    cap: &wire::Capture,
    starts: &[f64],
    replays: &[(f64, String)],
    graceful_restart: bool,
) -> Vec<checks::Check> {
    let Some(h) = h else {
        return [HOST_LOSS, RECOVERY]
            .iter()
            .map(|id| checks::Check {
                id: (*id).to_owned(),
                pass: false,
                reason: "the scenario did not complete the host loss".into(),
                detail: serde_json::Value::Null,
            })
            .collect();
    };
    let opens = checks::first_opens(cap);
    let old = cap
        .msgs
        .iter()
        .filter(|m| m.from_speaker && m.t < h.lost_at)
        .max_by(|a, b| a.t.total_cmp(&b.t))
        .map(|m| m.stream);
    let gr = checks::Gr {
        restart_time: GR_RESTART_TIME,
        starts,
        replays,
        reset: checks::Reset::HoldExpiry,
        replay_f: true,
        outage_reads: &[],
        reconcile: false,
        replay_timeout: GR_REPLAY_TIMEOUT,
        replay_margin: false,
    };
    let retains =
        graceful_restart.then(|| old.is_some_and(|s| checks::retains(Some(&gr), &opens, s)));
    vec![
        super::recovery::host_loss_check(h, cap),
        super::recovery::recovery_check(
            &super::recovery::TimelineInputs {
                loss: h,
                starts,
                replays,
                retains,
            },
            cap,
        ),
    ]
}

/// `judge.corrected_peer.refused` and `.recovered`, or both failed if the
/// scenario did not get as far as the correction.
fn corrected_check(
    c: Option<&super::corrected::Corrected>,
    cap: &wire::Capture,
) -> [checks::Check; 2] {
    match c {
        Some(c) => super::corrected::corrected_peer_checks(c, cap),
        None => [super::corrected::REFUSED, super::corrected::RECOVERED].map(|id| checks::Check {
            id: id.to_owned(),
            pass: false,
            reason: "the scenario did not get as far as the correction".into(),
            detail: serde_json::Value::Null,
        }),
    }
}

/// A recorded run judged again, offline: what [`rejudge`] gives.
pub struct Rejudged {
    pub checks: Vec<checks::Check>,
    /// What the run directory does not hold, so that the verdicts depending
    /// on it can differ from the recorded ones.
    pub notes: Vec<String>,
}

/// Judges a recorded run again, offline, with this build's verdicts, from
/// what its run directory holds: `run.json` (scenario, router, limits,
/// Graceful Restart), the ledger (and the `CompleteReplay` calls noted in
/// it), the session capture (decoded again by tshark in `work`, so the
/// recorded `captures/summary.json` is left alone), the speaker's log (its
/// starts), the router's final tables (FRR's or Junos's JSON, or XRd's BMP
/// stream), its tables during an outage ([`outage`](super::outage)) and
/// the session count the scenario expected (the recorded `judge.sessions`).
/// Needs docker for tshark; starts no lab.
///
/// # Errors
///
/// A file the run directory lacks or that does not parse, or a capture or
/// BMP stream that cannot be decoded.
#[allow(clippy::too_many_lines)]
pub async fn rejudge(run_dir: &Path, work: &Path) -> Result<Rejudged, String> {
    let read = |name: &str| {
        std::fs::read_to_string(run_dir.join(name)).map_err(|e| format!("{name}: {e}"))
    };
    let mut notes = Vec::new();
    let meta: serde_json::Value =
        serde_json::from_str(&read("run.json")?).map_err(|e| format!("run.json: {e}"))?;
    let o = &meta["opts"];
    let name = o["scenario"].as_str().ok_or("run.json: no scenario")?;
    let scenario = <Scenario as clap::ValueEnum>::value_variants()
        .iter()
        .copied()
        .find(|s| s.name() == name)
        .ok_or_else(|| format!("run.json: unknown scenario {name}"))?;
    let kind = match o["router"].as_str() {
        Some("Frr") => router::Kind::Frr,
        Some("Xrd") => router::Kind::Xrd,
        Some("Vjunos") => router::Kind::Vjunos,
        other => return Err(format!("run.json: router {other:?}")),
    };
    let graceful_restart = o["graceful_restart"].as_bool().unwrap_or(false);
    let limit = |k: &str| o[k].as_f64().ok_or_else(|| format!("run.json: no {k}"));
    let (latency_limit, withdraw_limit) = (limit("latency_limit")?, limit("withdraw_limit")?);
    if !o["mutant"].is_null() {
        notes.push(format!("the run had mutant {}", o["mutant"]));
    }

    let entries = super::model::read_ledger(&read("ledger.jsonl")?)?;
    let expected = Expected::fold(&entries);
    let mut replays = Vec::new();
    for e in &entries {
        if let super::model::What::Note { text } = &e.what
            && let Some((at, outcome)) = noted_replay(text)
        {
            if at.is_none() {
                notes.push("CompleteReplay timed by its answer, not its call".into());
            }
            replays.push((at.unwrap_or(e.t), outcome.to_owned()));
        }
    }

    let caps = work.join("captures");
    std::fs::create_dir_all(&caps).map_err(|e| e.to_string())?;
    for f in ["session.pcap", "tcpdump.stderr"] {
        std::fs::copy(run_dir.join("captures").join(f), caps.join(f))
            .map_err(|e| format!("captures/{f}: {e}"))?;
    }
    let cap = decode_capture(&caps).await?;

    let starts = start_times(&format!(
        "{}{}",
        std::fs::read_to_string(run_dir.join("logs/speaker-lost.log")).unwrap_or_default(),
        read("logs/speaker.log")?
    ));
    let (ribs, filtered) = if kind == router::Kind::Xrd {
        router::recorded_xr_tables(&run_dir.join("bmp")).await?
    } else {
        let mut ribs = BTreeMap::new();
        let mut filtered = BTreeMap::new();
        for f in Family::ALL {
            let (rib, refused) = router::recorded_family(run_dir, kind, "final", f)?;
            ribs.insert(f, rib);
            filtered.insert(f, refused);
        }
        (ribs, filtered)
    };
    let recorded: Vec<serde_json::Value> =
        serde_json::from_str(&read("judge.json")?).map_err(|e| format!("judge.json: {e}"))?;
    let expect_sessions = recorded
        .iter()
        .find(|c| c["id"] == "judge.sessions")
        .and_then(|c| c["detail"]["expected"].as_u64())
        .and_then(|n| usize::try_from(n).ok())
        .ok_or("judge.json: no judge.sessions expected count")?;
    let mut outage_reads = Vec::new();
    if outage_is_read(graceful_restart, kind, scenario) {
        match super::outage::recorded(run_dir, kind)? {
            Some((reads, problems)) => {
                outage_reads = reads;
                notes.extend(problems);
            }
            None => notes.push(format!(
                "{} missing: the router's reads during the outage are not recorded, and \
                 judge.gr.retained.* judges none",
                super::outage::INDEX
            )),
        }
    }
    let checks = checks::judge(&Inputs {
        expected: &expected,
        capture: &cap,
        rib: &ribs,
        filtered: &filtered,
        latency_limit,
        withdraw_limit,
        expect_sessions,
        refusal: scenario.refusal(),
        partition: scenario.partition(),
        ends_sessions: scenario.ends_sessions(),
        gr: graceful_restart.then(|| checks::Gr {
            restart_time: GR_RESTART_TIME,
            starts: &starts,
            replays: &replays,
            reset: reset_of(scenario),
            replay_f: scenario.replay_f(),
            outage_reads: &outage_reads,
            reconcile: scenario.reconciles(),
            replay_timeout: o["replay_timeout"].as_u64().unwrap_or(GR_REPLAY_TIMEOUT),
            replay_margin: scenario != Scenario::SlowReplay,
        }),
    });
    let mut checks = checks;
    checks.extend(super::coverage::checks(
        &entries,
        &cap,
        &starts,
        scenario == Scenario::Replace,
    ));
    if scenario == Scenario::HostLoss {
        let h: Option<super::recovery::HostLoss> =
            std::fs::read_to_string(run_dir.join("host-loss.json"))
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok());
        if h.is_none() {
            notes.push("host-loss.json missing: the host-loss verdicts fail".into());
        }
        checks.extend(host_loss_checks(
            h.as_ref(),
            &cap,
            &starts,
            &replays,
            graceful_restart,
        ));
    }
    if scenario == Scenario::CorrectedPeer {
        let c: Option<super::corrected::Corrected> =
            std::fs::read_to_string(run_dir.join("corrected-peer.json"))
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok());
        if c.is_none() {
            notes.push("corrected-peer.json missing: judge.corrected_peer.* fail".into());
        }
        checks.extend(corrected_check(c.as_ref(), &cap));
    }
    if let Some(mode) = scenario.limit() {
        let c: Option<limit::Limited> = std::fs::read_to_string(run_dir.join("limit.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok());
        if c.is_none() {
            notes.push("limit.json missing: judge.limit.* fail".into());
        }
        checks.retain(|c| mode.keeps(&c.id));
        checks.extend(limit::checks(mode, kind, c.as_ref(), &cap));
    }
    Ok(Rejudged { checks, notes })
}

/// A `CompleteReplay` the ledger notes (`Driver::complete_replay`): the
/// call's time, which older ledgers leave out, and its outcome.
fn noted_replay(text: &str) -> Option<(Option<f64>, &str)> {
    let (_, tail) = text.strip_prefix("CompleteReplay(")?.split_once(')')?;
    match tail.strip_prefix(" called at ") {
        Some(r) => {
            let (t, outcome) = r.split_once(": ")?;
            Some((Some(t.parse().ok()?), outcome))
        }
        None => Some((None, tail.strip_prefix(": ")?)),
    }
}

/// The time of each ironbgpd start the speaker's entrypoint logged
/// (`<lab>: ironbgpd start <n> at <epoch seconds>`), in order.
fn start_times(log: &str) -> Vec<f64> {
    log.lines()
        .filter(|l| l.contains("judge: ironbgpd start"))
        .filter_map(|l| l.rsplit(" at ").next()?.trim().parse().ok())
        .collect()
}

/// How the scenario ends sessions, for the Graceful Restart verdicts.
fn reset_of(s: Scenario) -> checks::Reset {
    match s {
        Scenario::Restart
        | Scenario::SpeakerOutage
        | Scenario::OutageReconcile
        | Scenario::RetainNoF
        | Scenario::SlowReplay => checks::Reset::SpeakerRestart,
        Scenario::WithdrawStop => checks::Reset::SpeakerWithdraw,
        Scenario::PartitionLong | Scenario::HostLoss => checks::Reset::HoldExpiry,
        Scenario::RouterRestart => checks::Reset::RouterRestart,
        _ => checks::Reset::None,
    }
}

/// Whether the run reads the router's table while the session is down
/// (FRR and vJunos, with Graceful Restart, in a scenario that has an outage):
/// `judge.gr.retained.*`. `XRd`'s table is its BMP stream, read at the end.
#[must_use]
pub fn reads_outage(opts: &Opts) -> bool {
    outage_is_read(opts.graceful_restart, opts.router, opts.scenario)
}

fn outage_is_read(graceful_restart: bool, kind: router::Kind, scenario: Scenario) -> bool {
    graceful_restart
        && kind != router::Kind::Xrd
        && matches!(
            reset_of(scenario),
            checks::Reset::SpeakerRestart
                | checks::Reset::SpeakerWithdraw
                | checks::Reset::HoldExpiry
        )
}

fn print_summary(checks: &[checks::Check]) {
    for c in checks {
        let d = &c.detail;
        if c.id.starts_with("judge.latency.session_end") {
            println!(
                "    {}: {} withdrawal(s) satisfied by a session's end, not by an UPDATE; {} rejected",
                c.id, d["satisfied_by_session_end"], d["rejected"]
            );
        }
        if c.id.starts_with("judge.latency.wire") {
            let f = |k: &str| {
                d.get(k)
                    .and_then(serde_json::Value::as_f64)
                    .map_or("-".into(), |x| format!("{x:.3}"))
            };
            println!(
                "    {}: judged {}, p50 {} s, p99 {} s, max {} s on the wire, withdrawals' max {} s (limits {} s, {} s; correctness bounds, not performance figures); {} left to End-of-RIB",
                c.id,
                d["judged"],
                f("p50_s"),
                f("p99_s"),
                f("max_s"),
                f("withdraw_max_s"),
                d["limit_s"],
                d["withdraw_limit_s"],
                d["left_to_end_of_rib"]
            );
        }
        if c.id.starts_with("judge.churn") {
            println!(
                "    {}: {} prefix changes on the wire for {} requests; duplicates {}, unrequested {}, excess {}; stale routes withdrawn {}",
                c.id,
                d["prefix_changes_on_wire"],
                d["requests"],
                d["duplicates"],
                d["unrequested"],
                d["excess"],
                d["withdrawals_of_stale_routes"]
            );
        }
        if c.id.starts_with("judge.gr.reconciled") {
            println!(
                "    {}: {} asked for again before End-of-RIB, {} after; p50 {} s, max {} s",
                c.id,
                d["asked_before_end_of_rib"],
                d["asked_after_end_of_rib"],
                d["p50_s"],
                d["max_s"]
            );
        }
    }
}

#[allow(clippy::too_many_lines)]
async fn capture_view(lab: &Lab, dir: &mut RunDir) -> Result<wire::Capture, String> {
    let cap = lab.container("capture");
    run_ok(
        "docker",
        &["kill", "-s", "TERM", &cap],
        Duration::from_secs(30),
    )
    .await?;
    let _ = run("docker", &["wait", &cap], Duration::from_secs(30)).await;
    let dest = dir.path("captures");
    std::fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
    run_ok(
        "docker",
        &[
            "cp",
            &format!("{cap}:/captures/."),
            &dest.display().to_string(),
        ],
        Duration::from_secs(300),
    )
    .await?;
    decode_capture(&dest).await
}

/// Decodes a run's `captures/` folder (`session.pcap`, `tcpdump.stderr`)
/// and writes its `summary.json`: what `judge` does once the capture has
/// stopped, and what `ironbgp-lab decode-capture` does again offline.
///
/// # Errors
///
/// A tshark failure, or any problem the capture has; the summary is
/// written either way.
#[allow(clippy::too_many_lines)]
pub async fn decode_capture(dest: &Path) -> Result<wire::Capture, String> {
    let stderr = std::fs::read_to_string(dest.join("tcpdump.stderr")).unwrap_or_default();
    let dropped = stderr
        .lines()
        .find(|l| l.contains("dropped by kernel"))
        .and_then(|l| l.split_whitespace().next())
        .and_then(|n| n.parse::<u64>().ok());
    let mut problems = Vec::new();
    match dropped {
        Some(0) => {}
        Some(n) => problems.push(format!("tcpdump: {n} packets dropped by the kernel")),
        None => {
            problems.push("tcpdump did not report its drop count (did it stop cleanly?)".into());
        }
    }
    let mount = format!("{}:/c:ro", dest.display());
    // Bytes of the session the capture missed (`wire::uncaptured`).
    let tcp = run_ok(
        "docker",
        &[
            "run",
            "--rm",
            "--network",
            "none",
            "-v",
            &mount,
            TSHARK_IMAGE,
            "tshark",
            "-r",
            "/c/session.pcap",
            "-Y",
            "tcp",
            "-T",
            "fields",
            "-e",
            "tcp.stream",
            "-e",
            "ip.src",
            "-e",
            "tcp.seq",
            "-e",
            "tcp.len",
            "-e",
            "tcp.ack",
            "-e",
            "tcp.flags.ack",
            "-e",
            "tcp.flags.fin",
        ],
        Duration::from_secs(1800),
    )
    .await?;
    let (gaps, payload) = wire::tcp_view(&tcp.stdout)?;
    let lost = gaps.len();
    if lost > 0 {
        problems.push(format!(
            "the capture missed {lost} range(s) of the session's bytes: {}",
            gaps.iter().take(5).cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    let json_path = dest.join("tshark.json");
    run_to_file(
        "docker",
        &[
            "run",
            "--rm",
            "--network",
            "none",
            "-v",
            &mount,
            TSHARK_IMAGE,
            "tshark",
            "-r",
            "/c/session.pcap",
            // A segment that crosses only after a later one (sent again
            // once a cut link is back) is otherwise left undecoded.
            "-o",
            "tcp.reassemble_out_of_order:TRUE",
            "-Y",
            "bgp",
            "-T",
            "json",
            "--no-duplicate-keys",
            "-J",
            "frame ip ipv6 tcp bgp",
        ],
        &json_path,
        Duration::from_secs(3600),
    )
    .await?;
    let file = std::fs::File::open(&json_path).map_err(|e| e.to_string())?;
    let mut cap = wire::decode(file)?;
    if !cap.oversized.is_empty() {
        decode_oversized(&mut cap, &mount, dest).await?;
    }
    // Every captured payload byte read as part of a BGP message: where
    // tshark's reassembly lost one, frame that side's bytes here and have
    // tshark decode the messages of the frames it fell short in.
    if !wire::undecoded(&cap, &payload).is_empty() {
        recover_undecoded(&mut cap, &payload, &mount, dest).await?;
    }
    problems.extend(wire::undecoded(&cap, &payload).into_iter().take(10));
    // When each connection closed: a reset stands in for a withdrawal only
    // up to then (`checks`).
    let closes = run_ok(
        "docker",
        &[
            "run",
            "--rm",
            "--network",
            "none",
            "-v",
            &mount,
            TSHARK_IMAGE,
            "tshark",
            "-r",
            "/c/session.pcap",
            "-Y",
            "tcp.flags.fin == 1 || tcp.flags.reset == 1",
            "-T",
            "fields",
            "-e",
            "tcp.stream",
            "-e",
            "frame.time_epoch",
            "-e",
            "ip.src",
            "-e",
            "ipv6.src",
            "-e",
            "tcp.flags.fin",
        ],
        Duration::from_secs(1800),
    )
    .await?;
    cap.closes = wire::closes(&closes.stdout)?;
    cap.speaker_closes = wire::speaker_closes(&closes.stdout)?;
    problems.extend(cap.problems.iter().take(10).cloned());
    if cap.sessions().is_empty() {
        problems.push("no UPDATE from the speaker in the capture".into());
    }
    let summary = json!({"frames_with_bgp": cap.frames, "messages": cap.msgs.len(), "updates_from_speaker": cap.updates(), "closes": cap.closes,
                "sessions": cap.sessions(), "oversized_messages": cap.oversized.len(), "recovered_frames": cap.recovered, "continuations": cap.continuations, "decoded_bytes": cap.decoded_bytes.iter().map(|((s, f), b)| format!("stream {s} from_speaker {f}: {b}")).collect::<Vec<_>>(), "tcpdump": stderr, "lost_segments": lost, "problems": cap.problems});
    std::fs::write(
        dest.join("summary.json"),
        serde_json::to_vec_pretty(&summary).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    // The JSON is large and can be made again from the pcap.
    let _ = std::fs::remove_file(&json_path);
    if problems.is_empty() {
        Ok(cap)
    } else {
        Err(problems.join("; "))
    }
}

/// Decodes the messages longer than 4,096 octets that tshark would not
/// (`wire::Oversized`): their bytes from tshark (the reassembled data, or
/// the segment), each split into UPDATEs of at most 4,096 octets that say
/// the same (`wire::split_update`), and those decoded by tshark from a pcap
/// of their own, one per frame, as XRd's BMP PDUs are (`bmp::bgp_pcap`).
#[allow(clippy::too_many_lines)]
async fn decode_oversized(cap: &mut wire::Capture, mount: &str, dest: &Path) -> Result<(), String> {
    let out = run_ok(
        "docker",
        &[
            "run",
            "--rm",
            "--network",
            "none",
            "-v",
            mount,
            TSHARK_IMAGE,
            "tshark",
            "-r",
            "/c/session.pcap",
            // A segment that crosses only after a later one (sent again
            // once a cut link is back) is otherwise left undecoded.
            "-o",
            "tcp.reassemble_out_of_order:TRUE",
            "-Y",
            "bgp.length > 4096",
            "-T",
            "fields",
            "-e",
            "frame.number",
            "-e",
            "tcp.reassembled.data",
            "-e",
            "tcp.payload",
        ],
        Duration::from_secs(1800),
    )
    .await?;
    let mut bytes: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
    for line in out.stdout.lines().filter(|l| !l.trim().is_empty()) {
        let mut it = line.split('\t');
        let frame: u64 = it
            .next()
            .and_then(|f| f.trim().parse().ok())
            .ok_or_else(|| format!("tshark oversized: {line:?}"))?;
        let reassembled = it.next().unwrap_or("").trim();
        let payload = it.next().unwrap_or("").trim();
        let hex = if reassembled.is_empty() {
            payload
        } else {
            reassembled
        };
        bytes.insert(frame, unhex(hex)?);
    }
    let mut msgs: Vec<bmp::Message> = Vec::new();
    let mut counts = Vec::new();
    let mut taken: BTreeMap<u64, usize> = BTreeMap::new();
    for o in &cap.oversized {
        let found = bytes
            .get(&o.frame)
            .map(|b| wire::oversized_in(b))
            .unwrap_or_default();
        let k = taken.entry(o.frame).or_insert(0);
        let m = found.get(*k).ok_or_else(|| {
            format!(
                "frame {}: an oversized message tshark could not hand over",
                o.frame
            )
        })?;
        *k += 1;
        if u64::try_from(m.len()).ok() != Some(o.length) {
            return Err(format!(
                "frame {}: a {}-octet message where tshark saw {}",
                o.frame,
                m.len(),
                o.length
            ));
        }
        let pieces = wire::split_update(m)?;
        counts.push(pieces.len());
        msgs.extend(pieces.into_iter().map(|pdu| bmp::Message {
            kind: bmp::ROUTE_MONITORING,
            view: Some(bmp::View::Other(0)),
            pdu: Some(pdu),
        }));
    }
    for (frame, k) in &taken {
        let n = bytes.get(frame).map_or(0, |b| wire::oversized_in(b).len());
        if n != *k {
            return Err(format!(
                "frame {frame}: {n} oversized message(s) in its bytes, {k} undecoded"
            ));
        }
    }
    let pcap = dest.join("oversized-pieces.pcap");
    let mut f = std::fs::File::create(&pcap).map_err(|e| e.to_string())?;
    bmp::bgp_pcap(&msgs, &mut f)?;
    drop(f);
    let json = dest.join("oversized-pieces.json");
    run_to_file(
        "docker",
        &[
            "run",
            "--rm",
            "--network",
            "none",
            "-v",
            mount,
            TSHARK_IMAGE,
            "tshark",
            "-r",
            "/c/oversized-pieces.pcap",
            "-Y",
            "bgp",
            "-T",
            "json",
            "--no-duplicate-keys",
            "-J",
            "frame ip ipv6 tcp bgp",
        ],
        &json,
        Duration::from_secs(1800),
    )
    .await?;
    let decoded = wire::decode(std::fs::File::open(&json).map_err(|e| e.to_string())?)?;
    let _ = std::fs::remove_file(&json);
    if !decoded.problems.is_empty() || !decoded.oversized.is_empty() {
        return Err(format!(
            "the oversized messages' pieces: {}",
            decoded.problems.join("; ")
        ));
    }
    if decoded.msgs.len() != msgs.len() {
        return Err(format!(
            "{} pieces of oversized messages, {} decoded",
            msgs.len(),
            decoded.msgs.len()
        ));
    }
    let mut kinds = decoded.msgs.into_iter().map(|m| m.kind);
    let pieces = counts
        .iter()
        .map(|n| kinds.by_ref().take(*n).collect())
        .collect();
    wire::insert_oversized(cap, pieces)
}

/// Bytes from tshark's hex, with or without colons.
/// Decodes again the messages of each frame in which tshark read fewer
/// octets than `wire::delivered` frames there (`wire::short_frames`), and
/// puts them in place of what it read (`wire::replace_frames`). The
/// framing is this harness's; the decoding is still tshark's.
#[allow(clippy::too_many_lines)]
async fn recover_undecoded(
    cap: &mut wire::Capture,
    payload: &wire::PayloadBytes,
    mount: &str,
    dest: &Path,
) -> Result<(), String> {
    let speaker = super::model::SPEAKER_V4.to_string();
    for ((stream, src), bytes) in payload {
        let from_speaker = *src == speaker;
        if cap.decoded_bytes.get(&(*stream, from_speaker)).copied() == Some(*bytes) {
            continue;
        }
        let filter = format!("tcp.stream == {stream} && ip.src == {src} && tcp.len > 0");
        let out = run_ok(
            "docker",
            &[
                "run",
                "--rm",
                "--network",
                "none",
                "-v",
                mount,
                TSHARK_IMAGE,
                "tshark",
                "-r",
                "/c/session.pcap",
                "-Y",
                &filter,
                "-T",
                "fields",
                "-e",
                "frame.number",
                "-e",
                "frame.time_epoch",
                "-e",
                "tcp.seq",
                "-e",
                "tcp.payload",
            ],
            Duration::from_secs(1800),
        )
        .await?;
        let mut segs = Vec::new();
        for line in out.stdout.lines().filter(|l| !l.trim().is_empty()) {
            let f: Vec<&str> = line.split('\t').collect();
            let bad = || format!("tshark segments: {:?}", line.get(..80).unwrap_or(line));
            if f.len() < 4 {
                return Err(bad());
            }
            segs.push(wire::Segment {
                frame: f[0].trim().parse().map_err(|_| bad())?,
                t: f[1].trim().parse().map_err(|_| bad())?,
                seq: f[2].trim().parse().map_err(|_| bad())?,
                data: unhex(f[3].trim())?,
            });
        }
        let framed =
            wire::delivered(&segs).map_err(|e| format!("stream {stream} from {src}: {e}"))?;
        let short = wire::short_frames(cap, *stream, from_speaker, &framed);
        let mut msgs = Vec::new();
        let mut counts = Vec::new();
        for f in framed.iter().filter(|f| short.contains(&f.frame)) {
            let pieces = if f.bytes.len() > 4096 {
                if !cap.extended.contains(&(*stream, !from_speaker)) {
                    return Err(format!(
                        "a {}-octet message at {} to a peer that did not advertise Extended Message (RFC 8654 §4)",
                        f.bytes.len(),
                        f.t
                    ));
                }
                wire::split_update(&f.bytes)?
            } else {
                vec![f.bytes.clone()]
            };
            counts.push(pieces.len());
            msgs.extend(pieces.into_iter().map(|pdu| bmp::Message {
                kind: bmp::ROUTE_MONITORING,
                view: Some(bmp::View::Other(0)),
                pdu: Some(pdu),
            }));
        }
        let name = format!(
            "recovered-{stream}-{}",
            if from_speaker { "speaker" } else { "router" }
        );
        let pcap = dest.join(format!("{name}.pcap"));
        let mut file = std::fs::File::create(&pcap).map_err(|e| e.to_string())?;
        bmp::bgp_pcap(&msgs, &mut file)?;
        drop(file);
        let json = dest.join(format!("{name}.json"));
        run_to_file(
            "docker",
            &[
                "run",
                "--rm",
                "--network",
                "none",
                "-v",
                mount,
                TSHARK_IMAGE,
                "tshark",
                "-r",
                &format!("/c/{name}.pcap"),
                "-Y",
                "bgp",
                "-T",
                "json",
                "--no-duplicate-keys",
                "-J",
                "frame ip ipv6 tcp bgp",
            ],
            &json,
            Duration::from_secs(1800),
        )
        .await?;
        let decoded = wire::decode(std::fs::File::open(&json).map_err(|e| e.to_string())?)?;
        let _ = std::fs::remove_file(&json);
        if !decoded.problems.is_empty()
            || !decoded.oversized.is_empty()
            || decoded.msgs.len() != msgs.len()
        {
            return Err(format!(
                "stream {stream} from {src}: {} message(s) framed again, {} decoded, problems {:?}",
                msgs.len(),
                decoded.msgs.len(),
                decoded.problems
            ));
        }
        let mut kinds = decoded.msgs.into_iter().map(|m| m.kind);
        let grouped = counts
            .iter()
            .map(|n| kinds.by_ref().take(*n).collect())
            .collect();
        let notices = decoded.notices;
        wire::replace_frames(
            cap,
            *stream,
            from_speaker,
            &framed,
            &short,
            grouped,
            notices,
        )?;
    }
    Ok(())
}

fn unhex(hex: &str) -> Result<Vec<u8>, String> {
    let h: Vec<u8> = hex.bytes().filter(|b| *b != b':').collect();
    if !h.len().is_multiple_of(2) {
        return Err("odd hex from tshark".into());
    }
    h.chunks(2)
        .map(|p| {
            std::str::from_utf8(p)
                .ok()
                .and_then(|x| u8::from_str_radix(x, 16).ok())
                .ok_or_else(|| "bad hex from tshark".to_owned())
        })
        .collect()
}

/// A negative control's outcome: `must_fail` failed, and everything else
/// that failed is a judge verdict. A control whose harness or observer failed
/// (the router not read, the capture lost) would fail its verdict for that
/// reason alone, which shows nothing about the defect it injects.
///
/// # Errors
///
/// Why the run does not show the control working.
pub fn control_case(
    must_fail: &'static str,
    passed: bool,
    failures: &[crate::verdict::Failure],
) -> Result<(), String> {
    use crate::verdict::Failure;
    let other: Vec<&Failure> = failures
        .iter()
        .filter(|f| !matches!(f, Failure::Failed { id, .. } if id.starts_with("judge.") || id == must_fail))
        .collect();
    if !other.is_empty() {
        let list: Vec<Failure> = other.into_iter().cloned().collect();
        return Err(format!(
            "the harness or an observer failed ({}), so the run shows nothing about the control",
            crate::scenario::describe_failures(&list)
        ));
    }
    crate::scenario::judge_case(crate::scenario::Expect::Fail(must_fail), passed, failures)
}

#[cfg(test)]
mod tests {
    use super::{control_case, gr_router_config, gr_speaker_config, set_setting};

    /// The binary's COPY step decides, not another step that names a profile;
    /// a large table is refused on anything but a release build.
    #[test]
    fn a_large_table_needs_a_release_image() {
        use super::{check_profile, profile_in};

        let copy = |p: &str| {
            format!(
                "RUN |1 CARGO_PROFILE=debug /bin/sh -c useradd\nCOPY /workspace/target/{p}/ironbgpd /usr/local/bin/ironbgpd # buildkit\n"
            )
        };
        assert_eq!(profile_in(&copy("release")), "release");
        assert_eq!(profile_in(&copy("debug")), "debug");
        assert_eq!(profile_in("ENTRYPOINT [\"ironbgpd\"]"), "unknown");
        assert!(check_profile(Some(500_000), "release").is_ok());
        assert!(check_profile(Some(500_000), "debug").is_err());
        assert!(check_profile(Some(500_000), "unknown").is_err());
        assert!(check_profile(None, "debug").is_ok());
    }
    use crate::verdict::Failure;

    fn failed(id: &str) -> Failure {
        Failure::Failed {
            id: id.into(),
            reason: String::new(),
        }
    }

    #[test]
    fn a_control_counts_only_when_its_observers_worked() {
        let id = "judge.rib.set.ipv4";
        assert!(control_case(id, false, &[failed(id)]).is_ok());
        assert!(control_case(id, false, &[failed(id), failed("judge.latency.ipv4")]).is_ok());
        // The router was not read: rib.set fails for that alone.
        assert!(control_case(id, false, &[failed("harness.router_read"), failed(id)]).is_err());
        assert!(control_case(id, false, &[failed("harness.capture"), failed(id)]).is_err());
        assert!(
            control_case(
                id,
                false,
                &[
                    Failure::Missing {
                        id: "harness.settle".into()
                    },
                    failed(id)
                ]
            )
            .is_err()
        );
        assert!(control_case(id, true, &[]).is_err());
        // A control on the reader itself: its own verdict may be the
        // harness's, and no other harness failure is excused.
        let read = "harness.router_read";
        assert!(control_case(read, false, &[failed(read), failed(id)]).is_ok());
        assert!(control_case(read, false, &[failed(id)]).is_err());
        assert!(control_case(read, false, &[failed(read), failed("harness.capture")]).is_err());
        assert!(control_case(id, false, &[failed("judge.rib.attrs.ipv4")]).is_err());
    }

    /// `corrected-peer`'s router is passive toward the speaker, in the
    /// lab's own configurations, and only there.
    #[test]
    fn the_corrected_peer_router_is_passive() {
        use super::{passive_router_config, router::Kind};
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lab");
        let frr = std::fs::read_to_string(root.join("frr-judge/router/frr.conf")).unwrap();
        let out = passive_router_config(&frr, Kind::Frr).unwrap();
        assert!(
            out.contains(
                " neighbor 198.51.100.2 remote-as 64496\n neighbor 198.51.100.2 passive\n"
            )
        );
        assert_eq!(
            out.len(),
            frr.len() + " neighbor 198.51.100.2 passive\n".len()
        );
        let xr = std::fs::read_to_string(root.join("xrd-judge/router/xrd.cfg")).unwrap();
        let out = passive_router_config(&xr, Kind::Xrd).unwrap();
        assert!(out.contains("  remote-as 64496\n  session-open-mode passive-only\n"));
        assert!(passive_router_config("router bgp 1\n", Kind::Frr).is_err());
        let junos = std::fs::read_to_string(root.join("vjunos-judge/router/vjunos.conf")).unwrap();
        let out = passive_router_config(&junos, Kind::Vjunos).unwrap();
        assert!(out.contains("            peer-as 64496;\n            passive;\n"));
    }

    /// The run's key goes where the lab's own configuration wants it, and
    /// the committed file holds none.
    #[test]
    fn the_run_key_goes_into_the_junos_configuration() {
        use super::junos_router_config;
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../lab/vjunos-judge/router/vjunos.conf");
        let conf = std::fs::read_to_string(path).unwrap();
        assert!(!conf.contains("AAAA"), "a key is committed");
        let out = junos_router_config(&conf, "ssh-ed25519 AAAAtest lab").unwrap();
        assert!(out.contains("ssh-ed25519 \"ssh-ed25519 AAAAtest lab\";"));
        assert!(junos_router_config(&out, "x").is_err());
    }

    /// The pilot's settings land in `[daemon]`, not under `[[peers]]`, and a
    /// mutant's setting replaces its line or is added there.
    #[test]
    fn a_noted_replay_is_read_back_with_its_call_time_when_noted() {
        assert_eq!(
            super::noted_replay("CompleteReplay(abc) called at 12.500000: Released"),
            Some((Some(12.5), "Released"))
        );
        assert_eq!(
            super::noted_replay("CompleteReplay(abc): AlreadyComplete"),
            Some((None, "AlreadyComplete"))
        );
        assert_eq!(
            super::noted_replay("router read while the session is down"),
            None
        );
    }

    #[test]
    fn the_graceful_restart_configurations_are_written_where_they_apply() {
        let common = "# c\n[daemon]\nlocal_as = 64496\n\n[[peers]]\naddress = \"198.51.100.1\"\n";
        let gr = gr_speaker_config(common).unwrap();
        let daemon = &gr[..gr.find("[[peers]]").unwrap()];
        for k in [
            "graceful_restart_time        = 120",
            "forwarding_state_after_crash = \"replay\"",
            "restart_marker",
            "shutdown_mode                = \"retain\"",
        ] {
            assert!(daemon.contains(k), "{k} not in [daemon]: {gr}");
        }
        let timeout = format!(
            "replay_timeout               = {}\n",
            super::GR_REPLAY_TIMEOUT
        );
        assert!(daemon.contains(&timeout), "{timeout} not in [daemon]: {gr}");
        assert!(gr_speaker_config("no daemon").is_err());
        let m = set_setting(&gr, "forwarding_state_after_crash", "false");
        assert!(m.contains("forwarding_state_after_crash = false # lab mutant"));
        assert!(!m.contains("\"replay\""));
        let m = set_setting(&gr, "restarting", "true");
        let daemon = &m[..m.find("[[peers]]").unwrap()];
        assert!(daemon.contains("restarting = true # lab mutant"), "{m}");

        let frr = "router bgp 64497\n bgp router-id 198.51.100.1\n neighbor x\n";
        let r = gr_router_config(frr).unwrap();
        assert_eq!(
            r,
            "router bgp 64497\n bgp router-id 198.51.100.1\n bgp graceful-restart\n bgp graceful-restart restart-time 120\n bgp graceful-restart stalepath-time 360\n neighbor x\n"
        );
    }
}
