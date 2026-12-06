//! The level-triggered reconcile workflow of `crates/pathvectord/PERSISTENCE.md`,
//! against the real binary.
//!
//! The controller here is generic: it holds a desired set of originated routes
//! and makes the daemon's inventory match it. Success is what the peer on
//! loopback holds from the UPDATEs it received, not what an RPC or the
//! inventory says.

mod common;

use std::{
    collections::BTreeMap,
    net::Ipv4Addr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use common::*;
use futures::StreamExt as _;
use pathvector_client::{
    PathvectorClient,
    error::ClientError,
    types::{DaemonInstanceId, LargeCommunity, Origin, OriginateRouteParams, Route},
};
use pathvector_session::message::{BgpMessage, PathAttribute, Prefix, UpdateMessage};
use pathvector_types::Nlri;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
};

/// The daemon's MinRouteAdvertisementInterval for external peers.
const MRAI: Duration = Duration::from_secs(30);

// ── The controller ──────────────────────────────────────────────────────────

/// Every attribute a request can set and the daemon keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Attributes {
    /// `None` when the request asked for this speaker (`""` or `::`).
    next_hop: Option<String>,
    origin: Origin,
    communities: Vec<u32>,
    large_communities: Vec<LargeCommunity>,
    extended_communities: Vec<[u8; 8]>,
    local_pref: Option<u32>,
    med: Option<u32>,
}

type Table = BTreeMap<String, Attributes>;

/// The daemon's spelling of a prefix: host bits cleared.
fn normalise(prefix: &str) -> String {
    if prefix.contains(':') {
        let nlri: Nlri<std::net::Ipv6Addr> = prefix.parse().unwrap();
        nlri.masked().to_string()
    } else {
        let nlri: Nlri<Ipv4Addr> = prefix.parse().unwrap();
        nlri.masked().to_string()
    }
}

fn wanted(routes: &[OriginateRouteParams]) -> Table {
    routes
        .iter()
        .map(|r| {
            let attributes = Attributes {
                next_hop: (!matches!(r.next_hop.as_str(), "" | "::")).then(|| r.next_hop.clone()),
                origin: r.origin,
                communities: r.communities.clone(),
                large_communities: r.large_communities.clone(),
                extended_communities: r.extended_communities.clone(),
                local_pref: r.local_pref,
                med: r.med,
            };
            (normalise(&r.prefix), attributes)
        })
        .collect()
}

