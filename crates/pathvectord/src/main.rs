mod blackhole;
mod config;
mod daemon;
mod egress;
mod fib;
mod grpc;
mod lock_timing;
mod management;
mod metrics;
mod metrics_endpoint;
mod originated_next_hop;
mod originated_store;
mod outbound;
mod owner_only_file;
mod persistence;
mod planned_restart;
mod preflight;
mod proto;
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

const USAGE: &str = "usage: pathvectord <config.toml>\n       \
                     pathvectord check <config.toml>\n       \
                     pathvectord sidecar check|export|restore ...";

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(log_filter())
        .init();

    #[cfg(feature = "dhat-heap")]
    write_heap_profile_on_signal();

    let mut args = std::env::args().skip(1);
    let path = args.next().unwrap_or_else(|| {
        eprintln!("{USAGE}");
        std::process::exit(1);
    });
    match path.as_str() {
        "sidecar" => {
            match persistence::cli::run(&args.collect::<Vec<_>>()) {
                Ok(done) => println!("{done}"),
                Err(why) => {
                    eprintln!("{why}");
                    std::process::exit(1);
                }
            }
            return;
        }
        "check" => {
            let (Some(config), None) = (args.next(), args.next()) else {
                eprintln!("{USAGE}");
                std::process::exit(1);
            };
            std::process::exit(check(std::path::Path::new(&config)));
        }
        _ => {}
    }

    // Before anything with a side effect: nothing is bound, spawned or
    // written until the whole configuration, the sidecar's peers included,
    // has been found acceptable.
    let prepared = preflight::prepare(std::path::Path::new(&path), &validation::OsHost)
        .unwrap_or_else(|refused| {
            eprintln!("{refused}");
            std::process::exit(1);
        });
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
        eprintln!("cannot handle SIGINT and SIGTERM: {e}");
        std::process::exit(1);
    });

    // Returns if startup fails, something required is lost, or it is asked to
    // stop.
    match daemon::run(cfg, management, stop).await {
        daemon::Exit::Failed(failure) => {
            tracing::error!(%failure, "pathvectord exiting");
            std::process::exit(1);
        }
        daemon::Exit::Stopped(stopped) => std::process::exit(stopped.exit_code()),
    }
}

/// What the daemon logs: `RUST_LOG` when it names at least one valid
/// directive, otherwise WARN and above (ADR-078).
///
/// WARN rather than INFO because some INFO lines are written once per
/// received UPDATE or per single-route management call, so their number grows
/// with the table and with the peer's or the controller's choices. Every WARN
/// line asks an operator to act or check something, so none is hidden by
/// default (issue #489).
fn log_filter() -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::builder()
        .with_default_directive(tracing_subscriber::filter::LevelFilter::WARN.into())
        .from_env_lossy()
}

/// `pathvectord check <config>`: what a start would decide, without starting.
/// Prints every error and warning and returns the exit status: 0 if the
/// configuration may be started, 1 if not.
fn check(path: &std::path::Path) -> i32 {
    match preflight::prepare(path, &validation::OsHost) {
        Ok(prepared) => {
            for warning in prepared.warnings.warnings() {
                eprintln!("warning: {warning}");
            }
            println!(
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
            );
            0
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
        std::process::exit(0);
    });
}
