//! Issue #461: a request the daemon applies gets a response that a client with
//! gRPC's default limits can read, and a request it refuses for its size
//! changes nothing.
//!
//! `OriginateRoutes` used to answer each route with what every peer had for
//! it, so its response grew with routes times peers, and was built after the
//! batch was committed. A client then saw an error for a batch that had been
//! applied. The invariant here is ENGINEERING_PRINCIPLES.md's "a response must
//! fit within the limits of the requests it answers": whatever happened to a
//! batch is read back separately (`ListOriginatedRoutes`) and must match what
//! the response said.
//!
//! These tests talk to the daemon with tonic's generic client and a codec that
//! passes bytes through, so that what is sent and received is measured in
//! bytes, with tonic's default receive limit, and the messages are encoded
//! here from the field numbers in `management.proto`, not by the daemon's own
//! types.
//!
//! The peers are at 127.0.0.31 and up, which Linux has on loopback. macOS has
//! only 127.0.0.1 until the others are added (`sudo ifconfig lo0 alias
//! 127.0.0.31 up`, and so on).

mod common;

use std::net::{IpAddr, Ipv4Addr};
use std::time::{Duration, Instant};

use common::*;
use pathvector_client::{DaemonClient as _, types::SessionState};
use prost::Message as _;
use prost::bytes::{Buf as _, BufMut as _};
use tokio::net::TcpListener;

/// The largest message a tonic client or server receives unless told
/// otherwise (tonic 0.14 `codec::DEFAULT_MAX_RECV_MESSAGE_SIZE`), which other
/// gRPC implementations share: the limit of a client that changed nothing.
const DEFAULT_LIMIT: usize = 4 * 1024 * 1024;

const ORIGINATE_ROUTES: &str = "/pathvector.v1.OriginationService/OriginateRoutes";

// ── The messages, from management.proto ─────────────────────────────────────

/// `OriginateRouteRequest`, the fields these tests set.
#[derive(Clone, PartialEq, prost::Message)]
struct Entry {
    #[prost(string, tag = "1")]
    prefix: String,
    #[prost(string, tag = "2")]
    next_hop: String,
    #[prost(uint32, repeated, tag = "4")]
    communities: Vec<u32>,
    #[prost(uint32, optional, tag = "7")]
    local_pref: Option<u32>,
    #[prost(uint32, optional, tag = "8")]
    med: Option<u32>,
}

/// `OriginateRoutesRequest`.
#[derive(Clone, PartialEq, prost::Message)]
struct Batch {
    #[prost(message, repeated, tag = "1")]
    routes: Vec<Entry>,
}

/// `OriginateRoutesResponse`, the field these tests read.
#[derive(Clone, PartialEq, prost::Message)]
struct Outcome {
    #[prost(uint32, tag = "1")]
    count: u32,
}

/// The `i`th distinct /32 from 10.0.0.0, with a next hop the peers are sent
/// as it is (`originated_next_hop_v4 = "preserve"`).
fn entry(i: u32) -> Entry {
    Entry {
        prefix: format!("{}/32", Ipv4Addr::from(0x0a00_0000 + i)),
        next_hop: "192.0.2.1".to_owned(),
        ..Entry::default()
    }
}

/// `n` distinct routes.
fn batch_of(n: u32) -> Batch {
    Batch {
        routes: (0..n).map(entry).collect(),
    }
}

/// Absent, or a varint of 1 to 5 bytes; a present field adds its tag too.
const OPTIONAL: [Option<u32>; 6] = [
    None,
    Some(1),
    Some(200),
    Some(20_000),
    Some(3_000_000),
    Some(300_000_000),
];

/// A batch of distinct routes that encodes to exactly `target` bytes.
///
/// Minimal entries fill all but the last few bytes; the last entry is grown to
/// the exact size with communities (5 bytes each) and a MED and LOCAL_PREF of
/// 0 to 6 encoded bytes.
fn batch_of_size(target: usize) -> Batch {
    let field = |e: &Entry| prost::encoding::message::encoded_len(1, e);
    let mut routes = Vec::new();
    let mut size = 0;
    let mut i = 0;
    loop {
        let next = entry(i);
        if size + field(&next) + 64 > target {
            break;
        }
        size += field(&next);
        routes.push(next);
        i += 1;
    }
    let last = (0..16)
        .flat_map(|k| {
            OPTIONAL.into_iter().flat_map(move |med| {
                OPTIONAL.into_iter().map(move |local_pref| Entry {
                    // 64496 is a documentation AS (RFC 5398); 5 bytes as a varint.
                    communities: vec![(64_496 << 16) | 1; k],
                    med,
                    local_pref,
                    ..entry(i)
                })
            })
        })
        .find(|last| size + field(last) == target)
        .expect("some last entry makes the batch exactly the target size");
    routes.push(last);
    let batch = Batch { routes };
    assert_eq!(batch.encoded_len(), target);
    batch
}

