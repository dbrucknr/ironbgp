//! Issue #232: the certificate procedures in `pathvectord/README.md`
//! ("Rotating certificates"), followed against the real daemon binary.
//!
//! Each step does what the README says: change files, restart where it says
//! to, then check which credentials work and which are refused. The process is
//! killed to restart it; the daemon has no coordinated shutdown.

use std::{
    net::{TcpListener, TcpStream},
    process::{Child, Command, Stdio},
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
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("a free port")
            .port();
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

    fn restart(&mut self) {
        self.stop();
        let process = Command::new(env!("CARGO_BIN_EXE_pathvectord"))
            .arg(self.dir.path().join("pathvectord.toml"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start pathvectord");
        self.process = Some(process);

        let deadline = Instant::now() + Duration::from_secs(30);
        while TcpStream::connect(("127.0.0.1", self.port)).is_err() {
            let exited = self
                .process
                .as_mut()
                .and_then(|p| p.try_wait().expect("poll pathvectord"));
            assert!(exited.is_none(), "pathvectord exited: {exited:?}");
            assert!(Instant::now() < deadline, "pathvectord never listened");
            std::thread::sleep(Duration::from_millis(20));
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
    }
}

async fn originate(client: &mut PathvectorClient, prefix: &str) -> Result<(), ClientError> {
    tokio::time::timeout(
        Duration::from_secs(20),
        client.originate_route(route(prefix)),
    )
    .await
    .expect("the call returns")
}

async fn originated(client: &mut PathvectorClient) -> Vec<String> {
    let mut prefixes: Vec<String> = client
        .list_originated_routes()
        .await
        .expect("list originated routes")
        .into_iter()
        .map(|route| route.prefix)
        .collect();
    prefixes.sort();
    prefixes
}

/// `client` can change state.
async fn assert_works(client: &mut PathvectorClient, who: &str) {
    // The first call after a restart may find the previous connection dead.
    let mut result = originate(client, "192.0.2.0/24").await;
    if matches!(&result, Err(ClientError::Rpc(s)) if s.code() != Code::PermissionDenied) {
        result = originate(client, "192.0.2.0/24").await;
    }
    assert!(result.is_ok(), "{who} should work: {result:?}");
}

/// `client` can neither read nor change anything; `witness` confirms the
/// latter.
async fn assert_refused(client: &mut PathvectorClient, witness: &mut PathvectorClient, who: &str) {
    let before = originated(witness).await;
    for _ in 0..2 {
        assert!(
            originate(client, "198.51.100.0/24").await.is_err(),
            "{who} could change state"
        );
        assert!(client.list_peers().await.is_err(), "{who} could read");
    }
    assert_eq!(originated(witness).await, before, "{who} changed state");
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
    assert_eq!(originated(&mut holding_lost).await, ["192.0.2.0/24"]);

    daemon.configure(&["operator-2.example"]);
    daemon.restart();

    let mut holding_new = daemon.client(ca.certificate(), &replacement);
    // Originated routes do not survive the restart.
    assert!(originated(&mut holding_new).await.is_empty());
    assert_refused(&mut holding_lost, &mut holding_new, "retired, open client").await;
    let mut fresh_lost = daemon.client(ca.certificate(), &lost);
    assert_refused(&mut fresh_lost, &mut holding_new, "retired, new client").await;
    // Refused as unlisted, not by accident of the connection.
    match originate(&mut fresh_lost, "198.51.100.0/24").await {
        Err(ClientError::Rpc(status)) => assert_eq!(status.code(), Code::PermissionDenied),
        other => panic!("{other:?}"),
    }
    assert_works(&mut holding_new, "replacement").await;
}
