// grpc_watch_tests.rs — a `WatchRoutes` subscriber converges to the table
// whatever the churn during or after its snapshot (#462).
//
// The oracle is a model of the table the test keeps itself, from the writes it
// makes: prefix → next hop, where each write of a prefix gives it a next hop
// it has not had before. It is never read from the daemon. The subscriber
// applies the stream as a client would (CURRENT and ANNOUNCED set the prefix,
// WITHDRAWN removes it), and must end with exactly the model.
//
// When the subscriber has caught up is observed, not waited for: after the
// churn the test writes a sentinel prefix in each family, and reads until it
// has seen both after END_INITIAL. Everything the churn changed was changed
// before the sentinels.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;

use ironbgp_rib::RouteBuilder;
use ironbgp_types::{AsPath, NextHop, Nlri, Origin, PeerType};
use tokio::sync::RwLock;
use tokio_stream::StreamExt as _;
use tonic::Request;

use super::{RibServiceImpl, proto};
use crate::DaemonState;
use crate::daemon::mutants::{Mutant, activate};
use proto::{RouteEventType, WatchRoutesRequest, rib_service_server::RibService};

/// Routes in the table when the watch starts: several `LIST_CHUNK`s.
const TABLE_V4: u32 = 6_000;
const TABLE_V6: u32 = 1_000;

/// Writes made while the snapshot is unread: eight times the 1024 events
/// the route broadcast held before #462.
const CHURN: u32 = 8 * 1024;

/// How long one event may take to arrive before the test calls the stream
/// stalled. A failure detector only: no verdict depends on it.
const STALL: Duration = Duration::from_secs(10);

fn v4(i: u32) -> Nlri<Ipv4Addr> {
    Nlri::new(Ipv4Addr::from(0x0a00_0000 + i), 32).unwrap()
}

fn v6(i: u32) -> Nlri<Ipv6Addr> {
    Nlri::new(Ipv6Addr::from(0x2001_0db8_u128 << 96 | u128::from(i)), 128).unwrap()
}

/// The next hop of a prefix's `version`th write: distinct per version.
fn hop_v4(version: u32) -> Ipv4Addr {
    Ipv4Addr::from(0xc612_0000 + version) // 198.18.0.0/15
}

fn hop_v6(version: u32) -> Ipv6Addr {
    Ipv6Addr::from(0x2001_0db8_ffff_u128 << 80 | u128::from(version))
}

fn route_v4(i: u32, version: u32) -> ironbgp_rib::Route<Ipv4Addr> {
    RouteBuilder::new(v4(i), Origin::Igp, AsPath::from_sequence(vec![]))
        .next_hop(NextHop::V4(hop_v4(version)))
        .peer_type(PeerType::Local)
        .build()
}

fn route_v6(i: u32, version: u32) -> ironbgp_rib::Route<Ipv6Addr> {
    RouteBuilder::new(v6(i), Origin::Igp, AsPath::from_sequence(vec![]))
        .next_hop(NextHop::V6(hop_v6(version)))
        .peer_type(PeerType::Local)
        .build()
}

/// What the table should hold: prefix → next hop, both as the API spells
/// them.
type Table = BTreeMap<String, String>;

/// The daemon's state and the test's own model of its table.
struct Fixture {
    state: Arc<RwLock<DaemonState>>,
    model: Table,
    version: u32,
    /// A small deterministic generator, so a failure replays.
    seed: u64,
}

impl Fixture {
    fn new() -> Self {
        let mut s = DaemonState::new(
            65001,
            Ipv4Addr::new(10, 0, 0, 1),
            None,
            None,
            None,
            &[],
            HashMap::<IpAddr, _>::new(),
            vec![],
        );
        let mut model = Table::new();
        s.originate_routes((0..TABLE_V4).map(|i| route_v4(i, 0)).collect());
        s.originate_routes_v6((0..TABLE_V6).map(|i| route_v6(i, 0)).collect());
        for i in 0..TABLE_V4 {
            model.insert(v4(i).to_string(), hop_v4(0).to_string());
        }
        for i in 0..TABLE_V6 {
            model.insert(v6(i).to_string(), hop_v6(0).to_string());
        }
        Self {
            state: Arc::new(RwLock::new(s)),
            model,
            version: 0,
            seed: 0x9e37_79b9_7f4a_7c15,
        }
    }