/// What an `OriginateRoutesResponse` with `count` and EPHEMERAL persistence,
/// and nothing else, encodes to: field 1 `count`, field 2 `persistence`
/// (`PERSISTENCE_EPHEMERAL` = 1).
fn constant_response(count: u32) -> Vec<u8> {
    let mut bytes = vec![0x08];
    prost::encoding::encode_varint(u64::from(count), &mut bytes);
    bytes.extend([0x10, 0x01]);
    bytes
}

// ── A client that measures bytes ────────────────────────────────────────────

/// A codec that sends and receives messages as the bytes they are.
#[derive(Clone, Copy, Default)]
struct Raw;

impl tonic::codec::Codec for Raw {
    type Encode = Vec<u8>;
    type Decode = Vec<u8>;
    type Encoder = Raw;
    type Decoder = Raw;
    fn encoder(&mut self) -> Raw {
        Raw
    }
    fn decoder(&mut self) -> Raw {
        Raw
    }
}

impl tonic::codec::Encoder for Raw {
    type Item = Vec<u8>;
    type Error = tonic::Status;
    fn encode(
        &mut self,
        item: Vec<u8>,
        dst: &mut tonic::codec::EncodeBuf<'_>,
    ) -> Result<(), tonic::Status> {
        dst.put_slice(&item);
        Ok(())
    }
}

impl tonic::codec::Decoder for Raw {
    type Item = Vec<u8>;
    type Error = tonic::Status;
    fn decode(
        &mut self,
        src: &mut tonic::codec::DecodeBuf<'_>,
    ) -> Result<Option<Vec<u8>>, tonic::Status> {
        let mut bytes = vec![0; src.remaining()];
        src.copy_to_slice(&mut bytes);
        Ok(Some(bytes))
    }
}

/// Sends `request` as it is to `method`, with tonic's default limits: the
/// response is received only if it is at most [`DEFAULT_LIMIT`].
async fn call(
    daemon: &Daemon,
    method: &'static str,
    request: Vec<u8>,
) -> Result<Vec<u8>, tonic::Status> {
    let channel =
        tonic::transport::Endpoint::from_shared(format!("http://127.0.0.1:{}", daemon.grpc_port))
            .unwrap()
            .connect()
            .await
            .unwrap();
    let mut grpc = tonic::client::Grpc::new(channel);
    grpc.ready().await.unwrap();
    grpc.unary(
        tonic::Request::new(request),
        http::uri::PathAndQuery::from_static(method),
        Raw,
    )
    .await
    .map(tonic::Response::into_inner)
}

// ── Peers ───────────────────────────────────────────────────────────────────

fn peer_address(i: usize) -> Ipv4Addr {
    Ipv4Addr::new(127, 0, 0, 31 + u8::try_from(i).unwrap())
}

/// `n` external peers, each at its own loopback address, sent originated
/// routes with the next hop they were given.
async fn bind_peers(n: usize) -> Vec<FakePeer> {
    let mut peers = Vec::new();
    for i in 0..n {
        let address = peer_address(i);
        let listener = TcpListener::bind((address, 0)).await.unwrap_or_else(|e| {
            panic!(
                "cannot listen on {address}: {e}\n\
                 On macOS add it first: sudo ifconfig lo0 alias {address} up"
            )
        });
        peers.push(FakePeer(std::sync::Arc::new(listener)));
    }
    peers
}

/// Starts a daemon with `peers`, establishes every session, and keeps reading
/// them so that nothing the daemon sends waits on a peer.
async fn daemon_with(peers: &[FakePeer]) -> (Site, Daemon) {
    let tables: String = peers
        .iter()
        .map(|p| p.table("export_default = \"accept\"\noriginated_next_hop_v4 = \"preserve\""))
        .collect();
    let mut site = Site::new(tables);
    site.choose_metrics_port = true;
    let mut daemon = site.start().await;
    for peer in peers {
        let session = peer.accept().await;
        tokio::spawn(async move {
            use futures::StreamExt as _;
            // The whole session, not only its reader: dropping the writer
            // would close the peer's side of the connection.
            let mut session = session;
            while let Some(Ok(_)) = session.reader.next().await {}
        });
    }
    let want: Vec<IpAddr> = (0..peers.len()).map(|i| peer_address(i).into()).collect();
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let established: Vec<IpAddr> = daemon
            .client
            .list_peers()
            .await
            .unwrap()
            .into_iter()
            .filter(|p| p.session_state == SessionState::Established)
            .map(|p| p.address)
            .collect();
        if want.iter().all(|a| established.contains(a)) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "not every session came up: {established:?}\n{}",
            daemon.log_text()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (site, daemon)
}

