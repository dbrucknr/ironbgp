//! `limits`: where ironbgpd gives out, and whether it does so safely.
//!
//! - `limits climb` takes the table through one size after another until
//!   something gives, and says which component it was;
//! - `limits exhaust` takes away the route limit, caps the daemon's memory,
//!   and reports what happens when it runs out;
//! - `limits bursts` makes bursts of changes on a full table, with the
//!   receiver reading normally, slowly or not at all;
//! - `limits peers` times urgent blocks to one receiver while a second one is
//!   well, is being sent the whole table, or has stopped reading;
//! - `limits controls` breaks each thing the checks look for, one at a time,
//!   and confirms that the right check fails.
//!
//! Every verdict rests on the client's own record of its requests and on what
//! the receiver was sent, never on what the daemon says it holds. See the crate
//! README.

#![forbid(unsafe_code)]

use std::{path::PathBuf, process::ExitCode, sync::atomic::Ordering, time::Duration};

use clap::{Args, Parser, Subcommand, ValueEnum as _};

#[path = "limits/bursts.rs"]
mod bursts;
#[path = "limits/client.rs"]
mod client;
#[path = "limits/climb.rs"]
mod climb;
#[path = "limits/controls.rs"]
mod controls;
#[path = "limits/daemon.rs"]
mod daemon;
#[path = "limits/exhaust.rs"]
mod exhaust;
#[path = "../shared/host.rs"]
mod host;
#[path = "limits/ledger.rs"]
mod ledger;
#[path = "limits/peers.rs"]
mod peers;
#[path = "limits/receiver.rs"]
mod receiver;
#[path = "limits/report.rs"]
mod report;
#[path = "limits/rig.rs"]
mod rig;
#[path = "limits/urgent.rs"]
mod urgent;
#[path = "limits/wire.rs"]
mod wire;
#[path = "../shared/workload.rs"]
mod workload;

use bursts::Reader;
use report::Case;
use rig::Sabotage;
use workload::Afi;

#[derive(Parser)]
#[command(about = "Where ironbgpd gives out, and whether it does so safely")]
struct Cli {
    #[command(subcommand)]
    what: What,
    #[command(flatten)]
    options: Options,
}

#[derive(Subcommand)]
enum What {
    /// One table size after another, stopping at the first that fails other
    /// than by late urgent blocks.
    Climb {
        #[arg(
            long,
            value_delimiter = ',',
            default_value = "2900000,4000000,6000000,8000000,10000000",
            value_parser = clap::value_parser!(u32).range(1..=i64::from(workload::MAX_BASE))
        )]
        steps: Vec<u32>,
        /// After the last step, go on in steps of this many routes until
        /// something gives.
        #[arg(long)]
        beyond: Option<u32>,
    },
    /// No route limit, and the daemon alone under a memory cap (a systemd
    /// user scope, without swap).
    Exhaust {
        #[arg(long)]
        memory_cap_mib: u32,
    },
    /// Bursts on a full table.
    Bursts {
        /// What the receiver does meanwhile.
        #[arg(
            long,
            value_delimiter = ',',
            default_value = "steady,slow,pause-short,pause-past-hold,silent-past-hold,during-load"
        )]
        readers: Vec<Reader>,
    },
    /// Two receivers: urgent blocks to the first, whatever the second does.
    Peers {
        /// Routes in the table, a daemon for each.
        #[arg(
            long,
            value_delimiter = ',',
            default_value = "100000,3000000",
            value_parser = clap::value_parser!(u32).range(1..=i64::from(workload::MAX_BASE))
        )]
        sizes: Vec<u32>,
        /// Rounds of the three conditions at each size.
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..))]
        rounds: u32,
        /// Seconds the second receiver is well, and does not read, in a round.
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u64).range(1..))]
        span_secs: u64,
    },
    /// Each fault the checks look for, made on purpose.
    Controls,
}

