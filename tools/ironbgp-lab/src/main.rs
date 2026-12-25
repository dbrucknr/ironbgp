//! `ironbgp-lab`: deploys a containerlab topology, drives `ironbgpd`
//! through its gRPC API, judges it from the receiving router and from
//! traffic, keeps the evidence, and always destroys the lab.
//!
//! Exit status: 0 when the run (or every control) passed, 1 otherwise.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand, ValueEnum};

use ironbgp_lab::ceos::Ceos;
use ironbgp_lab::evidence::RunDir;
use ironbgp_lab::frr::Frr;
use ironbgp_lab::lab::Lab;
use ironbgp_lab::record;
use ironbgp_lab::router::Receiver;
use ironbgp_lab::scenario::{
    self, Control, Expect, Fault, Params, Run, Settings, describe_failures, judge_case,
};
use ironbgp_lab::summary;
use ironbgp_lab::verdict::Failure;

#[derive(Parser)]
#[command(name = "ironbgp-lab", about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// One run of the block-and-unblock scenario.
    Run {
        #[command(flatten)]
        common: Common,
        /// A deliberate defect the run must catch.
        #[arg(long, value_enum, default_value = "none")]
        control: Control,
        /// A fault injected into the harness, which must fail the run.
        #[arg(long, value_enum)]
        fault: Option<Fault>,
    },
    /// A passing run, then every negative control and harness fault, each of
    /// which must fail on its named assertion.
    Controls {
        #[command(flatten)]
        common: Common,
    },
    /// The route-by-route judge (#287, `lab/frr-judge`): drives scenarios
    /// through the API, records every request, and judges what the FRR
    /// router holds and what crossed the wire against that record.
    Judge {
        #[command(flatten)]
        judge: JudgeArgs,
        /// Scenarios to run, one deployment each; `all` for every one but
        /// the router's maximum-prefix limit, and `limits` for those;
        /// `restarts` for the restarts that change a Graceful Restart
        /// setting (with --graceful-restart only).
        #[arg(long, value_delimiter = ',', default_value = "low")]
        scenario: Vec<String>,
        /// A deliberate defect the run must catch: drop:N, community:N,
        /// delay:N (in the driver) or duplicate-updates:N (needs an image
        /// built with the lab-mutants feature).
        #[arg(long)]
        mutant: Option<String>,
    },
    /// A passing baseline, then each mutant, each of which must fail on its
    /// named verdict in both families.
    JudgeControls {
        #[command(flatten)]
        judge: JudgeArgs,
        /// The ironbgpd image built with `--features lab-mutants`, for the
        /// duplicate-UPDATE control (`just lab-judge-controls` builds it).
        #[arg(long)]
        mutant_image: String,
        /// The scenario the controls run; `limits` for the controls of the
        /// maximum-prefix scenarios instead.
        #[arg(long, default_value = "low")]
        scenario: String,
    },
    /// The live probe judgement (`live.rs`): tails the sender's and the
    /// sink's logs and serves block and unblock latency as Prometheus
    /// metrics.
    ProbeExporter {
        /// Directory holding sent.log and recv.log (and marks.log, written).
        #[arg(long)]
        dir: PathBuf,
        /// Address to serve /metrics, /cycles, /mark and /healthz on;
        /// repeatable. Port 0 takes any free port: once all are bound, one
        /// JSON line on stdout, `{"listening": [addresses bound], "pid"}`,
        /// says which.
        #[arg(long, required = true)]
        listen: Vec<std::net::SocketAddr>,
        /// TARGET=CONTROL destinations; repeatable.
        #[arg(long, required = true)]
        pair: Vec<String>,
        /// Seconds after its send a probe's fate is final.
        #[arg(long, default_value_t = 5.0)]
        settle: f64,
        /// Milliseconds between reads of the logs (tests lengthen it to act
        /// between two reads).
        #[arg(long, default_value_t = 20, hide = true)]
        poll_ms: u64,
    },
    /// Judges a directory of probe logs (sent.log, recv.log,
    /// marks.log) offline, by the exporter's rules, and prints it as JSON.
    /// Only marks of the run sent.log holds are judged; a snapshot of logs
    /// still being written is judged as far as it is final.
    ProbeJudge {
        #[arg(long)]
        dir: PathBuf,
        /// Seconds after its send a probe's fate is final: the exporter's
        /// --settle.
        #[arg(long, default_value_t = 5.0)]
        settle: f64,
    },
    /// Decodes a judge run's captures/ folder again, as the judge did
    /// (tshark, the byte checks, the messages tshark lost framed again),
    /// rewrites its summary.json and prints it. Needs docker for tshark.
    DecodeCapture {
        #[arg(long)]
        dir: PathBuf,
    },
    /// Judges a recorded judge run again with this build's verdicts, offline
    /// (`judge::run::rejudge`), and prints each verdict beside the recorded
    /// one, then how each session but the last was taken to end. Writes
    /// the result to `<work>/judge.json`; the run directory is left as it
    /// is. Needs docker for tshark. Exits 0 when no verdict changed.
    Rejudge {
        #[arg(long)]
        dir: PathBuf,
        /// A new directory for the capture decoded again and the result.
        #[arg(long)]
        work: PathBuf,
    },
    /// The origination soak (#286, `lab/soak/README.md`): hours of loads,
    /// steady changes, bursts and quiet against one router, then a report of
    /// ten verdicts by limits written before the run.
    Soak {
        #[command(flatten)]
        soak: ironbgp_lab::soak::run::Args,
    },
    /// The soak's negative controls: a run that must pass, then one run per
    /// fault, each of which must fail the verdict that watches for it. Give
    /// it a small workload: each run takes the whole --duration.
    SoakControls {
        #[command(flatten)]
        soak: ironbgp_lab::soak::run::Args,
        /// Only these faults; default all.
        #[arg(long, value_enum, value_delimiter = ',')]
        fault: Vec<ironbgp_lab::soak::fault::Fault>,
        /// Leaves out the run that must pass: when it has passed already, with
        /// the same build and parameters, and the faults are run in groups.
        #[arg(long)]
        no_baseline: bool,
    },
    /// What the evidence records of one commit show, by category, scenario
    /// and router, and what nothing shows (`lab/README.md`, "The record").
    /// Exits 1 when a run directory has no valid record.
    Records {
        /// Directories of run directories, records, or files of records
        /// (`.jsonl`); default the directory runs are created in.
        paths: Vec<PathBuf>,
        /// The commit, or anything git can resolve to one.
        #[arg(long, default_value = "HEAD")]
        commit: String,
        /// Also writes the commit's records to this new file, one a line, to
        /// be attached to a release. A record made on another topology than
        /// the repository's is left out.
        #[arg(long)]
        export: Option<PathBuf>,
    },
    /// Makes the record of a finished run again from its run directory, as
    /// the run did at its end; a soak is judged again first, with this
    /// build. Exits 1 when the record would be incomplete or invalid.
    Record {
        #[arg(long)]
        dir: PathBuf,
        /// A new file; default `record.json` in the run directory.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Judges a soak's run directory again, offline, with this build, and
    /// prints the report. The directory is left as it is.
    SoakJudge {
        #[arg(long)]
        dir: PathBuf,
    },
}

