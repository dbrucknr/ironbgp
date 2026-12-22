#![forbid(unsafe_code)]
mod blackhole;
mod config;
mod daemon;
mod egress;
mod fib;
mod grpc;
mod lock_timing;
#[cfg(test)]
mod log_capture;
mod log_output;
mod log_queue;
mod management;
mod metrics;
mod metrics_endpoint;
mod originated_next_hop;
mod originated_store;
mod otc_drops;
mod outbound;
mod owner_only_file;
mod panic_hook;
mod persistence;
mod planned_restart;
mod preflight;
mod proto;
mod restart_marker;
mod route_log;
mod shutdown;
mod supervision;
mod validation;

#[cfg(not(feature = "dhat-heap"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[cfg(feature = "dhat-heap")]
#[global_allocator]
static GLOBAL: dhat::Alloc = dhat::Alloc;

pub(crate) use daemon::{DaemonState, LOCAL_ORIGIN_PEER, RibSnapshot};

const USAGE: &str = "usage: ironbgpd <config.toml>\n       \
                     ironbgpd check <config.toml>\n       \
                     ironbgpd sidecar check|export|restore ...";

fn main() {
    // Before the runtime starts a thread: capabilities belong to a thread,
    // and a thread starts with those of the thread that made it
    // (`ironbgp_sys::capabilities`). The container image grants these as
    // permitted, not effective, file capabilities (#239).
    let capabilities = ironbgp_sys::raise_capabilities(&[
        ironbgp_sys::Capability::NetBindService,
        ironbgp_sys::Capability::NetAdmin,
    ]);
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build the Tokio runtime")
        .block_on(run(capabilities));
}

async fn run(capabilities: std::io::Result<ironbgp_sys::CapabilitySets>) {
    let mut args = std::env::args().skip(1);
    let path = args.next().unwrap_or_else(|| {
        eprintln!("{USAGE}");
        std::process::exit(1);
    });
    match path.as_str() {
        "sidecar" => {
            log_output::init_direct(log_filter());
            std::process::exit(match persistence::cli::run(&args.collect::<Vec<_>>()) {
                Ok(done) => say(done),
                Err(why) => {
                    eprintln!("{why}");
                    1
                }
            });
        }
        "check" => {
            log_output::init_direct(log_filter());
            let (Some(config), None) = (args.next(), args.next()) else {
                eprintln!("{USAGE}");
                std::process::exit(1);
            };
            std::process::exit(check(std::path::Path::new(&config)));
        }
        _ => {}
    }

    // From here the process ends through `log_output::exit` or `refuse`, or
    // by unwinding, each of which writes out what has been logged (ADR-094).
    let _flush = start_log();
    log_capabilities(&capabilities);

    #[cfg(feature = "dhat-heap")]
    write_heap_profile_on_signal();

    // A lab-judge negative control build (#287): say at start whether a
    // deliberate defect is on, so no run can mistake this binary for a real one.
    #[cfg(feature = "lab-mutants")]
    let _ = ironbgp_session::lab_mutant::active();

    // Before anything with a side effect: nothing is bound, spawned or
    // written until the whole configuration, the sidecar's peers included,
    // has been found acceptable.
    let prepared = preflight::prepare(std::path::Path::new(&path), &validation::OsHost)
        .unwrap_or_else(|refused| log_output::refuse(refused));
    for warning in prepared.warnings.warnings() {
        tracing::warn!("{warning}");
    }
    let preflight::Prepared {
        cfg,
        management,
        store,
        saved: (dynamic_peers, stored_policies),
        ..
    } = prepared;
    if dynamic_peers > 0 || stored_policies > 0 {
        tracing::info!(
            dynamic_peers,
            stored_policies,
            "loaded saved state from sidecar"
        );
    }
    // Older versions created the sidecar with the process's umask.
    store.restrict_access();

    // Before anything starts: from here a SIGINT or SIGTERM is a request to
    // stop, never the end of the process by itself.
    let stop = shutdown::StopRequests::install().unwrap_or_else(|e| {
        log_output::refuse(format_args!("cannot handle SIGINT and SIGTERM: {e}"))
    });

    // Returns if startup fails, something required is lost, or it is asked to
    // stop.
    log_output::exit(exit_status(daemon::run(cfg, management, stop).await));
}

