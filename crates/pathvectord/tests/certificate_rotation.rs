//! Issue #232: the certificate procedures in `crates/pathvectord/README.md`
//! ("Rotating certificates"), followed against the real daemon binary.
//!
//! Each step does what the README says: change files, restart where it says
//! to, then check which credentials work and which are refused. The process is
//! killed to restart it, which is the abrupt stop; a stop on SIGTERM is tested in `shutdown.rs`.

#[path = "common/ports.rs"]
mod ports;

use std::{
    process::{Child, Command},
    time::{Duration, Instant},
};

use pathvector_client::{
    ClientTls, DaemonClient, PathvectorClient,
    error::ClientError,
    test_pki::{Issued, TestCa},
    types::{Origin, OriginateRouteParams},
};
use tonic::Code;

// ── The daemon as an operator runs it ───────────────────────────────────────

struct Daemon {
    dir: tempfile::TempDir,
    port: u16,
    process: Option<Child>,
}

impl Daemon {
    fn new() -> Self {
        let port = ports::free_port();
        Self {
            dir: tempfile::tempdir().expect("config dir"),
            port,
            process: None,
        }
    }

    fn write(&self, name: &str, contents: &str) {
        std::fs::write(self.dir.path().join(name), contents).expect("write");
    }

    fn install_server(&self, server: &Issued) {
        self.write("server.pem", &server.certificate);
        self.write("server.key", &server.private_key);
    }

    fn configure(&self, write_clients: &[&str]) {
        let names: Vec<String> = write_clients
            .iter()
            .map(|n| format!("\"dns:{n}\""))
            .collect();
        self.write(
            "pathvectord.toml",
            &format!(
                r#"
[daemon]
local_as  = 65001
bgp_id    = "10.0.0.1"
grpc_port = {port}
bgp_port  = 0
# Not the main table: startup removes BGP routes it finds in this one.
fib_table = 4242
# Resolve there too, so the next hops stay unresolved (see `held`).
next_hop_table = 4242

[daemon.management.tls]
certificate   = "server.pem"
private_key   = "server.key"
client_ca     = "client-ca.pem"
write_clients = [{names}]
"#,
                port = self.port,
                names = names.join(", "),
            ),
        );
    }

    fn stop(&mut self) {
        if let Some(mut process) = self.process.take() {
            process.kill().expect("kill pathvectord");
            process.wait().expect("reap pathvectord");
        }
    }

    /// Starts the daemon again on its files and waits until it says that it
    /// listens.
    ///
    /// The management port was released for the daemon to bind, and another
    /// process can take it first, before the first start or while the daemon
    /// is stopped. A start the daemon reports that for is repeated on another
    /// port; only the port differs.
    fn restart(&mut self) {
        const ATTEMPTS: usize = 3;
        self.stop();
        let log = self.dir.path().join("pathvectord.log");
        for attempt in 1..=ATTEMPTS {
            let out = std::fs::File::create(&log).expect("daemon log");
            let process = Command::new(env!("CARGO_BIN_EXE_pathvectord"))
                .arg(self.dir.path().join("pathvectord.toml"))
                .env("RUST_LOG", "info")
                .stdout(out.try_clone().expect("daemon log"))
                .stderr(out)
                .spawn()
                .expect("start pathvectord");
            self.process = Some(process);

            // Only a daemon that says it listens is the one that answers.
            let deadline = Instant::now() + Duration::from_secs(30);
            let exited = loop {
                let said = std::fs::read_to_string(&log).unwrap_or_default();
                let exited = self
                    .process
                    .as_mut()
                    .and_then(|p| p.try_wait().expect("poll pathvectord"));
                if exited.is_none() && said.contains("gRPC management API listening") {
                    return;
                }
                if exited.is_some() {
                    break said;
                }
                assert!(
                    Instant::now() < deadline,
                    "pathvectord never listened:\n{said}"
                );
                std::thread::sleep(Duration::from_millis(20));
            };
            self.process = None;
            assert!(
                exited.contains("Address already in use") && attempt < ATTEMPTS,
                "pathvectord exited (start {attempt}):\n{exited}"
            );
            let config = self.dir.path().join("pathvectord.toml");
            let text = std::fs::read_to_string(&config).expect("config");
            let old = format!("grpc_port = {}\n", self.port);
            assert!(text.contains(&old), "{text}");
            self.port = ports::free_port();
            let new = format!("grpc_port = {}\n", self.port);
            std::fs::write(&config, text.replace(&old, &new)).expect("config");
        }
    }

    /// A client presenting `identity` and trusting the CA bundle `trust`.
    fn client(&self, trust: &str, identity: &Issued) -> PathvectorClient {
        PathvectorClient::connect_tls(self.url(), &tls(trust, identity)).expect("connect_tls")
    }