#[derive(Args, Clone)]
struct JudgeArgs {
    /// The ironbgpd image to test, uniquely tagged (see the Justfile).
    #[arg(long, env = "IRONBGP_LAB_SPEAKER_IMAGE")]
    speaker_image: String,
    /// The receiving router: `frr` (lab/frr-judge), `xrd`
    /// (lab/xrd-judge) or `vjunos` (lab/vjunos-judge); the last two need
    /// --router-image.
    #[arg(long, value_enum, default_value = "frr")]
    router: ironbgp_lab::judge::router::Kind,
    /// The router's image. `XRd`: the tag of the image you loaded; it is
    /// Cisco's and never pushed or committed (lab/xrd-judge/README.md).
    /// vJunos: the tag of the image you built, Juniper's, likewise
    /// (lab/vjunos-judge/README.md).
    #[arg(long, env = "IRONBGP_LAB_ROUTER_IMAGE")]
    router_image: Option<String>,
    /// `XRd`: prefixes per family checked one by one in `show bgp`, `show
    /// route` and `show cef`. vJunos: addresses per family probed through
    /// the router with a block, and as many without.
    #[arg(long, default_value_t = 20)]
    samples: usize,
    /// Directory holding topology.clab.yml; defaults to the lab of
    /// --router.
    #[arg(long)]
    lab_dir: Option<PathBuf>,
    /// Where run directories are created; must be outside the repository.
    #[arg(long, env = "IRONBGP_LAB_OUT")]
    out: Option<PathBuf>,
    /// Seconds from a request to its UPDATE on the wire. A correctness
    /// bound, not a performance target: above a 30 s
    /// `advertisement_interval` (ironbgpd has none by default, ADR-091), on
    /// a machine that is not quiet.
    #[arg(long, default_value_t = ironbgp_lab::judge::run::LATENCY_LIMIT)]
    latency_limit: f64,
    /// Seconds from a withdrawal to its UPDATE on the wire, and the most a
    /// session reset may follow a withdrawal and stand in for it. Tighter:
    /// ironbgpd sends withdrawals without an MRAI hold, which RFC 4271
    /// §9.2.1.1 would allow; set it to the latency limit to judge by the RFC
    /// alone.
    #[arg(long, default_value_t = ironbgp_lab::judge::run::WITHDRAW_LIMIT)]
    withdraw_limit: f64,
    /// Seconds to wait for the session to be Established; `XRd`'s and vJunos's
    /// boot is in it, so their default is 900.
    #[arg(long)]
    session_timeout: Option<f64>,
    /// IPv4 routes in the load scenarios (load, flap, restart, reconnect,
    /// policy take up to their own caps). Up to 4,194,304 (100.64.0.0/10).
    #[arg(long, default_value_t = 20_000)]
    routes: usize,
    /// IPv6 routes in the load scenarios; default a quarter of --routes.
    #[arg(long)]
    routes_v6: Option<usize>,
    /// Routes per RPC.
    #[arg(long, default_value_t = 2000)]
    batch: usize,
    /// Seconds between the low-pressure scenarios' single changes.
    #[arg(long, default_value_t = 1.0)]
    gap: f64,
    /// Seconds of the load scenario's soak.
    #[arg(long, default_value_t = 30.0)]
    soak: f64,
    /// Changes per second in the soak.
    #[arg(long, default_value_t = 20.0)]
    soak_rate: f64,
    /// Seed of the scenarios' random choices.
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// Graceful Restart on both ends, with the pilot's settings
    /// (`judge::run::GR_SPEAKER`): the controller calls `CompleteReplay`
    /// after each replay, and the `judge.gr.*` verdicts are judged.
    #[arg(long)]
    graceful_restart: bool,
    /// IPv4 routes in the table of the restart scenarios (`restart`,
    /// `speaker-outage`, `host-loss` and the `restarts`), past their usual
    /// cap of 2,000 or 5,000: a full table, up to 4,194,304. IPv6:
    /// --routes-v6, or a quarter. Raise --batch and, if the replay takes
    /// longer than 60 s, --replay-timeout.
    #[arg(long)]
    restart_routes: Option<usize>,
    /// The speaker's `replay_timeout` with --graceful-restart, in seconds,
    /// below the Restart Time of 120: how long a restarted ironbgpd holds
    /// its sessions for the controller's replay. `slow-replay` replays for
    /// this and 30 s more.
    #[arg(long, default_value_t = ironbgp_lab::judge::run::GR_REPLAY_TIMEOUT)]
    replay_timeout: u64,
}