    fn next(&mut self, below: u32) -> u32 {
        self.seed = self
            .seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        u32::try_from((self.seed >> 33) % u64::from(below)).unwrap()
    }

    fn announce_v4(&mut self, s: &mut DaemonState, i: u32) {
        self.version += 1;
        s.originate_route(route_v4(i, self.version));
        self.model
            .insert(v4(i).to_string(), hop_v4(self.version).to_string());
    }

    fn announce_v6(&mut self, s: &mut DaemonState, i: u32) {
        self.version += 1;
        s.originate_route_v6(route_v6(i, self.version));
        self.model
            .insert(v6(i).to_string(), hop_v6(self.version).to_string());
    }

    fn withdraw_v4(&mut self, s: &mut DaemonState, i: u32) {
        s.withdraw_originated_route(v4(i));
        self.model.remove(&v4(i).to_string());
    }

    fn withdraw_v6(&mut self, s: &mut DaemonState, i: u32) {
        s.withdraw_originated_route_v6(v6(i));
        self.model.remove(&v6(i).to_string());
    }

    /// One write of the churn, chosen at random: a changed route, a
    /// withdrawal or a new prefix in the table's range and beyond it, either
    /// family; or a prefix that comes and goes in the same write, which the
    /// table never shows. Transient prefixes are numbered from `transient`
    /// up, each used once.
    fn churn_once(&mut self, s: &mut DaemonState, transient: &mut u32) {
        let range_v4 = TABLE_V4 * 2;
        let range_v6 = TABLE_V6 * 2;
        match self.next(10) {
            0..=2 => {
                let i = self.next(range_v4);
                self.announce_v4(s, i);
            }
            3 | 4 => {
                let i = self.next(range_v4);
                self.withdraw_v4(s, i);
            }
            5 => {
                let i = self.next(range_v6);
                self.announce_v6(s, i);
            }
            6 => {
                let i = self.next(range_v6);
                self.withdraw_v6(s, i);
            }
            7 | 8 => {
                *transient += 1;
                self.announce_v4(s, *transient);
                self.withdraw_v4(s, *transient);
            }
            _ => {
                *transient += 1;
                self.announce_v6(s, *transient);
                self.withdraw_v6(s, *transient);
            }
        }
    }

    /// Writes the sentinels: the last change in each family.
    async fn sentinels(&mut self) {
        let state = Arc::clone(&self.state);
        let mut s = state.write().await;
        self.announce_v4(&mut s, SENTINEL);
        self.announce_v6(&mut s, SENTINEL);
    }
}

/// Far above every other prefix the tests write.
const SENTINEL: u32 = 0x00ff_ffff;
/// Where the transient prefixes start: above the table's range.
const TRANSIENT_FROM: u32 = 0x0010_0000;

/// A client of the stream: the table as the events so far describe it.
#[derive(Default)]
struct Client {
    table: Table,
    end_initial: bool,
    events: u64,
    sentinel_v4: bool,
    sentinel_v6: bool,
}