/// Says which of the capabilities the daemon uses it holds. INFO: without
/// one, the bind or kernel write that needs it fails and says so itself.
fn log_capabilities(capabilities: &std::io::Result<ironbgp_sys::CapabilitySets>) {
    use ironbgp_sys::Capability::{NetAdmin, NetBindService};
    match capabilities {
        Ok(sets) => tracing::info!(
            net_bind_service = sets.is_effective(NetBindService),
            net_admin = sets.is_effective(NetAdmin),
            "effective capabilities"
        ),
        Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {}
        Err(e) => tracing::warn!(
            "could not make the permitted capabilities effective ({e}); binding \
             port 179 or writing kernel routes may fail"
        ),
    }
}

/// Starts the daemon's log. The panic hook comes first, so that a log that
/// cannot be started is reported like any other panic.
fn start_log() -> log_output::FlushOnDrop {
    panic_hook::install();
    log_output::init_queued(log_filter())
}

/// The process's exit status for how the daemon ended, logging a failure at
/// ERROR. `daemon/supervision_tests.rs` runs it in a child process.
fn exit_status(exit: daemon::Exit) -> i32 {
    match exit {
        daemon::Exit::Failed(failure) => {
            tracing::error!(%failure, "ironbgpd exiting");
            1
        }
        daemon::Exit::Stopped(stopped) => stopped.exit_code(),
    }
}

/// The filter with `RUST_LOG` unset, empty, or naming no valid directive:
/// WARN and above, the session lines at INFO (ADR-078, ADR-079), and the
/// originated-route summary at INFO, at most one line per
/// `route_log::SUMMARY_INTERVAL` (ADR-080). The per-route lines are DEBUG.
const DEFAULT_LOG_FILTER: &str = "warn,ironbgpd::session=info,ironbgpd::route=info";

/// What the daemon logs: `RUST_LOG` when it names at least one valid
/// directive, otherwise [`DEFAULT_LOG_FILTER`] (ADR-078, ADR-079, ADR-080).
///
/// WARN rather than INFO because an INFO line may be written per received
/// UPDATE in older versions, or per management call, and the default must hold
/// at any table size (issue #489). The session lines are the exception: one
/// per session established, ended, or NOTIFICATION, so their number follows
/// the peers' sessions, not the table (issue #258).
fn log_filter() -> tracing_subscriber::EnvFilter {
    log_filter_for(std::env::var("RUST_LOG").ok().as_deref())
}

fn log_filter_for(rust_log: Option<&str>) -> tracing_subscriber::EnvFilter {
    use tracing_subscriber::filter::Directive;
    let names_a_directive = rust_log.is_some_and(|value| {
        value
            .split(',')
            .map(str::trim)
            .any(|d| !d.is_empty() && d.parse::<Directive>().is_ok())
    });
    match rust_log {
        // Invalid directives beside a valid one are reported and skipped, as
        // `from_env_lossy` did.
        Some(value) if names_a_directive => {
            tracing_subscriber::EnvFilter::builder().parse_lossy(value)
        }
        _ => tracing_subscriber::EnvFilter::new(DEFAULT_LOG_FILTER),
    }
}

/// Prints a command's answer on standard output. Returns the exit status: 0,
/// or 1 if it could not be printed (a closed pipe, a full disk), since the
/// caller then has no answer.
fn say(answer: impl std::fmt::Display) -> i32 {
    use std::io::Write as _;
    let mut out = std::io::stdout();
    match writeln!(out, "{answer}").and_then(|()| out.flush()) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("cannot write to standard output: {e}");
            1
        }
    }
}

/// `ironbgpd check <config>`: what a start would decide, without starting.
/// Prints every error and warning and returns the exit status: 0 if the
/// configuration may be started, 1 if not.
fn check(path: &std::path::Path) -> i32 {
    match preflight::prepare(path, &validation::OsHost) {
        Ok(prepared) => {
            for warning in prepared.warnings.warnings() {
                eprintln!("warning: {warning}");
            }
            say(format_args!(
                "{}: ok ({} peer{}, {} warning{})",
                path.display(),
                prepared.cfg.peers.len(),
                if prepared.cfg.peers.len() == 1 {
                    ""
                } else {
                    "s"
                },
                prepared.warnings.warning_count(),
                if prepared.warnings.warning_count() == 1 {
                    ""
                } else {
                    "s"
                },
            ))
        }
        Err(refused) => {
            eprintln!("{refused}");
            1
        }
    }
}