fn judge_opts(
    a: &JudgeArgs,
    scenario: ironbgp_lab::judge::scenarios::Scenario,
    mutant: Option<ironbgp_lab::judge::driver::Mutant>,
) -> Result<ironbgp_lab::judge::run::Opts, String> {
    use ironbgp_lab::judge::router::Kind;
    let repo = repo_root()?;
    let lab_dir = a.lab_dir.clone().unwrap_or_else(|| {
        repo.join(match a.router {
            Kind::Frr => "lab/frr-judge",
            Kind::Xrd => "lab/xrd-judge",
            Kind::Vjunos => "lab/vjunos-judge",
        })
    });
    if a.router == Kind::Xrd && a.router_image.is_none() {
        return Err(
            "--router xrd needs --router-image: the XRd image you loaded \
                    (lab/xrd-judge/README.md)"
                .into(),
        );
    }
    if a.router == Kind::Vjunos && a.router_image.is_none() {
        return Err(
            "--router vjunos needs --router-image: the vJunos-router image you built \
                    (lab/vjunos-judge/README.md)"
                .into(),
        );
    }
    if matches!(
        mutant,
        Some(ironbgp_lab::judge::driver::Mutant::ShortRead(_))
    ) && a.router != Kind::Vjunos
    {
        return Err("short-read: only with --router vjunos".into());
    }
    let lab_dir = std::path::absolute(&lab_dir).map_err(|e| e.to_string())?;
    Ok(ironbgp_lab::judge::run::Opts {
        repo,
        lab_dir,
        out: a
            .out
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join("ironbgp-lab")),
        speaker_image: a.speaker_image.clone(),
        router: a.router,
        router_image: a.router_image.clone(),
        samples: a.samples,
        scenario,
        mutant,
        latency_limit: a.latency_limit,
        withdraw_limit: a.withdraw_limit,
        session_timeout: a.session_timeout.unwrap_or(match a.router {
            Kind::Frr => 120.0,
            Kind::Xrd | Kind::Vjunos => 900.0,
        }),
        routes: a.routes,
        routes_v6: a.routes_v6,
        batch: a.batch,
        gap: a.gap,
        soak: a.soak,
        soak_rate: a.soak_rate,
        seed: a.seed,
        graceful_restart: a.graceful_restart,
        restart_routes: a.restart_routes,
        replay_timeout: a.replay_timeout,
    })
}