    fn url(&self) -> String {
        format!("https://127.0.0.1:{}", self.port)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.stop();
    }
}

fn tls(trust: &str, identity: &Issued) -> ClientTls {
    ClientTls::from_pem(
        trust,
        identity.certificate.clone(),
        identity.private_key.clone(),
    )
}

// ── What a client can do ────────────────────────────────────────────────────

/// What a permitted client originates.
const ALLOWED: &str = "192.0.2.0/24";
/// What a client that should be refused tries to originate.
const FORBIDDEN: &str = "198.51.100.0/24";

fn route(prefix: &str) -> OriginateRouteParams {
    OriginateRouteParams {
        prefix: prefix.to_owned(),
        next_hop: "10.0.0.1".to_owned(),
        origin: Origin::Igp,
        communities: vec![],
        large_communities: vec![],
        extended_communities: vec![],
        local_pref: None,
        med: None,
        next_hop_requirement: Default::default(),
    }
}

async fn originate(client: &mut PathvectorClient, prefix: &str) -> Result<(), ClientError> {
    tokio::time::timeout(
        Duration::from_secs(20),
        client.originate_route(route(prefix)),
    )
    .await
    .expect("the call returns")
    .map(|_| ())
}

/// Which of [`ALLOWED`] and [`FORBIDDEN`] the daemon holds a route for.
///
/// Asks for candidates, not `ListOriginatedRoutes`: that lists only routes with
/// a best path, and on Linux the next hop does not resolve in the empty
/// `next_hop_table`, so its answer is empty whatever has happened.
async fn held(client: &mut PathvectorClient) -> Vec<&'static str> {
    let mut held = Vec::new();
    for prefix in [ALLOWED, FORBIDDEN] {
        let candidates = client.list_candidates(prefix).await.expect("candidates");
        if !candidates.is_empty() {
            held.push(prefix);
        }
    }
    held
}

/// `client` can change state, and the change shows.
async fn assert_works(client: &mut PathvectorClient, who: &str) {
    // The first call after a restart may find the previous connection dead.
    let mut result = originate(client, ALLOWED).await;
    if matches!(&result, Err(ClientError::Rpc(s)) if s.code() != Code::PermissionDenied) {
        result = originate(client, ALLOWED).await;
    }
    assert!(result.is_ok(), "{who} should work: {result:?}");
    assert_eq!(held(client).await, [ALLOWED], "{who}: no visible effect");
}

/// `client` can neither read nor change anything; `witness` confirms the
/// latter. The witness must already see [`ALLOWED`]: one that sees nothing
/// would find any state "unchanged".
async fn assert_refused(client: &mut PathvectorClient, witness: &mut PathvectorClient, who: &str) {
    assert_eq!(held(witness).await, [ALLOWED], "{who}: blind witness");
    for _ in 0..2 {
        assert!(
            originate(client, FORBIDDEN).await.is_err(),
            "{who} could change state"
        );
        assert!(client.list_peers().await.is_err(), "{who} could read");
    }
    assert_eq!(held(witness).await, [ALLOWED], "{who} changed state");
}

// ── The procedures ──────────────────────────────────────────────────────────

/// "To replace the CA without locking anyone out", steps 1 to 4.
#[tokio::test]
async fn replacing_the_ca() {
    let old = TestCa::new("old CA");
    let new = TestCa::new("new CA");
    let both = format!("{}{}", old.certificate(), new.certificate());
    let old_client = old.client("operator.example");
    let new_client = new.client("operator.example");

    let mut daemon = Daemon::new();
    daemon.install_server(&old.server(&["127.0.0.1"]));
    daemon.write("client-ca.pem", old.certificate());
    daemon.configure(&["operator.example"]);
    daemon.restart();

    // 1. Every client trusts both CAs; they still hold old certificates.
    let mut holding_old = daemon.client(&both, &old_client);
    let mut holding_new = daemon.client(&both, &new_client);
    assert_works(&mut holding_old, "old certificate, before").await;
    assert_refused(
        &mut holding_new,
        &mut holding_old,
        "new certificate, before",
    )
    .await;

    // 2. Both CAs in client_ca, restart.
    daemon.write("client-ca.pem", &both);
    daemon.restart();
    let mut holding_old = daemon.client(&both, &old_client);
    let mut holding_new = daemon.client(&both, &new_client);
    assert_works(&mut holding_old, "old certificate, step 2").await;
    assert_works(&mut holding_new, "new certificate, step 2").await;

    // 3. Clients now have new certificates; the server certificate is
    //    reissued from the new CA. Restart.
    daemon.install_server(&new.server(&["127.0.0.1"]));
    daemon.restart();
    let mut holding_old = daemon.client(&both, &old_client);
    let mut holding_new = daemon.client(&both, &new_client);
    assert_works(&mut holding_new, "new certificate, step 3").await;
    assert_works(&mut holding_old, "old certificate, step 3").await;

    // 4. Remove the old CA, restart.
    daemon.write("client-ca.pem", new.certificate());
    daemon.restart();
    let mut fresh_new = daemon.client(&both, &new_client);
    assert_works(&mut fresh_new, "new certificate, step 4").await;
    // A client left open across the restart, and a new one.
    assert_refused(&mut holding_old, &mut fresh_new, "retired CA, open client").await;
    let mut fresh_old = daemon.client(&both, &old_client);
    assert_refused(&mut fresh_old, &mut fresh_new, "retired CA, new client").await;

    // "Then drop it from the clients' bundles."
    let mut trimmed = daemon.client(new.certificate(), &new_client);
    assert_works(&mut trimmed, "new certificate trusting only the new CA").await;
}