#[derive(Args, Clone, Debug)]
struct Options {
    /// Address family of the routes. The session runs over IPv4 either way.
    #[arg(long, global = true, value_enum, default_value = "ipv4")]
    family: Afi,
    #[arg(long, global = true, default_value = "target/release/ironbgpd")]
    ironbgpd_bin: PathBuf,
    /// Holds each case's daemon configuration and log, and the report.
    #[arg(long, global = true, default_value = "target/limits")]
    work_dir: PathBuf,
    /// More `[daemon]` lines, such as `forwarding_state_after_crash = "replay"`.
    #[arg(long, global = true)]
    daemon_setting: Vec<String>,
    /// Routes in one request. `climb` and `controls` need more than 8,000: they
    /// pass the route limit by that much with a single one.
    #[arg(long, global = true, default_value_t = 10_000, value_parser = clap::value_parser!(u32).range(1..))]
    batch: u32,
    /// How long the receiver has to hold the last requested state, once every
    /// request is answered (a climb's load: once the first is sent).
    #[arg(long, global = true, default_value_t = 120)]
    settle_secs: u64,
    /// Milliseconds between two urgent blocks.
    #[arg(long, global = true, default_value_t = 20, value_parser = clap::value_parser!(u64).range(1..))]
    urgent_interval_ms: u64,
    /// The p99 an urgent block must keep while routes are loaded or a burst
    /// runs, in milliseconds.
    #[arg(long, global = true, default_value_t = 500.0)]
    load_limit_ms: f64,
    /// The same on a full table with nothing else going on.
    #[arg(long, global = true, default_value_t = 100.0)]
    rest_limit_ms: f64,
    /// Kills the daemon if the host has less than this available.
    #[arg(long, global = true, default_value_t = 15)]
    min_available_gib: u64,
    /// climb: routes replaced, then withdrawn, at each step.
    #[arg(long, global = true, default_value_t = 100_000)]
    changes: u32,
    /// exhaust: stop after this many routes if nothing has given out.
    #[arg(long, global = true, default_value_t = 100_000_000)]
    exhaust_max: u32,
    /// bursts: routes in the table beforehand.
    #[arg(long, global = true, default_value_t = 2_900_000)]
    base: u32,
    /// bursts: the sizes, in routes.
    #[arg(
        long,
        global = true,
        value_delimiter = ',',
        default_value = "1000,10000,100000,1000000"
    )]
    bursts: Vec<u32>,
    /// bursts: connections, for the cases with several. 1 leaves those out.
    #[arg(long, global = true, default_value_t = 4, value_parser = clap::value_parser!(u32).range(1..=16))]
    connections: u32,
    /// The Hold Time the receiver offers (RFC 4271 §4.2: at least 3 s). The
    /// pauses are measured in it.
    #[arg(long, global = true, default_value_t = 15, value_parser = clap::value_parser!(u16).range(3..))]
    hold_secs: u16,
    /// The receiver's socket buffer, in octets: what a receiver that has
    /// stopped reading still takes.
    #[arg(long, global = true, default_value_t = 131_072)]
    receive_buffer: u32,
    /// bursts, slow reader: octets a second.
    #[arg(long, global = true, default_value_t = 1_000_000)]
    slow_rate: u32,
    /// bursts, slow reader: how long it stays slow.
    #[arg(long, global = true, default_value_t = 10)]
    slow_secs: u64,
    /// bursts: how far above its level before the bursts the daemon's memory
    /// may stay, in percent of that level plus `--memory-floor-mib`.
    #[arg(long, global = true, default_value_t = 5.0)]
    memory_tolerance_percent: f64,
    /// Allowed on top, for what doesn't grow with the table.
    #[arg(long, global = true, default_value_t = 16.0)]
    memory_floor_mib: f64,
    /// bursts: how long the memory has to come back.
    #[arg(long, global = true, default_value_t = 60)]
    memory_secs: u64,
}

impl Options {
    fn settle(&self) -> Duration {
        Duration::from_secs(self.settle_secs)
    }
}

/// Whether `what` can run with these options: better said now than after an
/// hour of loading.
fn runnable(what: &What, o: &Options) -> Result<(), String> {
    if matches!(what, What::Climb { .. } | What::Controls) && o.batch <= climb::HEADROOM {
        return Err(format!("--batch must be over {}", climb::HEADROOM));
    }
    Ok(())
}