/// The scenarios `names` asks for against `router`. `all` leaves out those
/// the router cannot run (`Scenario::runs_on`); naming one is an error.
async fn judge(a: &JudgeArgs, names: &[String], mutant: Option<&str>) -> ExitCode {
    let run = async {
        let mutant = mutant
            .map(ironbgp_lab::judge::driver::Mutant::parse)
            .transpose()?;
        let mut table = Vec::new();
        let mut ok = true;
        for s in ironbgp_lab::judge::scenarios::select(names, a.router)? {
            let opts = judge_opts(a, s, mutant)?;
            let tag = format!("-{}", &s.name()[..s.name().len().min(12)]);
            let (report, dir) = ironbgp_lab::judge::run::one(&opts, &tag).await?;
            ok &= report.passed;
            table.push(format!(
                "{}: {} ({})",
                s.name(),
                if report.passed { "PASS" } else { "FAIL" },
                dir.display()
            ));
        }
        println!("\nScenarios:");
        for l in &table {
            println!("  {l}");
        }
        Ok::<bool, String>(ok)
    };
    match run.await {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("ironbgp-lab: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The judge's negative controls: a baseline that must pass, then each
/// mutant, which must fail on its named verdict, in each family, having run
/// (a missing verdict does not count), with nothing but judge verdicts
/// failing (a failed observer would fail the verdict on its own).
#[allow(clippy::too_many_lines)]
async fn judge_controls(a: &JudgeArgs, mutant_image: &str, scenario: &str) -> ExitCode {
    use ironbgp_lab::judge::driver::Mutant;
    use ironbgp_lab::judge::scenarios::Scenario;
    let run = async {
        let limits = scenario == "limits";
        let s = if limits { "low" } else { scenario };
        let s = ironbgp_lab::judge::scenarios::select(&[s.to_owned()], a.router)?;
        let [s] = s[..] else {
            return Err("--scenario: one".to_owned());
        };
        // The withdrawal control runs under `flap`, whose first withdrawals
        // come well before the reset; it must also leave the end-state
        // verdicts passing, or the reset did not hide anything and the
        // control shows less than it claims.
        let hidden: &[&str] = &["judge.rib.set", "judge.wire.set", "judge.last_intent"];
        let ended: &[&str] = &[
            "judge.rib.set.ipv4",
            "judge.rib.set.ipv6",
            "judge.wire.set.ipv4",
            "judge.wire.set.ipv6",
            "judge.latency.wire.ipv4",
            "judge.latency.wire.ipv6",
            "judge.latency.session_end.ipv4",
            "judge.latency.session_end.ipv6",
        ];
        let mut cases: Vec<(&str, Option<Mutant>, Scenario, &[&str])> = vec![
            ("baseline", None, s, &[]),
            ("drop", Some(Mutant::Drop(3)), s, &[]),
            ("community", Some(Mutant::Community(3)), s, &[]),
            ("delay", Some(Mutant::Delay(4)), s, &[]),
            ("duplicate", Some(Mutant::DuplicateUpdates(2)), s, &[]),
            ("flap-baseline", None, Scenario::Flap, &[]),
            (
                "withdrawal-lost-before-reset",
                Some(Mutant::DropWithdrawals(2)),
                Scenario::Flap,
                hidden,
            ),
            // The table empties (the export policy rejects), then the session
            // is lost: every end state still matches, so only the close can
            // show it. All end-state verdicts must pass.
            (
                "session-lost-after-empty",
                Some(Mutant::LostSession(1)),
                Scenario::PolicyReject,
                ended,
            ),
            // The new controller resends its whole table: a daemon that
            // turned that into UPDATEs would look like this.
            (
                "reconcile-resent",
                Some(Mutant::DuplicateUpdates(2)),
                Scenario::ControllerRestart,
                &[],
            ),
            // A refused peer corrected (#164): the session must come back by
            // the speaker's own retry; without it it must not. The
            // `lab-mutants` ironbgpd arms three restarts after its session
            // ends, then none: with ADR-023's doubling hold they are spent
            // in about 7 s of the 30 s the router is wrong (twice that is
            // still inside it), so the refused phase holds three refusals
            // and only the recovery can fail.
            (
                "corrected-peer-baseline",
                None,
                Scenario::CorrectedPeer,
                &[],
            ),
            (
                "no-retry",
                Some(Mutant::StopRestarts(3)),
                Scenario::CorrectedPeer,
                &[],
            ),
        ];
        if a.graceful_restart {
            // The Graceful Restart controls (#283), each a defect of the
            // speaker's Graceful Restart as the router sees it, under the
            // scenario that shows it. The controls above are about the
            // routes, and run without Graceful Restart.
            cases = vec![
                ("gr-baseline", None, Scenario::SpeakerOutage, &[]),
                (
                    "gr-force-r",
                    Some(Mutant::GrForceR(1)),
                    Scenario::SpeakerOutage,
                    &[],
                ),
                (
                    "gr-no-crash-f",
                    Some(Mutant::GrNoCrashF(1)),
                    Scenario::SpeakerOutage,
                    &[],
                ),
                (
                    "no-complete-replay",
                    Some(Mutant::NoCompleteReplay(1)),
                    Scenario::SpeakerOutage,
                    &[],
                ),
                // Host loss (#283): the restart marker on storage that does
                // not outlive the host, so the new instance cannot tell it
                // restarted (R = 0); and a container destroyed without
                // silencing it first, which is a process kill, not a host
                // loss.
                ("host-loss-baseline", None, Scenario::HostLoss, &[]),
                (
                    "host-loss-fresh-state",
                    Some(Mutant::HostLossFreshState(1)),
                    Scenario::HostLoss,
                    &[],
                ),
                (
                    "host-loss-noisy",
                    Some(Mutant::HostLossNoisy(1)),
                    Scenario::HostLoss,
                    &[],
                ),
            ];
            // The restarts that try one setting (`restarts`), each with the
            // defect that its own verdict must catch: a late replay whose
            // `CompleteReplay` never comes (no End-of-RIB, ADR-062), and an
            // F bit the configuration does not allow (RFC 4724 §4.1).
            cases.extend([
                ("slow-replay-baseline", None, Scenario::SlowReplay, &[][..]),
                (
                    "slow-replay-no-complete",
                    Some(Mutant::NoCompleteReplay(1)),
                    Scenario::SlowReplay,
                    &[],
                ),
                ("retain-no-f-baseline", None, Scenario::RetainNoF, &[]),
                (
                    "gr-unexpected-f",
                    Some(Mutant::GrUnexpectedF(1)),
                    Scenario::RetainNoF,
                    &[],
                ),
                ("withdraw-stop-baseline", None, Scenario::WithdrawStop, &[]),
            ]);
            if a.router != ironbgp_lab::judge::router::Kind::Xrd {
                // `judge.gr.retained` reads the table during the outage: a
                // `withdraw` stop must empty it, a `retain` stop keep it.
                cases.push((
                    "gr-withdraw-stop",
                    Some(Mutant::GrWithdrawStop(1)),
                    Scenario::Restart,
                    &[],
                ));
                cases.push((
                    "gr-retain-stop",
                    Some(Mutant::GrRetainStop(1)),
                    Scenario::WithdrawStop,
                    &[],
                ));
            }
        } else if a.router != ironbgp_lab::judge::router::Kind::Xrd {
            // The partition cases cut a veth link, which the XRd lab does
            // not have. The short cut's own run must pass; a cut that never
            // happened must fail `judge.partition`; one longer than the hold
            // time must fail `judge.sessions`, which is what shows the short
            // one kept its session.
            cases.extend([
                (
                    "partition-short-baseline",
                    None,
                    Scenario::PartitionShort,
                    &[][..],
                ),
                (
                    "partition-noop",
                    Some(Mutant::PartitionNoop(1)),
                    Scenario::PartitionShort,
                    &[],
                ),
                (
                    "partition-overrun",
                    Some(Mutant::PartitionOverrun(1)),
                    Scenario::PartitionShort,
                    &[],
                ),
            ]);
        }
        if a.router == ironbgp_lab::judge::router::Kind::Vjunos && !a.graceful_restart {
            // The reader's own controls: routes left at the router, a reply
            // cut short, and one that is well formed and a route short.
            cases.extend([
                ("keep", Some(Mutant::Keep(2)), s, &[][..]),
                ("short-read-cut", Some(Mutant::ShortRead(1)), s, &[]),
                ("short-read-route", Some(Mutant::ShortRead(2)), s, &[]),
            ]);
        }
        if limits {
            // The router's maximum-prefix limit: a router without the limit,
            // one that ends the session where it should not, a controller
            // that never goes below the limit again, and ironbgpd without
            // its own.
            let case = |name, m, s| (name, m, s, &[][..]);
            cases = vec![
                case("limit-baseline", None, Scenario::LimitTeardown),
                case(
                    "no-router-limit",
                    Some(Mutant::RouterLimit(1)),
                    Scenario::LimitTeardown,
                ),
                case(
                    "warn-ends-session",
                    Some(Mutant::RouterLimit(2)),
                    Scenario::LimitWarn,
                ),
                case(
                    "never-below",
                    Some(Mutant::LimitNoWithdraw(1)),
                    Scenario::LimitTimer,
                ),
                case("own-baseline", None, Scenario::LimitOwn),
                case(
                    "no-own-limit",
                    Some(Mutant::NoOwnLimit(1)),
                    Scenario::LimitOwn,
                ),
            ];
            if Scenario::LimitDiscard.runs_on(a.router) {
                cases.push(case(
                    "discard-ends-session",
                    Some(Mutant::RouterLimit(2)),
                    Scenario::LimitDiscard,
                ));
            }
        }
        let mut table = Vec::new();
        let mut ok = true;
        for (name, m, s, must_pass) in cases {
            let mut opts = judge_opts(a, s, m)?;
            if m.and_then(Mutant::daemon_spec).is_some() {
                opts.speaker_image = mutant_image.to_owned();
            }
            let (report, dir) = ironbgp_lab::judge::run::one(&opts, &format!("-{name}")).await?;
            let mut verdicts = Vec::new();
            match m {
                None => {
                    let j = judge_case(Expect::Pass, report.passed, &report.failures);
                    ok &= j.is_ok();
                    verdicts.push(
                        j.map_or_else(|e| format!("UNEXPECTED: {e}"), |()| "as expected".into()),
                    );
                }
                Some(m) => {
                    let fams: &[&str] = if m.per_family() {
                        &["ipv4", "ipv6"]
                    } else {
                        &[""]
                    };
                    for fam in fams {
                        let id: &'static str = Box::leak(
                            if fam.is_empty() {
                                m.must_fail().to_owned()
                            } else {
                                format!("{}.{fam}", m.must_fail())
                            }
                            .into_boxed_str(),
                        );
                        let j = ironbgp_lab::judge::run::control_case(
                            id,
                            report.passed,
                            &report.failures,
                        );
                        let j = j.and_then(|()| {
                            let failed: Vec<String> = must_pass
                                .iter()
                                .map(|v| {
                                    if fam.is_empty() {
                                        (*v).to_owned()
                                    } else {
                                        format!("{v}.{fam}")
                                    }
                                })
                                .filter(|v| {
                                    report
                                        .failures
                                        .iter()
                                        .any(|f| f.assertion() == Some(v.as_str()))
                                })
                                .collect();
                            if failed.is_empty() {
                                Ok(())
                            } else {
                                Err(format!("{} failed too", failed.join(", ")))
                            }
                        });
                        ok &= j.is_ok();
                        verdicts.push(format!(
                            "{id}: {}",
                            j.map_or_else(
                                |e| format!("UNEXPECTED: {e}"),
                                |()| "failed, as expected".into()
                            )
                        ));
                    }
                }
            }
            let line = format!(
                "{name}: {} (got: {}); {}",
                verdicts.join("; "),
                describe_failures(&report.failures),
                dir.display()
            );
            println!("{line}");
            table.push(line);
        }
        println!("\nJudge controls:");
        for l in &table {
            println!("  {l}");
        }
        Ok(ok)
    };
    match run.await {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("ironbgp-lab: {e}");
            ExitCode::FAILURE
        }
    }
}

fn pairs(specs: &[String]) -> Result<Vec<(String, String)>, String> {
    specs
        .iter()
        .map(|s| {
            s.split_once('=')
                .map(|(t, c)| (t.to_string(), c.to_string()))
                .ok_or_else(|| format!("--pair {s}: want TARGET=CONTROL"))
        })
        .collect()
}

fn probe_judge(dir: &Path, settle: f64) -> Result<String, String> {
    let read = |f: &str| {
        std::fs::read_to_string(dir.join(f)).map_err(|e| format!("{}: {e}", dir.join(f).display()))
    };
    let sent = read("sent.log")?;
    let first = sent
        .lines()
        .next()
        .ok_or_else(|| format!("{}: empty: no run", dir.join("sent.log").display()))?;
    let run = ironbgp_lab::exporter::run_id(first);
    let marks = ironbgp_lab::exporter::load_marks(&dir.join("marks.log"), &run)?;
    let report = ironbgp_lab::live::offline(&sent, &read("recv.log")?, &marks, settle);
    serde_json::to_string_pretty(&report).map_err(|e| e.to_string())
}

#[derive(Clone, Copy, ValueEnum)]
enum RouterKind {
    /// FRR, `lab/frr-block`.
    Frr,
    /// Arista cEOS, `lab/ceos-block` (bring your own image).
    Ceos,
}

impl RouterKind {
    fn name(self) -> &'static str {
        match self {
            RouterKind::Frr => "frr",
            RouterKind::Ceos => "ceos",
        }
    }

    /// Controls this router cannot express, declared so that any other
    /// missing control configuration is a failure.
    fn not_applicable(self, control: Control) -> bool {
        matches!((self, control), (RouterKind::Ceos, Control::NoFibInstall))
    }

    fn default_lab_dir(self) -> &'static str {
        match self {
            RouterKind::Frr => "lab/frr-block",
            RouterKind::Ceos => "lab/ceos-block",
        }
    }
}