impl Client {
    fn apply(&mut self, e: proto::RouteEvent) {
        self.events += 1;
        let kind = RouteEventType::try_from(e.r#type).unwrap();
        match kind {
            RouteEventType::Current | RouteEventType::Announced => {
                let route = e.route.expect("a route event without its route");
                if kind == RouteEventType::Announced && self.end_initial {
                    self.sentinel_v4 |= route.prefix == v4(SENTINEL).to_string();
                    self.sentinel_v6 |= route.prefix == v6(SENTINEL).to_string();
                }
                self.table.insert(route.prefix, route.next_hop);
            }
            RouteEventType::Withdrawn => {
                self.table
                    .remove(&e.withdrawn_prefix.expect("a withdrawal without its prefix"));
            }
            RouteEventType::EndInitial => self.end_initial = true,
            RouteEventType::Unspecified => panic!("an event of no type"),
        }
    }

    async fn read_one(&mut self, stream: &mut super::RouteEventStream) {
        let event = tokio::time::timeout(STALL, stream.next())
            .await
            .expect("the stream stalled")
            .expect("the stream ended");
        match event {
            Ok(e) => self.apply(e),
            Err(status) => panic!(
                "the stream failed after {} events: {:?} {}",
                self.events,
                status.code(),
                status.message()
            ),
        }
    }

    /// Reads until both sentinels have arrived after END_INITIAL. Fails if
    /// no event comes for `stall`, the stream ends, or it fails.
    async fn catch_up(
        &mut self,
        stream: &mut super::RouteEventStream,
        stall: Duration,
    ) -> Result<(), String> {
        while !(self.end_initial && self.sentinel_v4 && self.sentinel_v6) {
            match tokio::time::timeout(stall, stream.next()).await {
                Err(_) => return Err(format!("stalled after {} events", self.events)),
                Ok(None) => return Err("the stream ended".into()),
                Ok(Some(Err(status))) => return Err(format!("{status:?}")),
                Ok(Some(Ok(e))) => self.apply(e),
            }
        }
        Ok(())
    }
}

/// Whether `client` holds exactly `model`, with up to five differences.
fn differences(client: &Client, model: &Table) -> Option<String> {
    let missing: Vec<_> = model
        .iter()
        .filter(|(p, h)| client.table.get(*p) != Some(*h))
        .take(5)
        .collect();
    let extra: Vec<_> = client
        .table
        .keys()
        .filter(|p| !model.contains_key(*p))
        .take(5)
        .collect();
    (!missing.is_empty() || !extra.is_empty()).then(|| {
        format!(
            "the subscriber's table ({} prefixes) is not the table ({}): \
             wrong or missing {missing:?}, extra {extra:?}",
            client.table.len(),
            model.len()
        )
    })
}

fn assert_converged(client: &Client, model: &Table) {
    if let Some(d) = differences(client, model) {
        panic!("{d}");
    }
}

async fn watch(state: &Arc<RwLock<DaemonState>>) -> super::RouteEventStream {
    let svc = RibServiceImpl {
        state: Arc::clone(state),
    };
    svc.watch_routes(Request::new(WatchRoutesRequest {
        peer_address: String::new(),
    }))
    .await
    .unwrap()
    .into_inner()
}

/// More than a thousand changes while the snapshot is unread: the
/// subscriber reads one event in every 64 writes, so the churn ends with most
/// of the snapshot still to come. Then the sentinels; returns whether the
/// subscriber caught up, with its stream and the fixture.
async fn churn_during_the_snapshot(
    stall: Duration,
) -> (Result<(), String>, Client, Fixture, super::RouteEventStream) {
    let mut fx = Fixture::new();
    let mut stream = watch(&fx.state).await;
    let mut client = Client::default();
    client.read_one(&mut stream).await;

    let mut transient = TRANSIENT_FROM;
    for n in 0..CHURN {
        {
            let state = Arc::clone(&fx.state);
            let mut s = state.write().await;
            fx.churn_once(&mut s, &mut transient);
        }
        if n % 64 == 0 {
            client.read_one(&mut stream).await;
        }
    }
    // Precondition: the churn happened during the snapshot.
    assert!(
        !client.end_initial,
        "the snapshot ended before the churn did: {} events read",
        client.events
    );

    fx.sentinels().await;
    let caught_up = client.catch_up(&mut stream, stall).await;
    (caught_up, client, fx, stream)
}

/// #462: on `main` before the fix, the stream ended with `DATA_LOSS` after
/// the snapshot (1024 events held), and a reconnecting client would lag
/// again under the same churn.
#[tokio::test]
async fn a_watcher_converges_after_churn_past_the_old_buffer_during_its_snapshot() {
    let (caught_up, client, fx, _stream) = churn_during_the_snapshot(STALL).await;
    caught_up.unwrap();
    assert_converged(&client, &fx.model);
}

/// Negative control: with the pending prefixes dropped unsent, the
/// subscriber never sees the sentinels, and its table is not the table.
#[tokio::test]
async fn the_convergence_check_fails_when_the_pending_prefixes_are_not_sent() {
    let _mutant = activate(Mutant::WatchSkipsReplay);
    // Short: only a failure is expected here, so the wait cannot pass it.
    let (caught_up, client, fx, _stream) =
        churn_during_the_snapshot(Duration::from_millis(500)).await;
    println!("control caught: {caught_up:?}");
    assert!(caught_up.is_err(), "caught up without the pending prefixes");
    assert!(
        differences(&client, &fx.model).is_some(),
        "converged without the pending prefixes"
    );
}

/// Sustained churn, through the snapshot and long after it, with a
/// subscriber that reads one event for every four writes: it is behind for
/// the whole run, and more than a thousand changes behind for most of it.
/// When the churn stops, it ends with the table.
#[tokio::test]
async fn a_slow_watcher_converges_after_sustained_churn() {
    const ROUNDS: u32 = 20;
    const WRITES_PER_ROUND: u32 = 2_000;
    const READS_PER_ROUND: u32 = WRITES_PER_ROUND / 4;
    let mut fx = Fixture::new();
    let mut stream = watch(&fx.state).await;
    let mut client = Client::default();

    let mut transient = TRANSIENT_FROM;
    for _ in 0..ROUNDS {
        {
            let state = Arc::clone(&fx.state);
            let mut s = state.write().await;
            for _ in 0..WRITES_PER_ROUND {
                fx.churn_once(&mut s, &mut transient);
            }
        }
        for _ in 0..READS_PER_ROUND {
            client.read_one(&mut stream).await;
        }
    }
    // Precondition: the subscriber was still behind when the churn stopped,
    // after the snapshot.
    assert!(client.end_initial, "the snapshot outlasted the churn");

    fx.sentinels().await;
    client.catch_up(&mut stream, STALL).await.unwrap();
    assert_converged(&client, &fx.model);
}

// ── Memory is bounded by the table, not by the churn (ADR-083) ─────────────
//
// Per family, a subscriber's held prefixes never exceed the largest the table
// has been since it subscribed, and its pending prefixes never exceed the
// table now plus the held prefixes. The test checks both after every write
// hold, with the client reading slower than the table changes: through the
// snapshot and after it. The table's size is held about constant while it
// turns over, the worst way for the walk: each round withdraws prefixes from
// the bottom of the table, which the walk has passed, and adds as many new
// ones from the top of its range, which it has not reached until late in the
// run. Each round also adds and removes a thousand prefixes that the client
// never sees.

/// New prefixes inside the range of the table's /32s, highest first: other
/// lengths, so distinct from them.
fn inside_the_range(n: usize) -> Vec<Nlri<Ipv4Addr>> {
    (20..=31)
        .rev()
        .flat_map(|len: u8| {
            let step = 1_u32 << (32 - u32::from(len));
            (0..TABLE_V4)
                .step_by(step as usize)
                .rev()
                .map(move |i| Nlri::new(Ipv4Addr::from(0x0a00_0000 + i), len).unwrap())
        })
        .take(n)
        .collect()
}

/// The first breach of the memory bound, if any, as the client reads at
/// one event per ten writes.
async fn churn_against_the_bound() -> Result<(), String> {
    const ROUNDS: usize = 60;
    const TURNOVER: usize = 100;
    const UNSEEN: u32 = 1_000;
    const READS: u32 = 200;
    let mut fx = Fixture::new();
    let mut stream = watch(&fx.state).await;
    let mut client = Client::default();
    client.read_one(&mut stream).await;

    let mut fresh = inside_the_range(ROUNDS * TURNOVER).into_iter();
    let mut unseen = TRANSIENT_FROM;
    let mut lowest = 0;
    let (mut max_v4, mut max_v6) = (TABLE_V4 as usize, TABLE_V6 as usize);
    for round in 0..ROUNDS {
        {
            let state = Arc::clone(&fx.state);
            let mut s = state.write().await;
            max_v4 = max_v4.max(s.rib.loc_rib.len() + 1);
            for _ in 0..UNSEEN {
                unseen += 1;
                fx.announce_v4(&mut s, unseen);
                fx.withdraw_v4(&mut s, unseen);
            }
            for _ in 0..TURNOVER {
                fx.withdraw_v4(&mut s, lowest);
                lowest += 1;
            }
            for nlri in fresh.by_ref().take(TURNOVER) {
                fx.version += 1;
                s.originate_route(
                    RouteBuilder::new(nlri, Origin::Igp, AsPath::from_sequence(vec![]))
                        .next_hop(NextHop::V4(hop_v4(fx.version)))
                        .peer_type(PeerType::Local)
                        .build(),
                );
                fx.model
                    .insert(nlri.to_string(), hop_v4(fx.version).to_string());
            }
            max_v4 = max_v4.max(s.rib.loc_rib.len());
            max_v6 = max_v6.max(s.rib.loc_rib_v6.len());
            let table = s.rib.loc_rib.len() + s.rib.loc_rib_v6.len();
            let (pending, held) = (s.route_watchers.pending(), s.route_watchers.held());
            if held > max_v4 + max_v6 {
                return Err(format!(
                    "round {round}: the client holds {held} prefixes, the table was at most {}",
                    max_v4 + max_v6
                ));
            }
            if pending > table + held {
                return Err(format!(
                    "round {round}: {pending} prefixes pending, the table holds {table} \
                     and the client {held}"
                ));
            }
        }
        for _ in 0..READS {
            client.read_one(&mut stream).await;
        }
    }
    // Precondition: the run covered the snapshot and the time after it.
    assert!(client.end_initial, "the snapshot outlasted the churn");

    fx.sentinels().await;
    client.catch_up(&mut stream, STALL).await.unwrap();
    assert_converged(&client, &fx.model);
    Ok(())
}

#[tokio::test]
async fn a_watcher_behind_holds_memory_bounded_by_the_table() {
    churn_against_the_bound().await.unwrap();
}

/// Negative control: with a prefix that came and went kept until its turn,
/// the pending prefixes grow with the churn.
#[tokio::test]
async fn the_bound_check_fails_when_unseen_prefixes_are_kept() {
    let _mutant = activate(Mutant::WatchKeepsUnseen);
    let breach = churn_against_the_bound().await.unwrap_err();
    println!("control caught: {breach}");
    assert!(breach.contains("pending"), "{breach}");
}

/// Negative control: with the walk sending prefixes added since the
/// subscription, the client holds more than the table ever did.
#[tokio::test]
async fn the_bound_check_fails_when_the_walk_sends_changed_prefixes() {
    let _mutant = activate(Mutant::WatchWalkSendsPending);
    let breach = churn_against_the_bound().await.unwrap_err();
    println!("control caught: {breach}");
    assert!(breach.contains("holds"), "{breach}");
}

// ── A subscriber's end ─────────────────────────────────────────────────────

/// A client that goes away leaves nothing behind: its subscriber is gone,
/// and later changes mark nothing for it.
#[tokio::test]
async fn a_dropped_stream_leaves_no_subscriber() {
    let mut fx = Fixture::new();
    let mut stream = watch(&fx.state).await;
    let mut client = Client::default();
    client.read_one(&mut stream).await;
    assert_eq!(fx.state.read().await.route_watchers.count(), 1);

    drop(stream);

    let state = Arc::clone(&fx.state);
    let mut s = state.write().await;
    fx.announce_v4(&mut s, SENTINEL);
    assert_eq!(s.route_watchers.count(), 0);
    assert_eq!(s.route_watchers.pending(), 0);
}

/// A stream waiting for a change ends when the daemon's state goes.
async fn waiting_stream_ends_at_shutdown() -> Result<(), String> {
    use futures::FutureExt as _;
    let fx = Fixture::new();
    let mut stream = watch(&fx.state).await;
    let mut client = Client::default();
    while !client.end_initial {
        client.read_one(&mut stream).await;
    }
    // Precondition: the stream is waiting for a change (on this thread, a
    // poll that cannot finish).
    assert!(
        stream.next().now_or_never().is_none(),
        "the stream had more to send"
    );

    drop(fx);

    match tokio::time::timeout(Duration::from_millis(500), stream.next()).await {
        Ok(None) => Ok(()),
        Ok(Some(e)) => Err(format!("an event after the state went: {e:?}")),
        Err(_) => Err("still waiting after the state went".into()),
    }
}

#[tokio::test]
async fn a_waiting_stream_ends_when_the_daemon_stops() {
    waiting_stream_ends_at_shutdown().await.unwrap();
}

/// Negative control: without the wake-up, the stream is left waiting.
#[tokio::test]
async fn the_shutdown_check_fails_when_waiting_streams_are_not_woken() {
    let _mutant = activate(Mutant::WatchNotWokenAtShutdown);
    let err = waiting_stream_ends_at_shutdown().await.unwrap_err();
    assert!(err.contains("still waiting"), "{err}");
}

// ── Rough cost at a realistic size (ignored; run by hand, release) ──────────
//
//   WATCH_MEASURE_ROUTES=1000000 cargo nextest run -p ironbgpd --release \
//     --run-ignored only watch_tests::measure_
//
// Each test is its own process under nextest, so the resident-set deltas
// below do not include another test's allocations. They are rough: the
// allocator's page reuse moves them by a few MiB.

fn measured_routes() -> u32 {
    std::env::var("WATCH_MEASURE_ROUTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100_000)
}

/// Resident set, MiB (Linux).
#[allow(clippy::cast_precision_loss)]
fn rss_mib() -> f64 {
    let statm = std::fs::read_to_string("/proc/self/statm").unwrap();
    let pages: u64 = statm.split_whitespace().nth(1).unwrap().parse().unwrap();
    (pages * 4096) as f64 / (1024.0 * 1024.0)
}

fn big_state(n: u32) -> Arc<RwLock<DaemonState>> {
    let mut s = DaemonState::new(
        65001,
        Ipv4Addr::new(10, 0, 0, 1),
        None,
        None,
        None,
        &[],
        HashMap::<IpAddr, _>::new(),
        vec![],
    );
    s.originate_routes((0..n).map(|i| route_v4(i, 0)).collect());
    Arc::new(RwLock::new(s))
}

/// Maps every Loc-RIB best route, IPv4 then IPv6, each family in prefix
/// order, through `v4` / `v6`, `chunk` prefixes per hold of the read lock
/// (see [`super::read_in_chunks`]).
///
/// A prefix changed during the walk appears as it was when its chunk was
/// read, or not at all if it was removed before. Each prefix appears at most
/// once: the walk resumes after the last prefix it read.
async fn best_routes_chunked<T>(
    state: &tokio::sync::RwLock<DaemonState>,
    chunk: usize,
    mut v4: impl FnMut(
        ironbgp_rib::PeerId,
        ironbgp_types::Nlri<Ipv4Addr>,
        ironbgp_rib::RouteRef<'_, Ipv4Addr>,
    ) -> Option<T>,
    mut v6: impl FnMut(
        ironbgp_rib::PeerId,
        ironbgp_types::Nlri<Ipv6Addr>,
        ironbgp_rib::RouteRef<'_, Ipv6Addr>,
    ) -> Option<T>,
) -> Vec<T> {
    let mut after_v4 = None;
    let mut after_v6 = None;
    let mut v4_done = false;
    super::read_in_chunks(state, chunk, |s, limit, page| {
        let rib = &s.rib;
        let mut read = 0;
        if v4_done {
            for nlri in rib.loc_rib_v6.best_prefixes_after(after_v6).take(limit) {
                read += 1;
                after_v6 = Some(nlri);
                if let (Some(peer), Some(route)) =
                    (rib.loc_rib_v6.best_peer(&nlri), rib.loc_rib_v6.best(&nlri))
                {
                    page.extend(v6(peer, nlri, route));
                }
            }
            return read == limit;
        }
        for nlri in rib.loc_rib.best_prefixes_after(after_v4).take(limit) {
            read += 1;
            after_v4 = Some(nlri);
            if let (Some(peer), Some(route)) =
                (rib.loc_rib.best_peer(&nlri), rib.loc_rib.best(&nlri))
            {
                page.extend(v4(peer, nlri, route));
            }
        }
        // IPv6 starts in the next hold.
        v4_done = read < limit;
        true
    })
    .await
}

/// What a subscriber held before #462: the whole snapshot as events, built
/// before the first was sent.
#[tokio::test]
#[ignore = "a measurement, run by hand"]
async fn measure_the_old_materialised_snapshot() {
    let n = measured_routes();
    let state = big_state(n);
    let before = rss_mib();
    let started = std::time::Instant::now();
    let events: Vec<proto::RouteEvent> = best_routes_chunked(
        &state,
        super::LIST_CHUNK,
        |peer, nlri, route| {
            Some(proto::RouteEvent {
                r#type: RouteEventType::Current as i32,
                route: Some(super::route_to_proto(peer, nlri, route)),
                withdrawn_prefix: None,
                daemon_instance_id: String::new(),
            })
        },
        |_, _, _| None,
    )
    .await;
    println!(
        "MEASURE routes={n} old snapshot: {} events built in {:?}, +{:.1} MiB resident",
        events.len(),
        started.elapsed(),
        rss_mib() - before
    );
    drop(events);

    // What the writer paid per changed prefix while anyone subscribed: an
    // event built and broadcast (`emit_route_events` before #462).
    let (tx, _rx) = tokio::sync::broadcast::channel(1024);
    let s = state.read().await;
    let started = std::time::Instant::now();
    for i in 0..n {
        let nlri = v4(i);
        let route = s.rib.loc_rib.best(&nlri).unwrap();
        let peer = s.rib.loc_rib.best_peer(&nlri).unwrap();
        let _ = tx.send(proto::RouteEvent {
            r#type: RouteEventType::Announced as i32,
            route: Some(super::route_to_proto(peer, nlri, route)),
            withdrawn_prefix: None,
            daemon_instance_id: String::new(),
        });
    }
    println!(
        "MEASURE routes={n} old broadcast of every route, as the writer paid it: {:?}",
        started.elapsed()
    );
}

/// The next event, discarded but for its type: no client table is kept, so
/// the resident set measures the daemon's side.
async fn next_kind(stream: &mut super::RouteEventStream) -> RouteEventType {
    let e = tokio::time::timeout(STALL, stream.next())
        .await
        .expect("the stream stalled")
        .expect("the stream ended")
        .unwrap();
    RouteEventType::try_from(e.r#type).unwrap()
}

/// A subscriber now: the snapshot streamed, then its state at rest; then
/// every route changed while it does not read, and read back.
#[tokio::test]
#[ignore = "a measurement, run by hand"]
async fn measure_a_subscriber() {
    let n = measured_routes();
    let state = big_state(n);

    // The cost of a change to the writer, with no subscriber.
    let started = std::time::Instant::now();
    state
        .write()
        .await
        .originate_routes((0..n).map(|i| route_v4(i, 1)).collect());
    let unwatched = started.elapsed();

    let before = rss_mib();
    let mut stream = watch(&state).await;
    let started = std::time::Instant::now();
    while next_kind(&mut stream).await != RouteEventType::EndInitial {}
    let snapshot = started.elapsed();
    let after_snapshot = rss_mib();
    println!(
        "MEASURE routes={n} snapshot streamed in {snapshot:?} ({:.0} events/s); \
         subscriber at rest: {} prefixes held, +{:.1} MiB resident",
        f64::from(n) / snapshot.as_secs_f64(),
        state.read().await.route_watchers.held(),
        after_snapshot - before
    );

    // Every route changed in one hold while the client does not read.
    let started = std::time::Instant::now();
    state
        .write()
        .await
        .originate_routes((0..n).map(|i| route_v4(i, 2)).collect());
    let watched = started.elapsed();
    println!(
        "MEASURE routes={n} one hold changing every route: {unwatched:?} unwatched, \
         {watched:?} with one subscriber; {} pending, +{:.1} MiB resident",
        state.read().await.route_watchers.pending(),
        rss_mib() - after_snapshot
    );

    let started = std::time::Instant::now();
    for _ in 0..n {
        assert_eq!(next_kind(&mut stream).await, RouteEventType::Announced);
    }
    println!(
        "MEASURE routes={n} the {n} pending sent in {:?}",
        started.elapsed()
    );

    // One change to a subscriber that is not behind: write to event.
    let mut samples = Vec::new();
    for k in 0..1_000 {
        let started = std::time::Instant::now();
        state.write().await.originate_route(route_v4(k, 3 + k));
        assert_eq!(next_kind(&mut stream).await, RouteEventType::Announced);
        samples.push(started.elapsed());
    }
    samples.sort();
    println!(
        "MEASURE routes={n} one change, write to event: p50 {:?}, p99 {:?}, max {:?}",
        samples[500], samples[990], samples[999]
    );
}
