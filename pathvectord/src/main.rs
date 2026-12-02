mod blackhole;
mod config;
mod daemon;
mod egress;
mod fib;
mod grpc;
mod lock_timing;
mod management;
mod metrics;
mod originated_next_hop;
mod outbound;
mod owner_only_file;
mod persistence;
mod proto;
mod shutdown;
mod supervision;

#[cfg(not(feature = "dhat-heap"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[cfg(feature = "dhat-heap")]
#[global_allocator]
static GLOBAL: dhat::Alloc = dhat::Alloc;

pub(crate) use daemon::{DaemonState, LOCAL_ORIGIN_PEER, RibSnapshot};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    #[cfg(feature = "dhat-heap")]
    write_heap_profile_on_signal();

    let mut args = std::env::args().skip(1);
    let path = args.next().unwrap_or_else(|| {
        eprintln!(
            "usage: pathvectord <config.toml>\n       pathvectord sidecar check|export|restore ..."
        );
        std::process::exit(1);
    });
    if path == "sidecar" {
        match persistence::cli::run(&args.collect::<Vec<_>>()) {
            Ok(done) => println!("{done}"),
            Err(why) => {
                eprintln!("{why}");
                std::process::exit(1);
            }
        }
        return;
    }

    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        eprintln!("failed to read {path}: {e}");
        std::process::exit(1);
    });

    let mut cfg: config::Config = toml::from_str(&text).unwrap_or_else(|e| {
        // Not `{e}`: toml's Display quotes the source line, which can hold
        // an md5_password.
        eprintln!(
            "failed to parse config {path}: {}",
            config::describe_toml_error(&e, Some(&text))
        );
        std::process::exit(1);
    });

    // Refused before anything is touched: guessing a table would change which
    // routes are advertised.
    if let Err(e) = cfg.daemon.fib_tables() {
        eprintln!("invalid config {path}: {e}");
        std::process::exit(1);
    }

    // Checked before anything with a side effect runs, so a configuration that
    // would expose the management API stops the daemon here.
    let config_dir = std::path::PathBuf::from(&path)
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .to_owned();
    let management = management::ManagementListener::load(
        &cfg.daemon.management,
        cfg.daemon.grpc_port,
        &config_dir,
    )
    .unwrap_or_else(|e| {
        eprintln!("invalid [daemon.management] in {path}: {e}");
        std::process::exit(1);
    });

    if cfg.daemon.fib_required && !cfg.daemon.fib_install {
        eprintln!(
            "invalid config {path}: [daemon] fib_required = true needs routes installed, \
             but fib_install = false"
        );
        std::process::exit(1);
    }

    cfg.daemon.fib_journal.get_or_insert_with(|| {
        let mut journal = std::ffi::OsString::from(&path);
        journal.push(".fib-journal");
        journal.into()
    });

    // Dynamic peers and policy changes are saved beside the config file. A
    // file that exists but cannot be used stops the start: running without it
    // would silently undo an operator's change, a restriction included.
    let store = persistence::DynamicPeerStore::beside_config(std::path::Path::new(&path));
    let saved = store.load().unwrap_or_else(|e| {
        let sidecar = store.path().display();
        eprintln!(
            "failed to load saved state from {sidecar}: {e}\n\
             Fix the file, replace it with a backup (pathvectord sidecar restore), or move it \
             aside to start without dynamic peers and stored policy changes."
        );
        std::process::exit(1);
    });
    if !saved.peers.is_empty() || !saved.policies.is_empty() {
        tracing::info!(
            dynamic_peers = saved.peers.len(),
            stored_policies = saved.policies.len(),
            "loaded saved state from sidecar"
        );
    }
    log_restore(&persistence::restore(&mut cfg, saved));
    cfg.sidecar_path = Some(store.path().to_path_buf());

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

/// Says where the sidecar and the config file disagree.
fn log_restore(report: &persistence::RestoreReport) {
    for peer in &report.shadowed {
        tracing::warn!(
            %peer,
            "the sidecar's entry for this peer has no effect: the config file names the \
             peer too and its settings are used"
        );
    }
    for (peer, direction, in_force) in &report.redefined {
        tracing::warn!(
            %peer,
            %direction,
            "the config file's value changed since a policy change was stored; where \
             the two disagree reject wins. In force: {in_force}"
        );
    }
    for (peer, direction) in &report.orphaned {
        tracing::warn!(
            %peer,
            %direction,
            "a stored policy change is for a peer that nothing defines; it is kept and \
             applies if the peer is defined again (ClearStoredPolicy removes it)"
        );
    }
}
