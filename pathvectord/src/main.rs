mod blackhole;
mod config;
mod daemon;
mod egress;
mod fib;
mod grpc;
mod lock_timing;
mod metrics;
mod outbound;
mod owner_only_file;
mod persistence;
mod proto;

#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

pub(crate) use daemon::{DaemonState, LOCAL_ORIGIN_PEER, RibSnapshot};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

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

    // Peers added with AddPeer are saved beside the config file. A file that
    // exists but cannot be used stops the start: running without them would
    // silently undo an operator's change.
    let store = persistence::DynamicPeerStore::beside_config(std::path::Path::new(&path));
    let saved = store.load().unwrap_or_else(|e| {
        let sidecar = store.path().display();
        eprintln!(
            "failed to load dynamic peers from {sidecar}: {e}\n\
             Fix the file, replace it with a backup (pathvectord sidecar restore), or move it \
             aside to start without dynamic peers."
        );
        std::process::exit(1);
    });
    if !saved.is_empty() {
        tracing::info!(count = saved.len(), "loaded dynamic peers from sidecar");
    }
    for peer in persistence::merge_dynamic_peers(&mut cfg, saved) {
        tracing::warn!(
            %peer,
            "the sidecar's entry for this peer has no effect: the config file names the \
             peer too and its settings are used"
        );
    }
    cfg.sidecar_path = Some(store.path().to_path_buf());

    daemon::run(cfg).await;
}