fn found(routes: Vec<Route>) -> Table {
    routes
        .into_iter()
        .map(|r| {
            let attributes = Attributes {
                next_hop: r.next_hop.map(|a| a.to_string()),
                origin: r.origin,
                communities: r.communities,
                large_communities: r.large_communities,
                extended_communities: r.extended_communities,
                local_pref: r.local_pref,
                med: r.med,
            };
            (r.prefix.into(), attributes)
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
enum Pass {
    /// The inventory read at the end of the pass matches the desired set.
    Converged,
    /// Something changed under the pass; go round again.
    Again,
}

/// One pass: read, compare, change, read again. It keeps nothing between
/// passes, so nothing that happened in between can mislead it.
async fn pass(
    client: &mut PathvectorClient,
    desired: &[OriginateRouteParams],
) -> Result<Pass, ClientError> {
    match change(client, desired).await? {
        None => Ok(Pass::Converged),
        Some(instance) => confirm(client, instance, desired).await,
    }
}

/// The first half of a pass: reads the inventory and sends the differences.
/// `None` if there were none; otherwise the process that was read.
async fn change(
    client: &mut PathvectorClient,
    desired: &[OriginateRouteParams],
) -> Result<Option<Option<DaemonInstanceId>>, ClientError> {
    let before = client.originated_routes().await?;
    let actual = found(before.routes);
    let target = wanted(desired);

    let originate: Vec<_> = desired
        .iter()
        .filter(|r| actual.get(&normalise(&r.prefix)) != target.get(&normalise(&r.prefix)))
        .cloned()
        .collect();
    let withdraw: Vec<String> = actual
        .keys()
        .filter(|p| !target.contains_key(*p))
        .cloned()
        .collect();
    if originate.is_empty() && withdraw.is_empty() {
        return Ok(None);
    }
    if !originate.is_empty() {
        client.originate_routes(originate).await?;
    }
    if !withdraw.is_empty() {
        client.withdraw_originated_routes(withdraw).await?;
    }
    Ok(Some(before.daemon_instance_id))
}

/// The second half: reads again, from what must be the same process.
async fn confirm(
    client: &mut PathvectorClient,
    instance: Option<DaemonInstanceId>,
    desired: &[OriginateRouteParams],
) -> Result<Pass, ClientError> {
    let after = client.originated_routes().await?;
    if after.daemon_instance_id == instance && found(after.routes) == wanted(desired) {
        Ok(Pass::Converged)
    } else {
        Ok(Pass::Again)
    }
}

/// Passes until one converges. After an error nothing is assumed about what
/// the daemon did: the next pass reads it again.
async fn reconcile(client: &mut PathvectorClient, desired: &[OriginateRouteParams]) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let outcome = pass(client, desired).await;
        if matches!(outcome, Ok(Pass::Converged)) {
            return;
        }
        assert!(Instant::now() < deadline, "never converged: {outcome:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// ── What the peer holds ─────────────────────────────────────────────────────

/// The peer's view of the daemon's routes: communities by prefix. (The peer is
/// external, and the daemon sends no MED to external peers, so a community is
/// what shows a replacement on the wire.)
#[derive(Default)]
struct PeerTable(BTreeMap<String, Vec<u32>>);

impl PeerTable {
    fn apply(&mut self, update: &UpdateMessage) {
        let communities: Vec<u32> = update
            .attributes
            .iter()
            .find_map(|attribute| match attribute {
                PathAttribute::Communities(c) => Some(c.iter().map(|c| c.as_u32()).collect()),
                _ => None,
            })
            .unwrap_or_default();
        for nlri in &update.withdrawn {
            self.0.remove(&nlri.to_string());
        }
        for nlri in &update.announced {
            self.0.insert(nlri.to_string(), communities.clone());
        }
        let name = |p: &Prefix| match p {
            Prefix::V4(n) => n.to_string(),
            Prefix::V6(n) => n.to_string(),
        };
        for attribute in &update.attributes {
            match attribute {
                PathAttribute::MpReachNlri(reach) => {
                    for prefix in &reach.prefixes {
                        self.0.insert(name(prefix), communities.clone());
                    }
                }
                PathAttribute::MpUnreachNlri(unreach) => {
                    for prefix in &unreach.prefixes {
                        self.0.remove(&name(prefix));
                    }
                }
                _ => {}
            }
        }
    }

    /// Reads UPDATEs until the peer holds exactly `desired`.
    ///
    /// A replacement of a route already advertised to an external peer can wait
    /// for the 30 s MinRouteAdvertisementInterval (RFC 4271 §9.2.1.1), so this
    /// waits longer than that. Withdrawals do not wait.
    async fn expect(&mut self, session: &mut Session, desired: &[OriginateRouteParams]) {
        let target: BTreeMap<_, _> = desired
            .iter()
            .map(|r| (normalise(&r.prefix), r.communities.clone()))
            .collect();
        let deadline = tokio::time::Instant::now() + MRAI + TIMEOUT;
        while self.0 != target {
            let message = tokio::time::timeout_at(deadline, session.reader.next())
                .await
                .unwrap_or_else(|_| panic!("peer holds {:?}, wanted {target:?}", self.0))
                .expect("the daemon closed the connection")
                .expect("decode error");
            match message {
                BgpMessage::Update(update) => self.apply(&update),
                BgpMessage::Keepalive | BgpMessage::RouteRefresh(_) => {}
                other => panic!("unexpected {other:?}"),
            }
        }
    }
}

/// A route carrying `tag` as its community and as its MED.
fn tagged(prefix: &str, tag: u32) -> OriginateRouteParams {
    OriginateRouteParams {
        med: Some(tag),
        communities: vec![0x0001_0000 + tag],
        ..route(prefix)
    }
}

/// A daemon exporting everything to one peer, with the peer established.
async fn exporting_daemon() -> (Site, Daemon, RoutePeer, Session) {
    let peer = RoutePeer::bind().await;
    let site = peer.site("export_default = \"accept\"");
    let daemon = site.start().await;
    let mut session = peer.accept(&daemon).await;
    session.initial_update().await;
    (site, daemon, peer, session)
}

// ── Replacement, withdrawal, missed events ──────────────────────────────────

#[tokio::test]
async fn replacements_and_withdrawals_reach_the_peer() {
    let (_site, mut daemon, _peer, mut session) = exporting_daemon().await;
    let mut held = PeerTable::default();
    // Host bits set, as a caller may spell it.
    let first = [
        tagged("198.51.100.7/24", 10),
        tagged("203.0.113.0/24", 10),
        tagged("2001:db8:100::1/48", 10),
    ];
    reconcile(&mut daemon.client, &first).await;
    held.expect(&mut session, &first).await;
    // Converged means nothing to send the next time.
    assert_eq!(
        pass(&mut daemon.client, &first).await.unwrap(),
        Pass::Converged
    );

    // One route's attributes change, one is no longer wanted. The prefixes
    // alone would look unchanged for the first.
    let second = [
        tagged("198.51.100.0/24", 20),
        tagged("2001:db8:100::/48", 30),
    ];
    reconcile(&mut daemon.client, &second).await;
    held.expect(&mut session, &second).await;
}

/// Changes nothing told the controller about, with no restart: a route gone,
/// one replaced and one added. The last stands in for a request of the
/// controller's own that is applied late.
#[tokio::test]
async fn missed_changes_are_repaired_without_a_restart() {
    let (_site, mut daemon, _peer, mut session) = exporting_daemon().await;
    let mut held = PeerTable::default();
    let desired = [tagged("198.51.100.0/24", 10), tagged("203.0.113.0/24", 10)];
    reconcile(&mut daemon.client, &desired).await;
    held.expect(&mut session, &desired).await;
    let (instance, _) = daemon.originated().await;

    daemon
        .client
        .withdraw_originated_route("198.51.100.0/24")
        .await
        .unwrap();
    daemon
        .client
        .originate_routes(vec![
            tagged("203.0.113.0/24", 99),
            tagged("192.0.2.0/24", 10),
        ])
        .await
        .unwrap();

    reconcile(&mut daemon.client, &desired).await;
    held.expect(&mut session, &desired).await;
    assert_eq!(daemon.originated().await.0, instance, "no restart");
}

// ── An ambiguous outcome ────────────────────────────────────────────────────

/// Forwards to the daemon's management port until told to stop returning what
/// the daemon says.
struct DeafProxy {
    address: String,
    deaf: Arc<AtomicBool>,
}

impl DeafProxy {
    async fn to(upstream: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let deaf = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&deaf);
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let server = TcpStream::connect(("127.0.0.1", upstream)).await.unwrap();
                let (mut client_read, mut client_write) = client.into_split();
                let (mut server_read, mut server_write) = server.into_split();
                tokio::spawn(async move {
                    let _ = tokio::io::copy(&mut client_read, &mut server_write).await;
                });
                let flag = Arc::clone(&flag);
                tokio::spawn(async move {
                    let mut buffer = [0; 4096];
                    while let Ok(n @ 1..) = server_read.read(&mut buffer).await {
                        if !flag.load(Ordering::SeqCst)
                            && client_write.write_all(&buffer[..n]).await.is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });
        Self { address, deaf }
    }
}

/// The request reaches the daemon and its response is lost: the call fails and
/// the change is made. The controller learns which from the inventory.
#[tokio::test]
async fn a_lost_response_is_resolved_by_reading_again() {
    let (_site, mut daemon, _peer, mut session) = exporting_daemon().await;
    let mut held = PeerTable::default();
    let proxy = DeafProxy::to(daemon.grpc_port).await;
    let mut through_proxy = PathvectorClient::connect(proxy.address.clone()).unwrap();
    // Connect before the responses stop.
    through_proxy.originated_routes().await.unwrap();
    proxy.deaf.store(true, Ordering::SeqCst);
    let desired = [tagged("198.51.100.0/24", 10)];

    let call = tokio::time::timeout(
        Duration::from_secs(1),
        through_proxy.originate_routes(desired.to_vec()),
    )
    .await;

    assert!(
        call.is_err(),
        "the caller must not learn the outcome: {call:?}"
    );
    held.expect(&mut session, &desired).await;
    // Nothing is assumed: the next pass finds it done.
    assert_eq!(
        pass(&mut daemon.client, &desired).await.unwrap(),
        Pass::Converged
    );
}

/// The daemon restarts between a pass's changes and its confirming read: the
/// pass must not count, even if the new process happened to hold the same
/// routes.
#[tokio::test]
async fn a_restart_in_the_middle_of_a_pass_is_seen() {
    let (site, mut daemon, peer, _session) = exporting_daemon().await;
    let desired = [tagged("198.51.100.0/24", 10)];
    let instance = change(&mut daemon.client, &desired).await.unwrap().unwrap();
    daemon.kill();
    let mut daemon = site.start().await;
    let mut session = peer.accept(&daemon).await;
    session.initial_update().await;
    // Someone else has already put the same route into the new process.
    daemon
        .client
        .originate_routes(desired.to_vec())
        .await
        .unwrap();

    let outcome = confirm(&mut daemon.client, instance, &desired).await;

    assert_eq!(outcome.unwrap(), Pass::Again);
    reconcile(&mut daemon.client, &desired).await;
    PeerTable::default().expect(&mut session, &desired).await;
}

// ── Table size ──────────────────────────────────────────────────────────────

/// An inventory too large for one gRPC message (4 MiB) is still complete.
#[tokio::test]
async fn the_inventory_is_complete_beyond_one_message() {
    let site = Site::new("");
    let mut daemon = site.start().await;
    // About 200 bytes each on the wire, 30 000 of them: over 6 MiB.
    let desired: Vec<_> = (0..30_000_u32)
        .map(|i| OriginateRouteParams {
            communities: (0..40).map(|c| 0xFDE8_0000 + c).collect(),
            ..route(&format!("10.{}.{}.0/24", i / 256, i % 256))
        })
        .collect();
    for chunk in desired.chunks(5000) {
        daemon
            .client
            .originate_routes(chunk.to_vec())
            .await
            .unwrap();
    }

    let listed = found(daemon.client.originated_routes().await.unwrap().routes);

    assert_eq!(listed.len(), desired.len());
    assert!(listed == wanted(&desired), "attributes differ");
}