/// The originated routes, read back with a separate, paged request.
async fn originated(daemon: &mut Daemon) -> Vec<pathvector_client::types::Route> {
    daemon.client.originated_routes().await.unwrap().routes
}

/// The value of `pathvectord_grpc_requests_too_large_total` for `method`, 0
/// while it has no series.
async fn too_large(daemon: &Daemon, method: &str) -> u64 {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", daemon.metrics_port))
        .await
        .unwrap();
    stream
        .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut text = String::new();
    tokio::time::timeout(TIMEOUT, stream.read_to_string(&mut text))
        .await
        .unwrap()
        .unwrap();
    let series = format!("pathvectord_grpc_requests_too_large_total{{method=\"{method}\"}} ");
    text.lines()
        .find_map(|line| line.strip_prefix(&series))
        .map_or(0, |value| value.trim().parse().unwrap())
}

// ── The tests ───────────────────────────────────────────────────────────────

/// A batch for which a response listing every peer's next hop per route would
/// be over 4 MiB, with four established peers, gets either a response a
/// default client reads, with every route applied, or a refusal with nothing
/// applied. Which one happened is read back separately.
#[tokio::test]
async fn a_batch_is_answered_within_the_default_limit_or_refused_whole() {
    const PEERS: usize = 4;
    const ROUTES: u32 = 50_000;
    let peers = bind_peers(PEERS).await;
    let (_site, mut daemon) = daemon_with(&peers).await;
    let batch = batch_of(ROUTES);
    let request = batch.encode_to_vec();
    assert!(
        request.len() < DEFAULT_LIMIT / 2,
        "the request is well inside the limit"
    );

    let outcome = call(&daemon, ORIGINATE_ROUTES, request).await;
    let listed = originated(&mut daemon).await;

    // That the peers were sent the routes, so a per-peer listing would have
    // been large: each route has an entry for every peer.
    let per_peer_listing: usize = listed
        .iter()
        .map(|r| {
            // OriginatedRouteResult { prefix = 1; repeated AdvertisedNextHop = 2 }
            let hops: usize = r
                .advertised_next_hops
                .iter()
                .map(|a| {
                    let inner =
                        2 + a.peer_address.to_string().len() + 2 + a.next_hop.to_string().len();
                    2 + inner
                })
                .sum();
            2 + 2 + r.prefix.to_string().len() + hops
        })
        .sum();
    match outcome {
        Ok(response) => {
            assert!(response.len() <= DEFAULT_LIMIT);
            assert_eq!(Outcome::decode(&response[..]).unwrap().count, ROUTES);
            assert_eq!(
                listed.len(),
                ROUTES as usize,
                "an accepted batch is applied whole"
            );
            assert!(
                listed.iter().all(|r| r.advertised_next_hops.len() == PEERS),
                "every peer has every route"
            );
            assert!(
                per_peer_listing > DEFAULT_LIMIT,
                "a response listing every peer would be over the limit ({per_peer_listing} bytes)"
            );
        }
        Err(status) => {
            assert!(
                listed.is_empty(),
                "refused with {status:?}, but {} of {ROUTES} routes were applied",
                listed.len()
            );
        }
    }
}

/// The largest request the daemon takes (4 MiB) is applied and answered
/// within a default client's limit; one byte more is refused, applies nothing,
/// and is counted. The response is the same few bytes whatever the number of
/// peers.
async fn the_request_limit_holds(peers: usize) {
    let peers = bind_peers(peers).await;
    let (_site, mut daemon) = daemon_with(&peers).await;
    assert_eq!(too_large(&daemon, ORIGINATE_ROUTES).await, 0);

    let over = batch_of_size(DEFAULT_LIMIT + 1).encode_to_vec();
    let refused = call(&daemon, ORIGINATE_ROUTES, over)
        .await
        .expect_err("a request over the limit is refused");
    assert_eq!(refused.code(), tonic::Code::OutOfRange, "{refused:?}");
    assert!(
        originated(&mut daemon).await.is_empty(),
        "nothing was applied"
    );
    assert_eq!(too_large(&daemon, ORIGINATE_ROUTES).await, 1);

    let largest = batch_of_size(DEFAULT_LIMIT);
    let count = u32::try_from(largest.routes.len()).unwrap();
    let response = call(&daemon, ORIGINATE_ROUTES, largest.encode_to_vec())
        .await
        .expect("a request at the limit is applied, and its response read");
    assert_eq!(response, constant_response(count));
    assert_eq!(originated(&mut daemon).await.len(), count as usize);
    assert_eq!(too_large(&daemon, ORIGINATE_ROUTES).await, 1);
}

#[tokio::test]
async fn the_request_limit_holds_with_one_peer() {
    the_request_limit_holds(1).await;
}

#[tokio::test]
async fn the_request_limit_holds_with_four_peers() {
    the_request_limit_holds(4).await;
}
