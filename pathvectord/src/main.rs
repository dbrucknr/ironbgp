mod blackhole;
mod config;
mod daemon;
mod egress;
mod fib;
mod grpc;
mod lock_timing;
mod management;
mod metrics;
mod outbound;
mod owner_only_file;
mod proto;
mod supervision;

#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

pub(crate) use daemon::{DaemonState, LOCAL_ORIGIN_PEER, RibSnapshot};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let path = std::env::args().nth(1).unwrap_or_else(|| {
        eprintln!("usage: pathvectord <config.toml>");
        std::process::exit(1);
    });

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

    // Derive the sidecar path from the config file's directory.  Peers added
    // via `add_peer` are persisted there and re-loaded on every startup.
    let sidecar_path = config_dir.join("dynamic_peers.toml");
    let store = config::DynamicPeerStore::new(sidecar_path.clone());
    let dynamic_peers = store.load();
    if !dynamic_peers.is_empty() {
        tracing::info!(
            count = dynamic_peers.len(),
            "loaded dynamic peers from sidecar"
        );
        for peer in dynamic_peers {
            if !cfg.peers.iter().any(|p| p.address == peer.address) {
                cfg.peers.push(peer);
            }
        }
    }
    cfg.sidecar_path = Some(sidecar_path);

    // Returns only if startup fails or something required is lost.
    let failure = daemon::run(cfg, management).await;
    tracing::error!(%failure, "pathvectord exiting");
    std::process::exit(1);
}
