//! Issue #624, ADR-096: how many management connections and requests the
//! daemon takes at once, and that every place is given back.
//!
//! The server is the daemon's own (`grpc::serve_on`), called over real
//! sockets. The runtime is single-threaded, so a [`Mutant`] that a test turns
//! on is seen by the server too.

use std::{convert::Infallible, future::Future, pin::pin};

use futures::{FutureExt as _, StreamExt as _};
use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    time::Instant,
};
use tonic::{Status, body::Body, codegen::Bytes, transport::Channel};
use tower_layer::Layer as _;
use tower_service::Service as _;

use super::*;
use crate::{
    daemon::mutants::{Mutant, activate},
    management::{
        CatchPanic, Connections, HandlerPanics, InProgress, RequestLimits,
        connections::MAX_STARTING,
        request_limits::{DISCARD_TIMEOUT, DISCARD_TIMEOUT_IN_TEST, Lane},
    },
    proto,
};

const WAIT: Duration = Duration::from_secs(20);
const ORIGINATE: &str = "/ironbgp.v1.OriginationService/OriginateRoute";
const WITHDRAW: &str = "/ironbgp.v1.OriginationService/WithdrawOriginatedRoute";
const ORIGINATE_BATCH: &str = "/ironbgp.v1.OriginationService/OriginateRoutes";
const ORIGINATE_URGENT: &str = "/ironbgp.v1.OriginationService/OriginateUrgentRoutes";
const WITHDRAW_BATCH: &str = "/ironbgp.v1.OriginationService/WithdrawOriginatedRoutes";
const WITHDRAW_URGENT: &str = "/ironbgp.v1.OriginationService/WithdrawUrgentRoutes";

fn plaintext(max_connections: usize) -> Daemon {
    Daemon::start(
        &format!("max_connections = {max_connections}"),
        Path::new(""),
    )
}

fn mutual_tls(pki: &Pki, max_connections: usize) -> Daemon {
    Daemon::start(
        &format!("max_connections = {max_connections}\n{TLS_TABLE}"),
        pki.dir(),
    )
}

impl Daemon {
    fn port(&self) -> u16 {
        self.url.rsplit(':').next().unwrap().parse().unwrap()
    }

    /// A TCP connection to the management port, on which nothing is sent.
    async fn dial(&self) -> TcpStream {
        TcpStream::connect(("127.0.0.1", self.port()))
            .await
            .unwrap()
    }

    fn client(&self) -> IronbgpClient {
        IronbgpClient::connect(self.url.clone()).unwrap()
    }
}

/// Waits for the daemon to close `stream`, which it has sent nothing but
/// HTTP/2 frames or a TLS alert on.
async fn closed(stream: &mut TcpStream) {
    let mut read = Vec::new();
    // A reset is a close too.
    let _ = tokio::time::timeout(WAIT, stream.read_to_end(&mut read))
        .await
        .expect("the daemon keeps the connection open");
}

fn is_open(stream: &mut TcpStream) -> bool {
    matches!(stream.read(&mut [0; 1]).now_or_never(), None | Some(Ok(1)))
}