#[derive(Args, Clone)]
struct Common {
    /// The ironbgpd image to test, uniquely tagged (see the Justfile).
    #[arg(long, env = "IRONBGP_LAB_SPEAKER_IMAGE")]
    speaker_image: String,
    /// The receiving router.
    #[arg(long, value_enum, default_value = "frr")]
    router: RouterKind,
    /// Directory holding topology.clab.yml; defaults to the router's.
    #[arg(long)]
    lab_dir: Option<PathBuf>,
    /// The router image, when the topology's default is not wanted (cEOS:
    /// the tag of your imported image).
    #[arg(long, env = "IRONBGP_LAB_ROUTER_IMAGE")]
    router_image: Option<String>,
    /// Seconds to wait for the router to report the session Established.
    #[arg(long)]
    session_timeout: Option<f64>,
    /// Where run directories are created; must be outside the repository.
    #[arg(long, env = "IRONBGP_LAB_OUT")]
    out: Option<PathBuf>,
    /// Block-and-unblock cycles per family.
    #[arg(long, default_value_t = 1)]
    cycles: u32,
    /// Seconds from the RPC to the block taking effect (profile `block_latency`).
    #[arg(long, default_value_t = 5.0)]
    block_latency: f64,
    /// Seconds from the RPC to traffic flowing again (profile `unblock_latency`).
    #[arg(long, default_value_t = 5.0)]
    unblock_latency: f64,
    /// Probes per second per destination (profile `probe_rate`).
    #[arg(long, default_value_t = 50.0)]
    probe_rate: f64,
    /// Seconds each block and each unblock is held.
    #[arg(long, default_value_t = 2.0)]
    hold: f64,
}