/// "Renew the server certificate": replace the files and restart.
#[tokio::test]
async fn renewing_the_server_certificate_takes_a_restart() {
    let ca = TestCa::new("management CA");
    let operator = ca.client("operator.example");
    let mut daemon = Daemon::new();
    daemon.install_server(&ca.server(&["127.0.0.1"]));
    daemon.write("client-ca.pem", ca.certificate());
    daemon.configure(&["operator.example"]);
    daemon.restart();

    // Only the renewed certificate has this name, which tells them apart.
    let renewed_only = tls(ca.certificate(), &operator).with_server_name("renewed.example");
    daemon.install_server(&ca.server(&["127.0.0.1", "renewed.example"]));

    let mut client = PathvectorClient::connect_tls(daemon.url(), &renewed_only).unwrap();
    assert!(
        client.list_peers().await.is_err(),
        "the running daemon picked up the new certificate"
    );

    daemon.restart();
    let mut client = PathvectorClient::connect_tls(daemon.url(), &renewed_only).unwrap();
    assert_works(&mut client, "after the restart").await;
}

/// "Renew a client certificate": no restart, and the old certificate is not
/// thereby retired.
#[tokio::test]
async fn renewing_a_client_certificate_takes_no_restart() {
    let ca = TestCa::new("management CA");
    let mut daemon = Daemon::new();
    daemon.install_server(&ca.server(&["127.0.0.1"]));
    daemon.write("client-ca.pem", ca.certificate());
    daemon.configure(&["operator.example"]);
    daemon.restart();

    let mut before = daemon.client(ca.certificate(), &ca.client("operator.example"));
    assert_works(&mut before, "first certificate").await;

    let mut renewed = daemon.client(ca.certificate(), &ca.client("operator.example"));
    assert_works(&mut renewed, "renewed certificate, same daemon process").await;
    assert_works(&mut before, "first certificate, still valid").await;

    // It stops working when it expires.
    let expired = ca.client_expired("operator.example");
    let mut expired = daemon.client(ca.certificate(), &expired);
    assert_refused(&mut expired, &mut renewed, "expired certificate").await;
}

/// "Retire a client certificate before it expires": a new name in, the old
/// name out, restart. Also what the restart forgets.
#[tokio::test]
async fn retiring_a_client_certificate() {
    let ca = TestCa::new("management CA");
    let lost = ca.client("operator.example");
    let replacement = ca.client("operator-2.example");
    let mut daemon = Daemon::new();
    daemon.install_server(&ca.server(&["127.0.0.1"]));
    daemon.write("client-ca.pem", ca.certificate());
    daemon.configure(&["operator.example"]);
    daemon.restart();

    let mut holding_lost = daemon.client(ca.certificate(), &lost);
    assert_works(&mut holding_lost, "before").await;

    daemon.configure(&["operator-2.example"]);
    daemon.restart();

    let mut holding_new = daemon.client(ca.certificate(), &replacement);
    // Originated routes do not survive the restart.
    assert!(held(&mut holding_new).await.is_empty());
    assert_works(&mut holding_new, "replacement").await;
    assert_refused(&mut holding_lost, &mut holding_new, "retired, open client").await;
    let mut fresh_lost = daemon.client(ca.certificate(), &lost);
    assert_refused(&mut fresh_lost, &mut holding_new, "retired, new client").await;
    // Refused as unlisted, not by accident of the connection.
    match originate(&mut fresh_lost, FORBIDDEN).await {
        Err(ClientError::Rpc(status)) => assert_eq!(status.code(), Code::PermissionDenied),
        other => panic!("{other:?}"),
    }
}