/// A client that gets through, trying until one does: for after a place has
/// been given back, which the test cannot see happen.
async fn connects(connect: impl Fn() -> IronbgpClient) -> IronbgpClient {
    let deadline = Instant::now() + WAIT;
    loop {
        let mut client = connect();
        match client.list_peers().await {
            Ok(_) => return client,
            Err(e) => assert!(Instant::now() < deadline, "no place was given back: {e:?}"),
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

struct Metrics(Snapshotter, metrics::LocalRecorderGuard<'static>);

/// The metrics written on this thread while this lives.
fn metrics() -> Metrics {
    let recorder: &'static DebuggingRecorder = Box::leak(Box::default());
    Metrics(
        recorder.snapshotter(),
        metrics::set_default_local_recorder(recorder),
    )
}

impl Metrics {
    /// The series `name{label}`; `label` is the only label's value. Draws the
    /// counters down, so each is what was counted since the last look.
    fn read(&self, name: &str, label: Option<&str>) -> Option<f64> {
        let _ = &self.1;
        self.0
            .snapshot()
            .into_vec()
            .into_iter()
            .find(|(key, ..)| {
                key.key().name() == name
                    && key.key().labels().next().map(metrics::Label::value) == label
            })
            .map(|(.., value)| match value {
                #[expect(clippy::cast_precision_loss, reason = "small counts")]
                DebugValue::Counter(n) => n as f64,
                DebugValue::Gauge(n) => n.into_inner(),
                DebugValue::Histogram(_) => panic!("{name} is a histogram"),
            })
    }
}

const REFUSED: &str = "ironbgpd_management_connections_refused_total";

// ── Connections ─────────────────────────────────────────────────────────────

/// Two places: the third client is closed, the first two go on working, and
/// one that leaves gives its place to the next.
async fn the_cap_holds(max: u8) {
    let metrics = metrics();
    let daemon = plaintext(max.into());
    let mut open = Vec::new();
    for _ in 0..max {
        let mut client = daemon.client();
        client.list_peers().await.unwrap();
        open.push(client);
    }
    assert_eq!(
        metrics.read("ironbgpd_management_connections", None),
        Some(f64::from(max))
    );

    let refused = daemon.client().list_peers().await;
    assert!(refused.is_err(), "one more was served: {refused:?}");
    assert!(metrics.read(REFUSED, Some("max_connections")) >= Some(1.0));
    for client in &mut open {
        client
            .originate_route(route("192.0.2.0/24"))
            .await
            .expect("a client that was connected keeps its connection");
    }

    open.pop();
    connects(|| daemon.client()).await;

    open.clear();
    let deadline = Instant::now() + WAIT;
    while metrics.read("ironbgpd_management_connections", None) != Some(0.0) {
        assert!(Instant::now() < deadline, "the gauge counts closed ones");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn past_the_cap_a_connection_is_closed_and_those_open_stay() {
    the_cap_holds(2).await;
}

#[tokio::test]
async fn a_cap_of_one_holds() {
    the_cap_holds(1).await;
}

/// What a client over the cap is told: its connection closed. tonic reports
/// that as `UNKNOWN`, where it reports a server that is not there as
/// `UNAVAILABLE`; either is a transport failure and not a status of ours.
#[tokio::test]
async fn a_refused_client_sees_a_transport_failure() {
    let daemon = plaintext(1);
    let _open = connects(|| daemon.client()).await;
    for _ in 0..20 {
        let refused = daemon.client().list_peers().await.map(drop);
        let refused = code(&refused);
        assert!(
            matches!(refused, Some(Code::Unavailable | Code::Unknown)),
            "{refused:?}"
        );
    }
}

#[tokio::test]
#[should_panic(expected = "one more was served")]
async fn control_no_cap() {
    let _mutant = activate(Mutant::ConnectionsUnlimited);
    the_cap_holds(2).await;
}

/// Connections that send nothing hold every place there is for starting ones.
/// A client still gets in, and the oldest connection makes way for it.
async fn idle_connections_do_not_keep_a_client_out(
    daemon: Daemon,
    connect: impl Fn() -> IronbgpClient,
) {
    let metrics = metrics();
    let mut idle = Vec::new();
    for _ in 0..MAX_STARTING {
        idle.push(daemon.dial().await);
    }
    let mut client = connect();
    tokio::time::timeout(Duration::from_secs(5), client.list_peers())
        .await
        .expect("answered before any idle connection has timed out")
        .expect("the client was let in");

    closed(&mut idle[0]).await;
    for (i, stream) in idle.iter_mut().enumerate().skip(1) {
        assert!(is_open(stream), "connection {i} was closed too");
    }
    // Far more than there are places: the client keeps its connection.
    for _ in 0..3 * MAX_STARTING {
        idle.push(daemon.dial().await);
    }
    closed(&mut idle[MAX_STARTING]).await;
    client.list_peers().await.unwrap();
    assert!(metrics.read(REFUSED, Some("displaced")) >= Some(2.0));
}

#[tokio::test]
async fn idle_connections_do_not_keep_a_client_out_in_plaintext() {
    let daemon = plaintext(1);
    let url = daemon.url.clone();
    idle_connections_do_not_keep_a_client_out(daemon, || {
        IronbgpClient::connect(url.clone()).unwrap()
    })
    .await;
}

#[tokio::test]
async fn connections_without_a_handshake_do_not_keep_a_client_out() {
    let pki = Pki::new();
    let daemon = mutual_tls(&pki, 1);
    let url = daemon.url.clone();
    let tls = pki.client_tls(&pki.operator);
    idle_connections_do_not_keep_a_client_out(daemon, || {
        IronbgpClient::connect_tls(url.clone(), &tls).unwrap()
    })
    .await;
}

#[tokio::test]
#[should_panic(expected = "the client was let in")]
async fn control_the_newest_is_displaced() {
    let _mutant = activate(Mutant::NewestDisplaced);
    let daemon = plaintext(1);
    let url = daemon.url.clone();
    idle_connections_do_not_keep_a_client_out(daemon, || {
        IronbgpClient::connect(url.clone()).unwrap()
    })
    .await;
}

/// Every way a connection can fail to start, each more often than there are
/// places: afterwards every place can still be used.
async fn failed_starts_give_their_places_back() {
    let metrics = metrics();
    let pki = Pki::new();
    let daemon = mutual_tls(&pki, 3);

    // Not TLS at all.
    for _ in 0..4 {
        let mut stream = daemon.dial().await;
        stream.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
        closed(&mut stream).await;
    }
    // A certificate from another CA.
    let stranger = TestCa::new("another CA").client("operator.example");
    for _ in 0..4 {
        let tls = pki.client_tls(&stranger);
        let refused = IronbgpClient::connect_tls(daemon.url.clone(), &tls)
            .unwrap()
            .list_peers()
            .await;
        assert!(refused.is_err(), "{refused:?}");
    }
    // Gone before it has sent anything.
    for _ in 0..4 {
        drop(daemon.dial().await);
    }

    let mut open = Vec::new();
    for _ in 0..3 {
        let tls = pki.client_tls(&pki.operator);
        open.push(connects(|| IronbgpClient::connect_tls(daemon.url.clone(), &tls).unwrap()).await);
    }
    assert!(metrics.read(REFUSED, Some("start_failed")) >= Some(12.0));
}

#[tokio::test]
async fn failed_handshakes_give_their_places_back() {
    failed_starts_give_their_places_back().await;
}

#[tokio::test(start_paused = true)]
#[should_panic(expected = "no place was given back")]
async fn control_a_failed_handshake_leaks_its_place() {
    let _mutant = activate(Mutant::PlaceLeakedOnFailedStart);
    failed_starts_give_their_places_back().await;
}

/// The stream itself, without a server behind it.
async fn listen(max: usize) -> (u16, Connections) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (port, Connections::new(listener, None, max))
}

const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

async fn says_hello(port: u16) -> TcpStream {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream.write_all(PREFACE).await.unwrap();
    stream
}

/// Ten seconds to start, whatever was sent: nothing, or all but the last octet
/// of the preface. Then the connection is closed and counted.
#[tokio::test(start_paused = true)]
async fn a_connection_that_never_starts_is_closed_after_ten_seconds() {
    let metrics = metrics();
    let (port, connections) = listen(1).await;
    let serving = tokio::spawn(async move {
        let mut connections = pin!(connections.stream());
        connections.next().await
    });
    let began = Instant::now();
    let mut silent = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut partial = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    partial.write_all(&PREFACE[..23]).await.unwrap();
    closed(&mut silent).await;
    closed(&mut partial).await;
    let took = began.elapsed();
    assert!(
        (Duration::from_secs(10)..Duration::from_secs(11)).contains(&took),
        "{took:?}"
    );
    assert_eq!(metrics.read(REFUSED, Some("start_timeout")), Some(2.0));
    assert!(!serving.is_finished(), "one of them was served");
}

/// A connection whose task panics, and one whose start does, give their places
/// back: with one place, the next connection is served.
#[tokio::test]
async fn a_panic_gives_the_place_back() {
    let metrics = metrics();
    let (port, mut connections) = listen(1).await;
    connections.panic_while_starting();
    let mut connections = pin!(connections.stream());

    let _first = says_hello(port).await;
    let first = connections.next().await.unwrap().unwrap();
    let panicked = tokio::spawn(async move {
        let _connection = first;
        panic!("injected: the connection's task");
    });
    assert!(panicked.await.unwrap_err().is_panic());

    let _second = says_hello(port).await;
    tokio::time::timeout(WAIT, connections.next())
        .await
        .expect("the place was given back");
    // The start that panicked failed; nothing displaced it.
    assert_eq!(metrics.read(REFUSED, Some("start_failed")), Some(1.0));
}

/// What the client sent first reaches the server whole, however small the
/// reads, and what follows it after it.
#[tokio::test]
async fn the_preface_is_passed_on() {
    let (port, connections) = listen(1).await;
    let mut connections = pin!(connections.stream());
    let mut client = says_hello(port).await;
    client.write_all(b"and the rest").await.unwrap();
    client.shutdown().await.unwrap();
    let mut connection = connections.next().await.unwrap().unwrap();
    let mut read = Vec::new();
    let mut octets = [0; 5];
    loop {
        match connection.read(&mut octets).await.unwrap() {
            0 => break,
            n => read.extend_from_slice(&octets[..n]),
        }
    }
    assert_eq!(read, [PREFACE, b"and the rest"].concat());
}

/// The kernel probes a quiet connection, so one whose host has vanished ends.
/// `/proc/net/tcp` shows the timer that is running on a socket: 2 is
/// keepalive, with the time left in hundredths of a second.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_quiet_connection_is_probed_by_the_kernel() {
    let daemon = plaintext(1);
    let mut client = daemon.client();
    client.list_peers().await.unwrap();

    let local = format!(":{:04X}", daemon.port());
    let deadline = Instant::now() + WAIT;
    let left = loop {
        let table = std::fs::read_to_string("/proc/net/tcp").unwrap();
        let timer = table.lines().find_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            // Established (01), from the daemon's end.
            (fields[1].ends_with(&local) && fields[3] == "01").then(|| fields[5].to_owned())
        });
        let timer = timer.expect("the connection is established");
        // Until what was sent has been acknowledged, another timer runs.
        if let Some(left) = timer.strip_prefix("02:") {
            break u64::from_str_radix(left, 16).unwrap();
        }
        assert!(Instant::now() < deadline, "no keepalive timer: {timer}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(
        (3_000..=6_100).contains(&left),
        "first probe in {left}/100 s"
    );
}

// ── Requests ────────────────────────────────────────────────────────────────

async fn channel(daemon: &Daemon) -> Channel {
    Channel::from_shared(daemon.url.clone())
        .unwrap()
        .connect()
        .await
        .unwrap()
}

/// Calls `path` with a message that never arrives. The call stays in progress
/// until what this returns is dropped, or has ended if it was refused.
fn stalled(channel: &Channel, path: &'static str) -> tokio::task::JoinHandle<Status> {
    let mut client = tonic::client::Grpc::new(channel.clone());
    tokio::spawn(async move {
        client.ready().await.unwrap();
        let codec =
            tonic_prost::ProstCodec::<proto::ListPeersRequest, proto::ListPeersResponse>::default();
        let request = tonic::Request::new(futures::stream::pending());
        match client
            .streaming(request, http::uri::PathAndQuery::from_static(path), codec)
            .await
        {
            Err(status) => status,
            Ok(_) => panic!("{path} was answered without a message"),
        }
    })
}

/// Calls `path` with `message` over `channel`.
async fn unary<Q, A>(channel: &Channel, path: &'static str, message: Q) -> Result<A, Status>
where
    Q: prost::Message + Send + Sync + 'static,
    A: prost::Message + Default + Send + Sync + 'static,
{
    let mut client = tonic::client::Grpc::new(channel.clone());
    client.ready().await.unwrap();
    client
        .unary(
            tonic::Request::new(message),
            http::uri::PathAndQuery::from_static(path),
            tonic_prost::ProstCodec::<Q, A>::default(),
        )
        .await
        .map(tonic::Response::into_inner)
}

fn batch(prefixes: impl IntoIterator<Item = String>) -> Vec<OriginateRouteParams> {
    prefixes.into_iter().map(|p| route(&p)).collect()
}

/// Waits until calls to `path` are refused: those sent before have arrived.
async fn until_refused(channel: &Channel, path: &'static str) -> Status {
    let deadline = Instant::now() + WAIT;
    loop {
        let mut call = stalled(channel, path);
        // One that is refused is answered once the daemon has stopped waiting
        // for its message; one that is not never is.
        if let Ok(status) = tokio::time::timeout(2 * DISCARD_TIMEOUT, &mut call).await {
            return status.unwrap();
        }
        call.abort();
        assert!(Instant::now() < deadline, "{path} is never refused");
    }
}

/// Every lane but the withdrawals' filled over **one** connection. A
/// withdrawal sent on that same connection, single or by `batch`, is accepted; an
/// origination is refused with a status of its own and changes nothing.
async fn a_withdrawal_gets_through(batch: Option<&'static str>) {
    let metrics = metrics();
    let daemon = plaintext(2);
    let busy = channel(&daemon).await;
    let mut calls = Vec::new();
    for (path, lane) in [
        (ORIGINATE, Lane::Originate),
        (ORIGINATE_BATCH, Lane::OriginateBatch),
        (ORIGINATE_URGENT, Lane::OriginateUrgent),
        ("/ironbgp.v1.PeerService/CompleteReplay", Lane::OtherWrite),
        ("/ironbgp.v1.RibService/ListRoutes", Lane::Read),
        ("/ironbgp.v1.PeerService/WatchPeers", Lane::Watch),
        ("/ironbgp.v1.RibService/WatchRoutes", Lane::WatchRoutes),
    ] {
        calls.extend((0..lane.places()).map(|_| stalled(&busy, path)));
    }
    for (path, kind) in [
        (ORIGINATE, "originate"),
        (ORIGINATE_BATCH, "originate_batch"),
        (ORIGINATE_URGENT, "originate_urgent"),
    ] {
        let status = until_refused(&busy, path).await;
        assert_eq!(status.code(), Code::Aborted, "{status:?}");
        assert!(status.message().contains(path), "{status:?}");
        assert!(status.message().contains("nothing"), "{status:?}");
        assert!(
            metrics.read("ironbgpd_management_requests_refused_total", Some(kind)) >= Some(1.0)
        );
    }

    // The same calls with their messages, as a controller makes them.
    let refused = unary::<_, proto::OriginateRouteResponse>(
        &busy,
        ORIGINATE,
        proto::OriginateRouteRequest {
            prefix: "192.0.2.0/24".to_owned(),
            next_hop: "10.0.0.1".to_owned(),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code(), Code::Aborted, "{refused:?}");
    assert_eq!(daemon.routing().await.originated, [ORIGINATED]);

    if let Some(batch) = batch {
        unary::<_, proto::WithdrawOriginatedRoutesResponse>(
            &busy,
            batch,
            proto::WithdrawOriginatedRoutesRequest {
                prefixes: vec![ORIGINATED.to_owned()],
                expect_daemon_instance_id: None,
            },
        )
        .await
        .expect("a batch of withdrawals is accepted");
    } else {
        unary::<_, proto::WithdrawOriginatedRouteResponse>(
            &busy,
            "/ironbgp.v1.OriginationService/WithdrawOriginatedRoute",
            proto::WithdrawOriginatedRouteRequest {
                prefix: ORIGINATED.to_owned(),
                expect_daemon_instance_id: None,
            },
        )
        .await
        .expect("a withdrawal is accepted");
    }
    assert_eq!(daemon.routing().await.originated, [""; 0]);
    assert!(
        calls.iter().all(|call| !call.is_finished()),
        "the lanes were not full"
    );
}

#[tokio::test]
async fn a_withdrawal_gets_through_while_everything_else_is_at_its_limit() {
    a_withdrawal_gets_through(None).await;
}

#[tokio::test]
async fn a_batch_of_withdrawals_gets_through_while_everything_else_is_at_its_limit() {
    a_withdrawal_gets_through(Some(WITHDRAW_BATCH)).await;
}

#[tokio::test]
async fn an_urgent_withdrawal_gets_through_while_everything_else_is_at_its_limit() {
    a_withdrawal_gets_through(Some(WITHDRAW_URGENT)).await;
}

#[tokio::test]
#[should_panic(expected = "a batch of withdrawals is accepted")]
async fn control_urgent_withdrawals_share_the_originations_places() {
    let _mutant = activate(Mutant::WithdrawalsShareLanes);
    a_withdrawal_gets_through(Some(WITHDRAW_URGENT)).await;
}

/// Ordinary batches, of both kinds, do not take the places of urgent ones.
#[tokio::test]
async fn an_urgent_batch_gets_through_while_ordinary_batches_are_at_their_limit() {
    let daemon = plaintext(2);
    let busy = channel(&daemon).await;
    let mut calls = Vec::new();
    for (path, lane) in [
        (ORIGINATE_BATCH, Lane::OriginateBatch),
        (WITHDRAW_BATCH, Lane::WithdrawBatch),
    ] {
        calls.extend((0..lane.places()).map(|_| stalled(&busy, path)));
        assert_eq!(until_refused(&busy, path).await.code(), Code::Aborted);
    }
    let mut client = daemon.client();
    let originated = client
        .originate_urgent_routes(batch(["192.0.2.0/24".to_owned()]))
        .await
        .expect("an urgent batch is accepted");
    assert_eq!(originated.count, 1);
    client
        .withdraw_urgent_routes(vec!["192.0.2.0/24".to_owned()])
        .await
        .expect("an urgent withdrawal is accepted");
    assert!(calls.iter().all(|call| !call.is_finished()));
}

#[tokio::test]
#[should_panic(expected = "a withdrawal is accepted")]
async fn control_withdrawals_share_the_originations_places() {
    let _mutant = activate(Mutant::WithdrawalsShareLanes);
    a_withdrawal_gets_through(None).await;
}

#[tokio::test]
#[should_panic(expected = "a batch of withdrawals is accepted")]
async fn control_batches_of_withdrawals_share_the_originations_places() {
    let _mutant = activate(Mutant::WithdrawalsShareLanes);
    a_withdrawal_gets_through(Some(WITHDRAW_BATCH)).await;
}

/// #656: with every place for originations taken, on the same connection, a
/// controller still reads the limits on originated routes.
#[tokio::test]
async fn the_origination_limits_are_read_while_originations_are_at_their_limit() {
    let daemon = plaintext(2);
    let busy = channel(&daemon).await;
    let mut calls = Vec::new();
    for (path, lane) in [
        (ORIGINATE, Lane::Originate),
        (ORIGINATE_BATCH, Lane::OriginateBatch),
    ] {
        calls.extend((0..lane.places()).map(|_| stalled(&busy, path)));
        until_refused(&busy, path).await;
    }
    let limits = unary::<_, proto::GetOriginationLimitsResponse>(
        &busy,
        "/ironbgp.v1.OriginationService/GetOriginationLimits",
        proto::GetOriginationLimitsRequest {},
    )
    .await
    .unwrap();
    let ipv4 = limits.ipv4.unwrap();
    // `ORIGINATED`, and nothing for calls that are not accepted yet.
    assert_eq!((ipv4.originated, ipv4.in_progress), (1, 0));
    assert!(
        calls.iter().all(|call| !call.is_finished()),
        "the lanes were not full"
    );
}

/// Calls `path` with `message` and leaves the answer unread.
async fn unread<Q>(
    channel: &Channel,
    path: &'static str,
    message: Q,
) -> Result<tonic::Streaming<proto::ListPeersResponse>, Status>
where
    Q: prost::Message + Send + Sync + 'static,
{
    let mut client = tonic::client::Grpc::new(channel.clone());
    client.ready().await.unwrap();
    client
        .server_streaming(
            tonic::Request::new(message),
            http::uri::PathAndQuery::from_static(path),
            tonic_prost::ProstCodec::<Q, proto::ListPeersResponse>::default(),
        )
        .await
        .map(tonic::Response::into_inner)
}

/// A client whose streams have a window of one octet, and which does not read
/// its answers, keeps the streams of calls that succeeded open. They hold
/// their places, so they cannot take every stream of the connection, and a
/// withdrawal on it is accepted. Reading the answers gives the places back.
#[tokio::test]
async fn calls_whose_answers_are_not_read_hold_their_places() {
    let daemon = plaintext(2);
    let slow = Channel::from_shared(daemon.url.clone())
        .unwrap()
        .initial_stream_window_size(1)
        .connect()
        .await
        .unwrap();
    let originate = || proto::OriginateRouteRequest {
        prefix: "192.0.2.0/24".to_owned(),
        next_hop: "10.0.0.1".to_owned(),
        ..Default::default()
    };
    let list = "/ironbgp.v1.PeerService/ListPeers";

    let mut answers = Vec::new();
    for i in 0..Lane::Originate.places() {
        let answer = unread(&slow, ORIGINATE, originate()).await;
        answers.push(answer.unwrap_or_else(|e| panic!("origination {i}: {e:?}")));
    }
    for i in 0..Lane::Read.places() {
        let answer = unread(&slow, list, proto::ListPeersRequest::default()).await;
        answers.push(answer.unwrap_or_else(|e| panic!("read {i}: {e:?}")));
    }
    let refused = unread(&slow, ORIGINATE, originate()).await.map(drop);
    assert_eq!(
        refused.expect_err("one more origination").code(),
        Code::Aborted
    );
    let refused = unread(&slow, list, proto::ListPeersRequest::default()).await;
    assert_eq!(
        refused.map(drop).expect_err("one more read").code(),
        Code::Aborted
    );

    // More withdrawals than they have places, none of their answers read:
    // they do not keep another client's out.
    let withdraw = "/ironbgp.v1.OriginationService/WithdrawOriginatedRoute";
    let prefix = ORIGINATED.to_owned();
    let withdrawal = || proto::WithdrawOriginatedRouteRequest {
        prefix: prefix.clone(),
        expect_daemon_instance_id: None,
    };
    for i in 0..=Lane::Withdraw.places() {
        let answer = tokio::time::timeout(WAIT, unread(&slow, withdraw, withdrawal()))
            .await
            .unwrap_or_else(|_| panic!("withdrawal {i} has no stream"));
        answers.push(answer.unwrap_or_else(|e| panic!("withdrawal {i}: {e:?}")));
    }
    assert_eq!(daemon.routing().await.originated, ["192.0.2.0/24"]);

    drop(answers);
    let deadline = Instant::now() + WAIT;
    while let Err(e) = unread(&slow, ORIGINATE, originate()).await {
        assert!(Instant::now() < deadline, "no place was given back: {e:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A place is free by the time the client has the answer: a client that keeps
/// exactly as many calls going as there are places is never refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_at_the_limit_is_never_refused() {
    let daemon = plaintext(2);
    let channel = channel(&daemon).await;
    let callers = (0..Lane::Originate.places()).map(|_| {
        let channel = channel.clone();
        tokio::spawn(async move {
            for _ in 0..50 {
                unary::<_, proto::OriginateRouteResponse>(
                    &channel,
                    ORIGINATE,
                    proto::OriginateRouteRequest {
                        prefix: "192.0.2.0/24".to_owned(),
                        next_hop: "10.0.0.1".to_owned(),
                        ..Default::default()
                    },
                )
                .await
                .expect("there is a place");
            }
        })
    });
    for caller in callers.collect::<Vec<_>>() {
        caller.await.unwrap();
    }
}

/// One HTTP/2 frame (RFC 9113 §4.1).
fn frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
    let len = u32::try_from(payload.len()).unwrap().to_be_bytes();
    let mut out = vec![len[1], len[2], len[3], kind, flags];
    out.extend(stream.to_be_bytes());
    out.extend(payload);
    out
}

/// The header block of a gRPC call to `path`: literals without indexing, with
/// the names written out (RFC 7541 §6.2.2).
fn header_block(path: &str) -> Vec<u8> {
    let fields = [
        (":method", "POST"),
        (":scheme", "http"),
        (":path", path),
        (":authority", "localhost"),
        ("content-type", "application/grpc"),
        ("te", "trailers"),
    ];
    let mut out = Vec::new();
    for (name, value) in fields {
        out.push(0);
        for text in [name, value] {
            out.push(u8::try_from(text.len()).unwrap());
            out.extend(text.as_bytes());
        }
    }
    out
}

/// Reads frames until the answer to a PING, and returns how many calls were
/// answered before it. Panics if the daemon ends the connection.
async fn answers_until_pong(stream: &mut TcpStream) -> usize {
    const HEADERS: u8 = 1;
    const PING: u8 = 6;
    const GOAWAY: u8 = 7;
    let mut answers = 0;
    loop {
        let mut head = [0; 9];
        stream
            .read_exact(&mut head)
            .await
            .expect("the daemon closed the connection");
        let len = u32::from_be_bytes([0, head[0], head[1], head[2]]);
        let mut payload = vec![0; len as usize];
        stream.read_exact(&mut payload).await.unwrap();
        match head[3] {
            HEADERS => answers += 1,
            PING if head[4] == 1 => return answers,
            GOAWAY => panic!(
                "the daemon closed the connection: {}",
                String::from_utf8_lossy(&payload[8..])
            ),
            _ => {}
        }
    }
}

/// A client whose changes are refused may send them again for as long as it
/// takes: its connection, and every other call on it, stays. A refusal can
/// overtake the message of the request it answers. The HTTP/2 library counts
/// small DATA frames that nobody reads against the connection, and closes it
/// after some 2,300.
///
/// The frames are written by hand, because a client library sends the message
/// right behind the headers and which of the two the daemon acts on first is
/// chance. Here the messages are sent once the daemon has counted the refusals,
/// which it does as soon as it has a request's headers.
#[tokio::test]
async fn a_client_refused_thousands_of_times_keeps_its_connection() {
    const CALLS: u32 = 100;
    const REFUSALS: &str = "ironbgpd_management_requests_refused_total";
    let metrics = metrics();
    let daemon = plaintext(4);
    let holder = channel(&daemon).await;
    let held: Vec<_> = (0..Lane::Withdraw.places())
        .map(|_| stalled(&holder, WITHDRAW))
        .collect();
    until_refused(&holder, WITHDRAW).await;
    // The messages always come, so only a busy machine could reach the limit.
    DISCARD_TIMEOUT_IN_TEST.set(Some(WAIT));
    // Every place is taken, and what was refused before is counted.
    metrics.read(REFUSALS, Some("withdraw"));

    let mut stream = daemon.dial().await;
    let mut hello = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
    hello.extend(frame(4, 0, 0, &[]));
    stream.write_all(&hello).await.unwrap();
    let headers = header_block(WITHDRAW);
    // A gRPC message (not compressed, 14 octets) with field 1, the prefix.
    let mut message = vec![0, 0, 0, 0, 14, 0x0a, 12];
    message.extend(b"192.0.2.0/24");

    let mut answers = 0;
    for wave in 0..40 {
        let ids = (0..CALLS).map(|i| 1 + 2 * (wave * CALLS + i));
        let first: Vec<u8> = ids
            .clone()
            .flat_map(|id| frame(1, 4, id, &headers))
            .collect();
        stream.write_all(&first).await.unwrap();
        // The daemon has acted on all the headers, and has nothing else.
        let deadline = Instant::now() + WAIT;
        let mut refused = 0.0;
        while refused < f64::from(CALLS) {
            assert!(Instant::now() < deadline, "only {refused} were refused");
            tokio::time::sleep(Duration::from_millis(1)).await;
            refused += metrics.read(REFUSALS, Some("withdraw")).unwrap_or(0.0);
        }
        let mut then: Vec<u8> = ids
            .flat_map(|id| [frame(0, 0, id, &message), frame(0, 1, id, &[])].concat())
            .collect();
        then.extend(frame(6, 0, 0, &[0; 8]));
        stream.write_all(&then).await.unwrap();
        answers += tokio::time::timeout(WAIT, answers_until_pong(&mut stream))
            .await
            .expect("the daemon answers");
    }
    // The answers to the last wave may come after its PING's.
    let deadline = Instant::now() + WAIT;
    while answers < 40 * CALLS as usize {
        assert!(Instant::now() < deadline, "only {answers} answers");
        tokio::time::sleep(Duration::from_millis(5)).await;
        stream.write_all(&frame(6, 0, 0, &[0; 8])).await.unwrap();
        answers += answers_until_pong(&mut stream).await;
    }
    for call in held {
        call.abort();
    }
}

/// A refusal waits for the message of its request, but not for ever: the
/// client is told, and has its stream back, when the time is up.
#[tokio::test(start_paused = true)]
async fn a_refusal_does_not_wait_for_ever_for_the_message() {
    let limits = RequestLimits::new();
    let mut service = limits.layer(Handler(|_| std::future::pending()));
    let held: Vec<_> = (0..Lane::Withdraw.places())
        .map(|_| service.call(request(WITHDRAW, Body::new(Never))))
        .collect();
    assert_eq!(limits.free(Lane::Withdraw), 0);

    let began = Instant::now();
    let call = service.call(request(WITHDRAW, Body::new(Never)));
    let response = tokio::time::timeout(Duration::from_secs(3600), call)
        .await
        .expect("the refusal waits for ever")
        .unwrap();
    assert_eq!(began.elapsed(), Duration::from_secs(1));
    let status = Status::from_header_map(response.headers()).unwrap();
    assert_eq!(status.code(), Code::Aborted, "{status:?}");

    // Nor does it wait when there is nothing to wait for.
    let began = Instant::now();
    let message = Body::new("message".to_owned());
    service.call(request(WITHDRAW, message)).await.unwrap();
    assert_eq!(began.elapsed(), Duration::ZERO);
    drop(held);
}

/// A batch of the largest size is refused with the same status: the answer
/// reaches a client that is still sending.
#[tokio::test]
async fn a_large_batch_is_refused_with_the_status_and_nothing_is_applied() {
    let daemon = plaintext(2);
    let busy = channel(&daemon).await;
    let calls: Vec<_> = (0..Lane::OriginateBatch.places())
        .map(|_| stalled(&busy, ORIGINATE_BATCH))
        .collect();
    until_refused(&busy, ORIGINATE_BATCH).await;

    let mut client = daemon.client();
    let large = batch((0..100_000_u32).map(|i| format!("{}/32", Ipv4Addr::from((10 << 24) + i))));
    for _ in 0..20 {
        let refused = client.originate_routes(large.clone()).await.map(drop);
        assert_eq!(code(&refused), Some(Code::Aborted), "{refused:?}");
    }
    assert_eq!(daemon.routing().await.originated, [ORIGINATED]);

    // Calls that are cut off give their places back.
    for call in calls {
        call.abort();
    }
    let deadline = Instant::now() + WAIT;
    let small = || batch(["192.0.2.0/24".to_owned()]);
    while let Err(e) = client.originate_routes(small()).await {
        assert!(Instant::now() < deadline, "no place was given back: {e:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// `WatchRoutes` streams are counted while they are open, and a new one is let
/// in when one ends.
#[tokio::test]
async fn watch_streams_are_counted_while_they_are_open() {
    let daemon = plaintext(3);
    let places = Lane::WatchRoutes.places();
    let mut client = daemon.client();
    let mut open = Vec::new();
    for _ in 0..places {
        open.push(client.watch_routes(None).await.unwrap());
    }
    let refused = client.watch_routes(None).await.map(drop);
    assert_eq!(code(&refused), Some(Code::Aborted), "{refused:?}");
    drop(
        client
            .watch_peers()
            .await
            .expect("the other watch has places of its own"),
    );
    client.list_routes(None).await.expect("so have the reads");

    open.pop();
    let deadline = Instant::now() + WAIT;
    while let Err(e) = client.watch_routes(None).await {
        assert!(Instant::now() < deadline, "no place was given back: {e:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A batch goes on being parsed after its caller has left, and holds its
/// memory meanwhile, so it holds its place too. One thread for blocking work,
/// which the test keeps busy, leaves the batches waiting to be parsed.
#[test]
fn a_batch_whose_caller_has_left_keeps_its_place_until_it_is_parsed() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        for path in [ORIGINATE_BATCH, "withdraw"] {
            let daemon = plaintext(2);
            let call = || {
                let mut client = daemon.client();
                async move {
                    if path == ORIGINATE_BATCH {
                        client
                            .originate_routes(batch(["192.0.2.0/24".to_owned()]))
                            .await
                            .map(drop)
                    } else {
                        client
                            .withdraw_originated_routes(vec![ORIGINATED.to_owned()])
                            .await
                            .map(drop)
                    }
                }
            };
            let (release, held) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || held.recv());

            let mut client = daemon.client();
            client.list_peers().await.unwrap();
            let mut calls = Vec::new();
            for _ in 0..Lane::OriginateBatch.places() {
                let mut client = client.clone();
                calls.push(tokio::spawn(async move {
                    if path == ORIGINATE_BATCH {
                        client
                            .originate_routes(batch(["192.0.2.0/24".to_owned()]))
                            .await
                            .map(drop)
                    } else {
                        client
                            .withdraw_originated_routes(vec![ORIGINATED.to_owned()])
                            .await
                            .map(drop)
                    }
                }));
            }
            // All four have arrived once a fifth is refused.
            let deadline = Instant::now() + WAIT;
            while !matches!(
                tokio::time::timeout(Duration::from_millis(200), call()).await,
                Ok(Err(_))
            ) {
                assert!(Instant::now() < deadline, "the lane never filled");
            }
            for call in calls {
                call.abort();
                let _ = call.await;
            }
            // The connection carries the resets ahead of these.
            for _ in 0..10 {
                client.list_peers().await.unwrap();
            }
            let refused = tokio::time::timeout(WAIT, call())
                .await
                .expect("the places of calls cut off while being parsed were given back");
            assert_eq!(code(&refused), Some(Code::Aborted), "{refused:?}");

            release.send(()).unwrap();
            blocker.await.unwrap().unwrap();
            let deadline = Instant::now() + WAIT;
            while let Err(e) = call().await {
                assert!(Instant::now() < deadline, "no place was given back: {e:?}");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    });
}

/// A response with something in it: tonic drops an empty body at once.
fn answer() -> http::Response<Body> {
    http::Response::new(Body::new("listing".to_owned()))
}

/// What the service behind the limits does with a request, in the tests below.
#[derive(Clone)]
struct Handler<F>(F);

impl<F, Fut> tower_service::Service<http::Request<Body>> for Handler<F>
where
    F: Fn(http::Request<Body>) -> Fut,
    Fut: Future<Output = http::Response<Body>> + Send + 'static,
{
    type Response = http::Response<Body>;
    type Error = Infallible;
    type Future = futures::future::BoxFuture<'static, Result<Self::Response, Infallible>>;

    fn poll_ready(
        &mut self,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Infallible>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<Body>) -> Self::Future {
        (self.0)(request).map(Ok).boxed()
    }
}

fn request(path: &str, body: Body) -> http::Request<Body> {
    http::Request::builder().uri(path).body(body).unwrap()
}

/// A body that is never complete.
struct Never;

impl http_body::Body for Never {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Bytes>, Infallible>>> {
        std::task::Poll::Pending
    }
}

async fn next_frame(body: &mut Body) -> Option<Result<http_body::Frame<Bytes>, Status>> {
    std::future::poll_fn(|cx| http_body::Body::poll_frame(std::pin::Pin::new(body), cx)).await
}

/// A message that stops arriving has a minute, and then fails with the status
/// that says nothing was applied, whatever the request; only a reflection
/// client, which sends a stream of them, has for ever.
#[tokio::test(start_paused = true)]
async fn a_message_that_never_arrives_is_given_up_on() {
    let limits = RequestLimits::new();
    let mut service = limits.layer(Handler(|request: http::Request<Body>| async move {
        match next_frame(&mut request.into_body()).await {
            Some(Err(status)) => status.into_http(),
            other => panic!("{other:?}"),
        }
    }));
    let reflection = "/grpc.reflection.v1.ServerReflection/ServerReflectionInfo";
    for &(path, _) in crate::management::access::RPC_ACCESS {
        if path == reflection {
            continue;
        }
        let began = Instant::now();
        let call = service.call(request(path, Body::new(Never)));
        let response = tokio::time::timeout(Duration::from_secs(3600), call)
            .await
            .unwrap_or_else(|_| panic!("{path} waits for ever"))
            .unwrap();
        assert_eq!(began.elapsed(), Duration::from_secs(60), "{path}");
        let status = Status::from_header_map(response.headers()).unwrap();
        assert_eq!(status.code(), Code::Aborted, "{path}: {status:?}");
        assert!(status.message().contains("60 s"), "{path}: {status:?}");
        drop(response);
        let lane = Lane::of(path);
        assert_eq!(limits.free(lane), lane.places(), "{path}");
    }

    let call = service.call(request(reflection, Body::new(Never)));
    assert!(
        tokio::time::timeout(Duration::from_secs(3600), call)
            .await
            .is_err()
    );
}

/// When each lane gives a place back: a withdrawal once it is answered;
/// anything else once its response is dropped; either if the handler panics, if
/// the call is cut off, and not before the last clone in its extensions is gone.
#[tokio::test]
async fn places_are_held_for_as_long_as_the_request_holds_memory() {
    for &(path, _) in crate::management::access::RPC_ACCESS {
        let lane = Lane::of(path);
        let limits = RequestLimits::new();
        let all = lane.places();

        // Answered, with the response still unread.
        let mut answers = limits.layer(Handler(|_| async { answer() }));
        let mut call = answers.call(request(path, Body::empty()));
        assert_eq!(limits.free(lane), all - 1, "{path}");
        let response = call.as_mut().await.unwrap();
        drop(call);
        let withdrawal = matches!(
            lane,
            Lane::Withdraw | Lane::WithdrawBatch | Lane::WithdrawUrgent
        );
        let held = usize::from(!withdrawal);
        assert_eq!(limits.free(lane), all - held, "{path}: response unread");
        drop(response);
        assert_eq!(limits.free(lane), all, "{path}: response read");

        // Cut off.
        let mut waits = limits.layer(Handler(|_| std::future::pending()));
        let mut call = waits.call(request(path, Body::empty()));
        assert!(call.as_mut().now_or_never().is_none());
        assert_eq!(limits.free(lane), all - 1, "{path}");
        drop(call);
        assert_eq!(limits.free(lane), all, "{path}: cut off");

        // Panicked, under the layer that catches it in the daemon.
        let mut panics = CatchPanic::new(HandlerPanics::default())
            .layer(limits.layer(Handler(|_| async { panic!("injected handler panic") })));
        panics.call(request(path, Body::empty())).await.unwrap();
        assert_eq!(limits.free(lane), all, "{path}: panicked");

        // Work that outlives the call.
        let (keep, kept) = std::sync::mpsc::channel();
        let mut outlived = limits.layer(Handler(move |request: http::Request<Body>| {
            keep.send(request.extensions().get::<InProgress>().cloned())
                .unwrap();
            async { answer() }
        }));
        drop(outlived.call(request(path, Body::empty())).await);
        assert_eq!(limits.free(lane), all - 1, "{path}: work goes on");
        drop(kept.recv().unwrap().expect("the place is in the request"));
        assert_eq!(limits.free(lane), all, "{path}: work done");
    }
}

/// The place goes with the response's data, for as long as any of it is there,
/// and not with the body's end. The octets are the same.
#[tokio::test]
async fn a_place_is_held_by_the_data_that_is_not_sent_yet() {
    let limits = RequestLimits::new();
    let all = Lane::Read.places();
    let list = "/ironbgp.v1.RibService/ListRoutes";

    // A message and then trailers, as every answered call has.
    let mut service = limits.layer(Handler(|_| async {
        let frames = [
            http_body::Frame::data(Bytes::from_static(b"listing")),
            http_body::Frame::trailers(http::HeaderMap::new()),
        ];
        http::Response::new(Body::new(Frames(frames.into())))
    }));
    let response = service.call(request(list, Body::empty())).await.unwrap();
    let mut body = response.into_body();
    let mut data = next_frame(&mut body)
        .await
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    assert_eq!(data, &b"listing"[..]);
    assert!(next_frame(&mut body).await.unwrap().unwrap().is_trailers());
    let rest = data.split_off(3);
    drop(data);
    assert_eq!(limits.free(Lane::Read), all - 1, "part of it is not sent");
    drop(rest);
    // The body is still there: what the server does with it after the
    // trailers comes too late for a client that has seen them.
    assert_eq!(limits.free(Lane::Read), all);
    drop(body);

    // The same for a body that ends without trailers.
    let mut service = limits.layer(Handler(|_| async { answer() }));
    let response = service.call(request(list, Body::empty())).await.unwrap();
    let mut body = response.into_body();
    let data = next_frame(&mut body).await;
    assert_eq!(limits.free(Lane::Read), all - 1, "it is not sent");
    drop(data);
    assert_eq!(limits.free(Lane::Read), all);
}

/// A body of these frames.
struct Frames(std::collections::VecDeque<http_body::Frame<Bytes>>);

impl http_body::Body for Frames {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Bytes>, Infallible>>> {
        std::task::Poll::Ready(self.0.pop_front().map(Ok))
    }
}

/// A service that is never ready.
struct Busy;
impl tower_service::Service<http::Request<Body>> for Busy {
    type Response = http::Response<Body>;
    type Error = Infallible;
    type Future = std::future::Pending<Result<Self::Response, Infallible>>;

    fn poll_ready(
        &mut self,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Infallible>> {
        std::task::Poll::Pending
    }

    fn call(&mut self, _: http::Request<Body>) -> Self::Future {
        std::future::pending()
    }
}

/// What the layer wraps says the same about itself as before: how long a
/// message is, when it has ended, and whether the service is ready.
#[tokio::test]
async fn the_layer_passes_on_what_bodies_and_the_service_say() {
    async fn check(mut body: Body) {
        use http_body::Body as _;
        assert_eq!(body.size_hint().exact(), Some(7));
        assert!(!body.is_end_stream());
        next_frame(&mut body).await.unwrap().unwrap();
        assert!(body.is_end_stream());
    }
    let mut service =
        RequestLimits::new().layer(Handler(|request: http::Request<Body>| async move {
            check(request.into_body()).await;
            answer()
        }));
    let message = Body::new("message".to_owned());
    let response = service.call(request(ORIGINATE, message)).await.unwrap();
    check(response.into_body()).await;

    let mut busy = RequestLimits::new().layer(Busy);
    let ready = std::future::poll_fn(|cx| busy.poll_ready(cx)).now_or_never();
    assert!(ready.is_none(), "the service behind it is not ready");
}

/// The numbers that `management.proto` and the README promise, and what is
/// left of a connection's 200 streams for withdrawals.
#[test]
fn the_lanes_have_the_places_that_are_documented() {
    let places = Lane::ALL.map(|lane| (lane.label(), lane.places()));
    assert_eq!(
        places,
        [
            ("originate", 64),
            ("originate_batch", 4),
            ("withdraw", 64),
            ("withdraw_batch", 4),
            ("originate_urgent", 8),
            ("withdraw_urgent", 8),
            ("other_write", 16),
            ("read", 48),
            ("watch", 16),
            ("watch_routes", 8),
        ]
    );
    assert_eq!(
        crate::management::request_limits::OTHER_PLACES,
        64 + 4 + 8 + 16 + 48 + 16 + 8
    );
}

/// The lanes, as ADR-096 assigns them, and what is not known is a change.
#[test]
fn every_rpc_has_the_lane_it_should() {
    use crate::management::access::{RPC_ACCESS, RpcAccess};
    for &(path, access) in RPC_ACCESS {
        let expected = match path.rsplit('/').next().unwrap() {
            "OriginateRoute" => Lane::Originate,
            "OriginateRoutes" => Lane::OriginateBatch,
            "WithdrawOriginatedRoute" => Lane::Withdraw,
            "WithdrawOriginatedRoutes" => Lane::WithdrawBatch,
            "OriginateUrgentRoutes" => Lane::OriginateUrgent,
            "WithdrawUrgentRoutes" => Lane::WithdrawUrgent,
            "WatchRoutes" => Lane::WatchRoutes,
            "WatchPeers" | "ServerReflectionInfo" => Lane::Watch,
            _ if access == RpcAccess::Read => Lane::Read,
            _ => Lane::OtherWrite,
        };
        assert_eq!(Lane::of(path), expected, "{path}");
    }
    assert_eq!(Lane::of("/ironbgp.v1.New/Method"), Lane::OtherWrite);
}