/// 0 for a pass, 1 for a failure or an error, which is printed.
fn status(r: Result<bool, String>) -> ExitCode {
    match r {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("ironbgp-lab: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn soak_one(a: &ironbgp_lab::soak::run::Args) -> Result<bool, String> {
    let (j, dir) = ironbgp_lab::soak::run::soak(a, &repo_root()?, None).await?;
    ironbgp_lab::soak::run::summary(&j, &dir);
    Ok(j.passed)
}

async fn soak_controls(
    a: &ironbgp_lab::soak::run::Args,
    faults: &[ironbgp_lab::soak::fault::Fault],
    baseline: bool,
) -> Result<bool, String> {
    let all = ironbgp_lab::soak::fault::Fault::value_variants();
    let faults = if faults.is_empty() { all } else { faults };
    ironbgp_lab::soak::run::controls(a, &repo_root()?, faults, baseline).await
}

fn soak_judge(dir: &Path) -> Result<bool, String> {
    use ironbgp_lab::soak::{judge, records};
    let j = judge::judge(dir)?;
    let plan = records::read_one(dir, records::PLAN)?;
    print!("{}", judge::render(&plan, &j));
    Ok(j.passed)
}

/// `ironbgp-lab records`: whether everything found was a valid record.
async fn records(paths: &[PathBuf], commit: &str, export: Option<&Path>) -> Result<bool, String> {
    let default = [std::env::var_os("IRONBGP_LAB_OUT")
        .map_or_else(|| std::env::temp_dir().join("ironbgp-lab"), PathBuf::from)];
    let mut found = summary::Found::default();
    for p in if paths.is_empty() { &default } else { paths } {
        found.read(p)?;
    }
    let repo = repo_root()?.display().to_string();
    let rev = format!("{commit}^{{commit}}");
    let commit = ironbgp_lab::evidence::output("git", &["-C", &repo, "rev-parse", &rev]).await?;
    let commit = commit.trim();
    print!("{}", summary::render(&found, commit));
    if let Some(path) = export {
        let (text, left) = summary::export(&found, commit)?;
        new_file(path, text.as_bytes())?;
        println!("\n{} record(s) in {}", text.lines().count(), path.display());
        for run in left {
            println!("left out, not on a topology of the repository: {run}");
        }
    }
    Ok(found.bad.is_empty())
}

fn new_file(path: &Path, contents: &[u8]) -> Result<(), String> {
    use std::io::Write as _;
    std::fs::File::create_new(path)
        .and_then(|mut f| f.write_all(contents))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// `ironbgp-lab record`.
async fn record_again(dir: &Path, out: Option<&Path>) -> Result<bool, String> {
    let out = out.map_or_else(|| dir.join(record::RECORD), Path::to_owned);
    if out.exists() {
        return Err(format!(
            "{} exists; give a new file with --out",
            out.display()
        ));
    }
    let soak = if dir.join(ironbgp_lab::soak::records::PLAN).is_file() {
        let judged = ironbgp_lab::soak::judge::judge(dir)?;
        Some(serde_json::to_value(judged).map_err(|e| e.to_string())?)
    } else {
        None
    };
    let by = record::judging_revision(&repo_root()?).await?;
    let made = record::build(dir, &by, soak.as_ref())
        .map_err(|e| format!("no valid record of {}: {e}", dir.display()))?;
    record::write(&made, &out)?;
    println!(
        "{}: the run {}",
        out.display(),
        if made.passed { "passed" } else { "failed" }
    );
    Ok(true)
}

fn repo_root() -> Result<PathBuf, String> {
    let o = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !o.status.success() {
        return Err("not inside a git checkout".into());
    }
    Ok(PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
}

fn copy_dir(from: &Path, to: &Path) -> Result<(), String> {
    std::fs::create_dir_all(to).map_err(|e| format!("{}: {e}", to.display()))?;
    for entry in std::fs::read_dir(from).map_err(|e| format!("{}: {e}", from.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let p = entry.path();
        let dest = to.join(entry.file_name());
        if p.is_dir() {
            copy_dir(&p, &dest)?;
        } else {
            std::fs::copy(&p, &dest).map_err(|e| format!("{}: {e}", p.display()))?;
        }
    }
    Ok(())
}

/// Images that must already exist locally, checked before anything is
/// deployed so that a missing one fails with a message saying how to
/// provide it, not as a pull error halfway through a deploy. The pinned
/// FRR and host images are not checked: containerlab pulls them.
async fn preflight(common: &Common) -> Result<(), String> {
    let mut local = vec![(
        common.speaker_image.clone(),
        "the ironbgpd image (--speaker-image): `just lab` builds and tags one",
    )];
    match (common.router, &common.router_image) {
        (RouterKind::Ceos, None) => {
            return Err("cEOS is not redistributable: import your own image \
                 (docker import cEOS-lab-<version>.tar.xz ceos:<version>) and pass \
                 its tag with --router-image"
                .to_owned());
        }
        (RouterKind::Ceos, Some(image)) => local.push((
            image.clone(),
            "the cEOS image (--router-image): import it with \
             docker import cEOS-lab-<version>.tar.xz <tag>",
        )),
        (RouterKind::Frr, _) => {}
    }
    for (image, what) in local {
        let found = ironbgp_lab::exec::run(
            "docker",
            &["image", "inspect", "--format", "{{.Id}}", &image],
            std::time::Duration::from_secs(30),
        )
        .await
        .is_ok_and(|o| o.status == Some(0));
        if !found {
            return Err(format!("image {image:?} is not available locally; {what}"));
        }
    }
    Ok(())
}

async fn shutdown_signal() -> String {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => "SIGINT".to_owned(),
        _ = term.recv() => "SIGTERM".to_owned(),
    }
}

/// One run. `Ok(report passed, its failures with their kinds)`, or an error before
/// anything was deployed.
#[allow(clippy::too_many_lines)]
async fn one_run(
    common: &Common,
    control: Control,
    fault: Option<Fault>,
    tag: &str,
) -> Result<(bool, Vec<Failure>, PathBuf), String> {
    let repo = repo_root()?;
    preflight(common).await?;
    // The default is found from the repository root, so the runner works
    // from any directory inside the checkout.
    let lab_dir = common
        .lab_dir
        .clone()
        .unwrap_or_else(|| repo.join(common.router.default_lab_dir()));
    let lab_dir =
        std::path::absolute(&lab_dir).map_err(|e| format!("{}: {e}", lab_dir.display()))?;
    let topology = lab_dir.join("topology.clab.yml");
    if !topology.is_file() {
        return Err(format!("no topology at {}", topology.display()));
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| format!("clock before the epoch: {e}"))?
        .as_secs();
    let name = format!("ironbgp-lab-{stamp}-{}{tag}", std::process::id());
    let out = common
        .out
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join("ironbgp-lab"));
    let mut dir = RunDir::create(&out.join(&name), &repo)?;
    // The topology and the shared files its binds name (`../common`).
    let lab_name = lab_dir
        .file_name()
        .map_or_else(|| "lab".to_owned(), |n| n.to_string_lossy().into_owned());
    let mut copies = vec![(lab_dir.clone(), dir.path(&format!("topology/{lab_name}")))];
    if let Some(common) = lab_dir.parent().map(|p| p.join("common"))
        && common.is_dir()
    {
        copies.push((common, dir.path("topology/common")));
    }
    for (from, to) in copies {
        if let Err(e) = copy_dir(&from, &to) {
            dir.write_errors.push(e);
        }
    }

    let mut env = vec![
        ("IRONBGP_LAB_NAME".to_owned(), name.clone()),
        (
            "IRONBGP_LAB_SPEAKER_IMAGE".to_owned(),
            common.speaker_image.clone(),
        ),
        (
            "CLAB_LABDIR_BASE".to_owned(),
            dir.path("clab").display().to_string(),
        ),
    ];
    if let Some(conf) = control.router_conf() {
        if !lab_dir.join(conf).is_file() {
            return Err(format!(
                "control {control:?} needs {conf} in {}",
                lab_dir.display()
            ));
        }
        env.push(("IRONBGP_LAB_ROUTER_CONF".to_owned(), conf.to_owned()));
    }
    if let Some(image) = &common.router_image {
        env.push(("IRONBGP_LAB_ROUTER_IMAGE".to_owned(), image.clone()));
    }
    let mut params = Params {
        cycles: common.cycles,
        block_latency: common.block_latency,
        unblock_latency: common.unblock_latency,
        probe_rate: common.probe_rate,
        hold: common.hold,
        ..Params::default()
    };
    if let Some(t) = common.session_timeout {
        params.session_timeout = t;
    } else if matches!(common.router, RouterKind::Ceos) {
        // cEOS takes one to two minutes to boot.
        params.session_timeout = 300.0;
    }
    let settings = Settings {
        repo,
        lab_dir,
        router_kind: common.router.name().to_owned(),
        speaker_image: common.speaker_image.clone(),
        run_dir: dir.root.clone(),
        lab_name: name.clone(),
        control,
        fault,
        params,
    };
    let lab = Lab::new(name.clone(), topology, env);
    let facts = scenario::environment(&settings, &lab).await;
    dir.write_json("run.json", &facts);
    let identity = record::identify(
        &settings.repo,
        &settings.lab_dir.join("topology.clab.yml"),
        &settings.speaker_image,
        scenario::what(&settings),
    )
    .await?;
    dir.write_json(record::IDENTITY, &identity);
    println!(
        "run {name}: control {control:?}, fault {fault:?}, evidence in {}",
        dir.root.display()
    );

    let mut run = Run::new(settings, dir, lab);
    let report = match common.router {
        RouterKind::Frr => {
            let router = Frr {
                container: run.lab.container("router"),
            };
            drive(&mut run, &router).await
        }
        RouterKind::Ceos => {
            let router = Ceos {
                container: run.lab.container("router"),
            };
            drive(&mut run, &router).await
        }
    };
    print_measurements(&run.dir.path("results.json"));
    println!(
        "run {name}: {}",
        if report.passed { "PASS" } else { "FAIL" }
    );
    for f in &report.failures {
        println!("  {}", serde_json::to_string(f).map_err(|e| e.to_string())?);
    }
    Ok((report.passed, report.failures.clone(), run.dir.root.clone()))
}

async fn drive<R: Receiver + Sync>(run: &mut Run, router: &R) -> ironbgp_lab::verdict::Report {
    let interrupted = tokio::select! {
        () = run.execute(router) => None,
        s = shutdown_signal() => Some(s),
    };
    run.interrupted = interrupted;
    run.finish(router).await
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Soak { soak } => status(soak_one(&soak).await),
        Command::SoakControls {
            soak,
            fault,
            no_baseline,
        } => status(soak_controls(&soak, &fault, !no_baseline).await),
        Command::Records {
            paths,
            commit,
            export,
        } => status(records(&paths, &commit, export.as_deref()).await),
        Command::Record { dir, out } => status(record_again(&dir, out.as_deref()).await),
        Command::SoakJudge { dir } => status(soak_judge(&dir)),
        Command::Run {
            common,
            control,
            fault,
        } => match one_run(&common, control, fault, "").await {
            Ok((passed, _, _)) => {
                if passed {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(e) => {
                eprintln!("ironbgp-lab: {e}");
                ExitCode::FAILURE
            }
        },
        Command::Controls { common } => controls(&common).await,
        Command::Judge {
            judge: a,
            scenario,
            mutant,
        } => judge(&a, &scenario, mutant.as_deref()).await,
        Command::JudgeControls {
            judge: a,
            mutant_image,
            scenario,
        } => judge_controls(&a, &mutant_image, &scenario).await,
        Command::ProbeExporter {
            dir,
            listen,
            pair,
            settle,
            poll_ms,
        } => {
            let r = pairs(&pair).and_then(|pairs| {
                ironbgp_lab::exporter::run(&ironbgp_lab::exporter::Options {
                    dir,
                    listen,
                    pairs,
                    settle,
                    poll: std::time::Duration::from_millis(poll_ms),
                })
            });
            if let Err(e) = r {
                eprintln!("ironbgp-lab: {e}");
            }
            ExitCode::FAILURE
        }
        Command::DecodeCapture { dir } => {
            let r = ironbgp_lab::judge::run::decode_capture(&dir).await;
            if let Ok(s) = std::fs::read_to_string(dir.join("summary.json")) {
                println!("{s}");
            }
            match r {
                Ok(_) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("ironbgp-lab: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::Rejudge { dir, work } => match rejudge(&dir, &work).await {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) => ExitCode::from(1),
            Err(e) => {
                eprintln!("ironbgp-lab: {e}");
                ExitCode::from(2)
            }
        },
        Command::ProbeJudge { dir, settle } => match probe_judge(&dir, settle) {
            Ok(s) => {
                println!("{s}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("ironbgp-lab: {e}");
                ExitCode::FAILURE
            }
        },
    }
}

/// Runs the baseline and every control and fault. Each control must fail,
/// and on the assertion named for it: failing for some other reason would
/// not show that the oracle for that defect works.
async fn controls(common: &Common) -> ExitCode {
    let mut cases: Vec<(String, Control, Option<Fault>)> =
        vec![("baseline".into(), Control::None, None)];
    for c in [
        Control::DenyImport,
        Control::NoFibInstall,
        Control::NoDiscard,
        Control::NoSession,
        Control::NoCommunity,
        Control::DropSession,
    ] {
        let name = c
            .to_possible_value()
            .map(|v| v.get_name().to_owned())
            .unwrap_or_default();
        cases.push((name, c, None));
    }
    for f in Fault::value_variants() {
        let name = f
            .to_possible_value()
            .map(|v| v.get_name().to_owned())
            .unwrap_or_default();
        cases.push((name, Control::None, Some(*f)));
    }
    let mut table = Vec::new();
    let mut ok = true;
    for (name, control, fault) in cases {
        let expect = Expect::of(control, fault);
        let tag = format!("-{}", &name[..name.len().min(12)]);
        // Resolved as one_run resolves it, from the repository root, so the
        // answer does not depend on the working directory.
        let lab_dir = match &common.lab_dir {
            Some(d) => d.clone(),
            None => match repo_root() {
                Ok(r) => r.join(common.router.default_lab_dir()),
                Err(e) => {
                    ok = false;
                    table.push(format!("{name}: ERROR {e}"));
                    continue;
                }
            },
        };
        if let Some(conf) = control.router_conf()
            && !lab_dir.join(conf).is_file()
        {
            // Not every router can express every defect (cEOS has no
            // equivalent of FRR's table-map filter). Only a control declared
            // not applicable to this router may be skipped; any other
            // missing configuration fails the sweep.
            let line = if common.router.not_applicable(control) {
                format!("{name}: NOT APPLICABLE (no {conf} for this router)")
            } else {
                ok = false;
                format!(
                    "{name}: MISSING ({conf} not found in {})",
                    lab_dir.display()
                )
            };
            println!("{line}");
            table.push(line);
            continue;
        }
        let line = match one_run(common, control, fault, &tag).await {
            Err(e) => {
                ok = false;
                format!("{name}: ERROR {e}")
            }
            Ok((passed, failures, dir)) => {
                let judged = judge_case(expect, passed, &failures);
                ok &= judged.is_ok();
                let expected = match expect {
                    Expect::Pass => "pass".to_owned(),
                    Expect::Fail(id) => format!("{id} to run and fail"),
                    Expect::Missing(id) => format!("only {id} missing"),
                };
                format!(
                    "{name}: {} (run {}, expected {expected}, got: {}); {}",
                    match &judged {
                        Ok(()) => "as expected".to_owned(),
                        Err(why) => format!("UNEXPECTED: {why}"),
                    },
                    if passed { "passed" } else { "failed" },
                    describe_failures(&failures),
                    dir.display()
                )
            }
        };
        println!("{line}");
        table.push(line);
    }
    println!("\nControls:");
    for l in &table {
        println!("  {l}");
    }
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Prints the per-cycle latencies, in milliseconds, from `results.json`.
fn print_measurements(results: &Path) {
    let Ok(text) = std::fs::read_to_string(results) else {
        return;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return;
    };
    let Some(ms) = v.get("measurements").and_then(|m| m.as_array()) else {
        return;
    };
    if ms.is_empty() {
        return;
    }
    println!("  latency from the RPC being sent, ms: fib = kernel route event, traffic = probes");
    let f = |m: &serde_json::Value, k: &str| {
        m.get(k)
            .and_then(serde_json::Value::as_f64)
            .map_or_else(|| "-".to_owned(), |s| format!("{:.1}", s * 1000.0))
    };
    for m in ms {
        println!(
            "  {:<14} block: fib {:>7} traffic<= {:>7} | unblock: fib {:>7} traffic {:>7}",
            m.get("context")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(""),
            f(m, "fib_block"),
            f(m, "traffic_blocked_within"),
            f(m, "fib_unblock"),
            f(m, "traffic_restored_within"),
        );
    }
}

/// `ironbgp-lab rejudge`: whether every verdict is as recorded.
async fn rejudge(dir: &Path, work: &Path) -> Result<bool, String> {
    if work.exists() {
        return Err(format!("{} exists; give a new directory", work.display()));
    }
    let r = ironbgp_lab::judge::run::rejudge(dir, work).await?;
    let now = serde_json::to_string_pretty(&r.checks).map_err(|e| e.to_string())?;
    std::fs::write(work.join("judge.json"), now).map_err(|e| e.to_string())?;
    let text = std::fs::read_to_string(dir.join("judge.json")).map_err(|e| e.to_string())?;
    let recorded: Vec<serde_json::Value> =
        serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let mut same = true;
    let ids: std::collections::BTreeSet<&str> = recorded
        .iter()
        .filter_map(|c| c["id"].as_str())
        .chain(r.checks.iter().map(|c| c.id.as_str()))
        .collect();
    let shown = |p: Option<bool>| match p {
        Some(true) => "pass",
        Some(false) => "FAIL",
        None => "absent",
    };
    for id in ids {
        let was = recorded.iter().find(|c| c["id"] == id);
        let is = r.checks.iter().find(|c| c.id == id);
        let (wp, ip) = (was.and_then(|c| c["pass"].as_bool()), is.map(|c| c.pass));
        let (wr, ir) = (
            was.and_then(|c| c["reason"].as_str()).unwrap_or(""),
            is.map_or("", |c| c.reason.as_str()),
        );
        let mark = if wp != ip {
            same = false;
            "changed"
        } else if wr != ir {
            same = false;
            "reason changed"
        } else {
            "same"
        };
        println!("{id}: recorded {}, now {} ({mark})", shown(wp), shown(ip));
    }
    if let Some(c) = r
        .checks
        .iter()
        .find(|c| c.id.starts_with("judge.latency.wire"))
    {
        for e in c.detail["session_ends"].as_array().into_iter().flatten() {
            println!("session end: {e}");
        }
    }
    for n in &r.notes {
        println!("note: {n}");
    }
    Ok(same)
}