/// What a later run needs to be comparable: no host name, user or path.
fn context(o: &Options) -> String {
    let run = |program: &str, args: &[&str]| {
        let out = std::process::Command::new(program).args(args).output();
        let out = out.ok().filter(|o| o.status.success())?;
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let commit = run("git", &["rev-parse", "HEAD"]).unwrap_or_else(|| "not recorded".into());
    let dirty = run("git", &["status", "--porcelain", "--untracked-files=no"]);
    let changed = dirty.is_some_and(|d| !d.is_empty());
    let cpu = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let cpu = cpu.lines().find_map(|l| l.strip_prefix("model name"));
    let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
    format!(
        "Run context: harness commit {commit}{}; CPU {}, {} threads, {}; load average at start {}; \
         family {}, {} routes a request, Hold Time {} s, receive buffer {} octets, {} s to settle, \
         extra daemon settings {:?}. The receiver is the harness's own (see the README).",
        if changed {
            " with uncommitted changes"
        } else {
            ""
        },
        cpu.map_or("not recorded", |c| c.trim_start_matches([' ', '\t', ':'])),
        std::thread::available_parallelism().map_or(0, std::num::NonZero::get),
        host::cpu_power_settings(),
        load.split(' ').next().unwrap_or("not recorded"),
        o.family.label(),
        o.batch,
        o.hold_secs,
        o.receive_buffer,
        o.settle_secs,
        o.daemon_setting,
    )
}

#[tokio::main]
async fn main() -> ExitCode {
    let Cli { what, options } = Cli::parse();
    if let Err(e) = runnable(&what, &options) {
        eprintln!("{e}");
        return ExitCode::FAILURE;
    }
    if let Err(e) = std::fs::create_dir_all(&options.work_dir) {
        eprintln!("{}: {e}", options.work_dir.display());
        return ExitCode::FAILURE;
    }
    let context = context(&options);
    println!("{context}");
    let guard = host::Guard::start(options.min_available_gib);
    let dir = |name: &str| options.work_dir.join(name);
    let none = Sabotage::default();
    let mut cases: Vec<Case> = Vec::new();
    let unwritten = std::cell::Cell::new(false);
    let write = |title: &str, columns: &[&'static str], cases: &[Case]| {
        let report = report::render(title, &context, columns, cases);
        if let Err(e) = std::fs::write(dir("results.md"), &report) {
            eprintln!("results.md: {e}");
            unwritten.set(true);
        }
        report
    };
    let report = match what {
        What::Climb { steps, beyond } => {
            let last = steps.iter().max().copied().unwrap_or(0);
            let more = beyond.into_iter().flat_map(|by| {
                (1..)
                    .map_while(move |k: u32| last.checked_add(by.max(1).checked_mul(k)?))
                    .take_while(|routes| *routes <= workload::MAX_BASE)
            });
            let mut report = String::new();
            for routes in steps.into_iter().chain(more) {
                println!("{routes} routes");
                let name = format!("{}-{routes}", options.family.label());
                let case = climb::step(&options, &guard, &dir(&name), routes, none).await;
                // Late blocks are a failure, but nothing has given out.
                let go_on =
                    case.error.is_none() && case.failed().iter().all(|f| *f == "block-latency");
                cases.push(case);
                report = write("Ceiling", climb::COLUMNS, &cases);
                if !go_on {
                    break;
                }
            }
            report
        }
        What::Exhaust { memory_cap_mib } => {
            let case = exhaust::run(&options, &guard, &dir("exhaust"), memory_cap_mib, None).await;
            cases.push(case);
            write("No route limit, capped memory", climb::COLUMNS, &cases)
        }
        What::Bursts { readers } => {
            let mut report = String::new();
            for reader in readers {
                let value = reader.to_possible_value();
                let name = value.as_ref().map_or("reader", |v| v.get_name());
                println!("receiver: {name}");
                let interference = bursts::Interference::None;
                cases.extend(
                    bursts::reader(&options, &guard, &dir(name), reader, none, interference).await,
                );
                report = write("Bursts", bursts::COLUMNS, &cases);
            }
            report
        }
        What::Peers {
            sizes,
            rounds,
            span_secs,
        } => {
            let plan = peers::Plan {
                rounds,
                span: Duration::from_secs(span_secs),
            };
            let mut report = String::new();
            for routes in sizes {
                println!("{routes} routes, two receivers");
                let dir = dir(&format!("peers-{}-{routes}", options.family.label()));
                let fault = peers::Fault::None;
                cases.push(peers::run(&options, &guard, &dir, routes, plan, none, fault).await);
                report = write("Two receivers", peers::COLUMNS, &cases);
            }
            report
        }
        What::Controls => return controls::run(&options, &guard, &context).await,
    };
    guard.dut_pid.store(0, Ordering::Relaxed);
    println!("\n{report}");
    if cases.iter().all(Case::passed) && !unwritten.get() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::{Cli, runnable};
    use clap::Parser as _;

    #[test]
    fn options_that_could_not_work_are_refused_before_anything_starts() {
        let starts = |args: &[&str]| {
            let args = ["limits"].iter().chain(args);
            Cli::try_parse_from(args).is_ok_and(|c| runnable(&c.what, &c.options).is_ok())
        };
        assert!(starts(&["climb"]) && starts(&["controls"]));
        assert!(!starts(&["climb", "--batch", "0"]));
        assert!(!starts(&[
            "exhaust",
            "--memory-cap-mib",
            "60",
            "--batch",
            "0"
        ]));
        assert!(!starts(&["climb", "--urgent-interval-ms", "0"]));
        // One request must be able to pass the limit by itself.
        assert!(!starts(&["climb", "--batch", "8000"]));
        assert!(starts(&["climb", "--batch", "8001"]));
        assert!(starts(&[
            "exhaust",
            "--memory-cap-mib",
            "60",
            "--batch",
            "100"
        ]));
    }
}
