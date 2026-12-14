//! One judged run: deploy `lab/frr-judge`, drive a scenario, wait for the
//! router to settle, collect both views, judge, and always tear down.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::json;

use super::checks::{self, Inputs};
use super::driver::{Driver, Mutant};
use super::model::{Expected, Family, MED_TO_EBGP, Net, PeerRoute, SPEAKER_V4, refused};
use super::rib::{self, Rib};
use super::scenarios::{Ctx, Scenario};
use super::wire;
use crate::evidence::{RunDir, first_line, output};
use crate::exec::{docker_exec, now, run, run_ok};
use crate::lab::Lab;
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
    pub med_to_ebgp: bool,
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
    docker_exec(
        &ctx.router,
        &[
            "vtysh",
            "-c",
            "configure terminal",
            "-c",
            "router bgp 64497",
            "-c",
            "neighbor 198.51.100.2 shutdown",
        ],
        Duration::from_secs(30),
    )
    .await?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    Ok(())
}

async fn vtysh(router: &str, cmd: &str) -> Result<String, String> {
    docker_exec(router, &["vtysh", "-c", cmd], Duration::from_secs(600))
        .await
        .map(|o| o.stdout)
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

/// Reads the router's table and refused routes for both families.
async fn read_router(
    router: &str,
    mut dir: Option<&mut RunDir>,
    tag: &str,
) -> Result<
    (
        BTreeMap<Family, Rib>,
        BTreeMap<Family, BTreeMap<Net, PeerRoute>>,
    ),
    String,
> {
    let mut ribs = BTreeMap::new();
    let mut filtered = BTreeMap::new();
    for f in Family::ALL {
        let afi = f.name();
        let text = vtysh(router, &format!("show bgp {afi} unicast detail json")).await?;
        if let Some(d) = dir.as_deref_mut() {
            d.write(&format!("router/{tag}-rib-{afi}.json"), &text);
        }
        ribs.insert(f, rib::parse_rib(&text)?);
        let text = vtysh(
            router,
            &format!("show bgp {afi} unicast neighbors {SPEAKER_V4} filtered-routes detail json"),
        )
        .await?;
        if let Some(d) = dir.as_deref_mut() {
            d.write(&format!("router/{tag}-filtered-{afi}.json"), &text);
        }
        filtered.insert(f, rib::parse_filtered(&text)?);
    }
    Ok((ribs, filtered))
}

/// One run. Returns the report and the run directory.
///
/// # Errors
///
/// Before anything is deployed: the run directory or images.
#[allow(clippy::too_many_lines)]
pub async fn one(opts: &Opts, tag: &str) -> Result<(Report, PathBuf), String> {
    super::scenarios::check_sizes(opts.scenario, opts.routes, opts.routes_v6)?;
    MED_TO_EBGP.store(opts.med_to_ebgp, std::sync::atomic::Ordering::Relaxed);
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
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs();
    let name = format!("ironbgp-judge-{stamp}-{}{tag}", std::process::id());
    let mut dir = RunDir::create(&opts.out.join(&name), &opts.repo)?;
    let mut env = vec![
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
    if let Some(spec) = opts.mutant.and_then(Mutant::daemon_spec) {
        env.push(("IRONBGP_LAB_SPEAKER_ENV_MUTANT".to_owned(), spec));
    }
    let repo = opts.repo.display().to_string();
    let facts = json!({
        "schema": "ironbgp-lab.judge/1",
        "lab": name,
        "commit": first_line("git", &["-C", &repo, "rev-parse", "HEAD"]).await,
        "dirty_files": output("git", &["-C", &repo, "status", "--porcelain"]).await.unwrap_or_else(|e| e),
        "speaker_image": opts.speaker_image,
        "speaker_image_id": first_line("docker", &["image", "inspect", "-f", "{{.Id}}", &opts.speaker_image]).await,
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
    println!(
        "run {name}: scenario {}, mutant {:?}, evidence in {}",
        opts.scenario.name(),
        opts.mutant,
        dir.root.display()
    );

    let mut rec = Recorder {
        verdict: Verdict::new(),
    };
    for d in [
        id::DEPLOY,
        id::SESSION,
        id::API,
        id::DRIVER,
        id::SETTLED,
        id::ROUTER_READ,
        id::CAPTURE,
        id::STARTS,
    ] {
        rec.verdict.declare(d);
    }
    for d in checks::declared(opts.scenario.refusal()) {
        rec.verdict.declare(&d);
    }
    rec.verdict.declare(id::COLLECTION);
    rec.verdict.declare(id::TEARDOWN);

    let mut lab = Lab::new(name.clone(), topology, env);
    let body = async {
        match lab.deploy().await {
            Ok(text) => {
                let ev = dir.write("clab-deploy.log", text);
                rec.put(id::DEPLOY, "", Ok(()), vec![ev]);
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
    for node in ["speaker", "router", "capture"] {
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
    match lab.destroy().await {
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
    let report = rec.verdict.finish();
    dir.write_json("results.json", &report);
    println!(
        "run {name}: {}",
        if report.passed { "PASS" } else { "FAIL" }
    );
    for f in &report.failures {
        println!("  {}", serde_json::to_string(f).unwrap_or_default());
    }
    Ok((report, dir.root.clone()))
}

async fn shutdown_signal() -> String {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => "SIGINT".to_owned(),
        _ = term.recv() => "SIGTERM".to_owned(),
    }
}

#[allow(clippy::too_many_lines)]
async fn drive_and_judge(opts: &Opts, lab: &Lab, dir: &mut RunDir, rec: &mut Recorder) {
    let router = lab.container("router");
    // Session up in both families, read from the router.
    let deadline = now() + opts.session_timeout;
    let mut last = String::new();
    loop {
        let r = vtysh(&router, "show bgp summary json").await;
        if let Ok(text) = &r {
            last.clone_from(text);
            if let Ok(s) = rib::parse_summary(text)
                && s.ipv4.as_ref().is_some_and(|x| x.0 == "Established")
                && s.ipv6.as_ref().is_some_and(|x| x.0 == "Established")
            {
                break;
            }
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
    let ev = dir.observation(id::SESSION, "", "json", &last);
    rec.put(id::SESSION, "ipv4+ipv6", Ok(()), vec![ev]);

    let ip = match lab.mgmt_ipv4("speaker").await {
        Ok(ip) => ip,
        Err(e) => {
            rec.put(id::API, "", Err(e), vec![]);
            return;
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
            return;
        }
    };
    driver.batch = opts.batch;
    if let Err(e) = driver.wait_api_empty(30.0).await {
        rec.put(id::API, &url, Err(e), vec![]);
        return;
    }
    rec.put(id::API, &url, Ok(()), vec![]);

    let mut ctx = Ctx {
        driver,
        lab,
        router: router.clone(),
        opts,
        sessions: 1,
        starts: 1,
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
        if let Ok(text) = vtysh(&router, "show bgp summary json").await
            && let Ok(s) = rib::parse_summary(&text)
            && s.ipv4.as_ref().map(|x| x.1) == Some(want[&Family::Ipv4] as u64)
            && s.ipv6.as_ref().map(|x| x.1) == Some(want[&Family::Ipv6] as u64)
            && now() >= next_full
        {
            // Counts match; compare the whole table (attributes can lag).
            next_full = now() + 5.0;
            // The refused routes too, as the router received them: the
            // accepted table alone could match while a refused route's
            // change is still on its way.
            if let Ok((ribs, filtered)) = read_router(&router, None, "poll").await
                && Family::ALL.iter().all(|f| {
                    let (refd, acc): (BTreeMap<_, _>, BTreeMap<_, _>) =
                        expected.end(*f).into_iter().partition(|(p, _)| refused(p));
                    ribs[f].routes == acc && filtered[f] == refd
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
    let router_view = read_router(&router, Some(dir), "final").await;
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

    // Speaker starts: one, plus the restarts the scenario made.
    let starts = run(
        "docker",
        &["logs", &lab.container("speaker")],
        Duration::from_secs(60),
    )
    .await
    .map(|o| {
        o.stdout
            .lines()
            .filter(|l| l.starts_with("frr-judge: ironbgpd start"))
            .count()
    });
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

    let checks = checks::judge(&Inputs {
        expected: &expected,
        capture: &cap,
        rib: &ribs,
        filtered: &filtered,
        latency_limit: opts.latency_limit,
        withdraw_limit: opts.withdraw_limit,
        expect_sessions: ctx.sessions,
        refusal: opts.scenario.refusal(),
    });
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

fn print_summary(checks: &[checks::Check]) {
    for c in checks {
        let d = &c.detail;
        if c.id.starts_with("judge.latency") {
            let f = |k: &str| {
                d.get(k)
                    .and_then(serde_json::Value::as_f64)
                    .map_or("-".into(), |x| format!("{x:.3}"))
            };
            println!(
                "    {}: judged {}, p50 {} s, p99 {} s, max {} s (limit {} s; a correctness bound, not a performance figure)",
                c.id,
                d["judged"],
                f("p50_s"),
                f("p99_s"),
                f("max_s"),
                d["limit_s"]
            );
        }
        if c.id.starts_with("judge.churn") {
            println!(
                "    {}: {} prefix changes on the wire for {} requests; duplicates {}, unrequested {}, excess {}",
                c.id,
                d["prefix_changes_on_wire"],
                d["requests"],
                d["duplicates"],
                d["unrequested"],
                d["excess"]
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
    // Segments the capture missed: tshark marks the gap.
    let lost = run_ok(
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
            "tcp.analysis.lost_segment || tcp.analysis.ack_lost_segment",
            "-T",
            "fields",
            "-e",
            "frame.number",
        ],
        Duration::from_secs(1800),
    )
    .await?;
    let lost = lost.stdout.lines().filter(|l| !l.trim().is_empty()).count();
    if lost > 0 {
        problems.push(format!(
            "tshark: {lost} frame(s) after a segment the capture missed"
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
        ],
        Duration::from_secs(1800),
    )
    .await?;
    cap.closes = wire::closes(&closes.stdout)?;
    problems.extend(cap.problems.iter().take(10).cloned());
    if cap.sessions().is_empty() {
        problems.push("no UPDATE from the speaker in the capture".into());
    }
    dir.write_json(
        "captures/summary.json",
        &json!({"frames_with_bgp": cap.frames, "messages": cap.msgs.len(), "updates_from_speaker": cap.updates(), "closes": cap.closes,
                "sessions": cap.sessions(), "tcpdump": stderr, "lost_segments": lost, "problems": cap.problems}),
    );
    // The JSON is large and can be made again from the pcap.
    let _ = std::fs::remove_file(&json_path);
    if problems.is_empty() {
        Ok(cap)
    } else {
        Err(problems.join("; "))
    }
}

/// A negative control's outcome: `must_fail` failed, and everything that
/// failed is a judge verdict. A control whose harness or observer failed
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
        .filter(|f| !matches!(f, Failure::Failed { id, .. } if id.starts_with("judge.")))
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
    use super::control_case;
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
        assert!(control_case(id, false, &[failed("judge.rib.attrs.ipv4")]).is_err());
    }
}