/// Starts dhat's heap profiler and writes `dhat-heap.json` when the process
/// gets SIGINT or SIGTERM. The daemon has no signal handling of its own, so
/// without this the profile would never be written.
#[cfg(feature = "dhat-heap")]
fn write_heap_profile_on_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let profiler = dhat::Profiler::builder().trim_backtraces(Some(16)).build();
    tracing::warn!("dhat heap profiling is on; dhat-heap.json is written on SIGINT/SIGTERM");
    tokio::spawn(async move {
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        let mut int = signal(SignalKind::interrupt()).expect("SIGINT handler");
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
        drop(profiler);
        log_output::exit(0);
    });
}

#[cfg(test)]
mod log_filter_tests {
    //! ADR-078 and ADR-079: what the filter lets through, judged on lines of
    //! each kind the daemon writes, not on how the filter is built.

    use super::{DEFAULT_LOG_FILTER, log_filter_for};
    use crate::log_capture::capture;
    use ironbgp_session::transport::SESSION_LOG_TARGET;

    /// Logs one line of each kind and returns the messages that got through.
    fn passed(rust_log: Option<&str>) -> Vec<String> {
        let (captured, _guard) = capture(log_filter_for(rust_log));
        tracing::error!(target: "ironbgpd::daemon", "error");
        tracing::warn!(target: "ironbgpd::daemon", "warn");
        tracing::info!(target: "ironbgpd::daemon", "info");
        tracing::info!(target: SESSION_LOG_TARGET, "session info");
        tracing::debug!(target: SESSION_LOG_TARGET, "session debug");
        tracing::warn!(target: "ironbgp_session::transport", "session crate warn");
        tracing::info!(target: "ironbgp_session::transport", "session crate info");
        tracing::info!(target: "ironbgpd::route", "route info");
        tracing::debug!(target: "ironbgpd::route", "route debug");
        captured.lines().into_iter().map(|l| l.message).collect()
    }

    /// Unset, empty, or nothing valid: WARN and above, and the session lines
    /// at INFO. Nothing else at INFO (ADR-078's verdict still holds for it).
    #[test]
    fn the_default_is_warn_and_session_lines_at_info() {
        for rust_log in [None, Some(""), Some(" , "), Some("=-=")] {
            assert_eq!(
                passed(rust_log),
                [
                    "error",
                    "warn",
                    "session info",
                    "session crate warn",
                    "route info",
                ],
                "RUST_LOG={rust_log:?}"
            );
        }
        assert_eq!(
            DEFAULT_LOG_FILTER,
            "warn,ironbgpd::session=info,ironbgpd::route=info"
        );
    }

    /// A `RUST_LOG` that names a directive replaces the default whole.
    #[test]
    fn rust_log_replaces_the_default() {
        assert_eq!(passed(Some("error")), ["error"]);
        assert_eq!(
            passed(Some("info")),
            [
                "error",
                "warn",
                "info",
                "session info",
                "session crate warn",
                "session crate info",
                "route info",
            ]
        );
        // Per-route lines alone, on top of the default.
        assert_eq!(
            passed(Some("warn,ironbgpd::session=info,ironbgpd::route=debug")),
            [
                "error",
                "warn",
                "session info",
                "session crate warn",
                "route info",
                "route debug",
            ]
        );
        // An invalid directive beside a valid one is skipped.
        assert_eq!(passed(Some("error,=-=")), ["error"]);
    }

    /// The session span is at ERROR so that the default filter enables it,
    /// and the WARN lines inside it carry the peer (ADR-079).
    #[test]
    fn the_default_keeps_the_session_span_on_warn_lines() {
        let (captured, _guard) = capture(log_filter_for(None));
        let span = tracing::error_span!("session", peer = "192.0.2.1");
        span.in_scope(|| tracing::warn!(target: "ironbgp_session::transport", "inside"));
        let line = captured.one("inside");
        assert_eq!(line.spans.len(), 1, "{line:?}");
        assert_eq!(line.spans[0].0, "session");
        assert_eq!(
            line.spans[0].1.get("peer").map(String::as_str),
            Some("192.0.2.1")
        );
    }
}
