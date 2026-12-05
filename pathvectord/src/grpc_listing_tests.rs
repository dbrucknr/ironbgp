// grpc_listing_tests.rs — a whole-table listing does not make a concurrent
// write copy the RIB (#107).
//
// The daemon keeps its Loc-RIBs in an `Arc<RibSnapshot>` and changes them
// with `Arc::make_mut`, which copies both tables when anyone else holds a
// clone. A listing that held a clone while it walked a full table made the
// next write (a block, say) copy 3M routes under the write lock: 0.5 s
// measured (`lock_hold_survey_originated`). The oracle here is that copy
// itself: the address of the RIB a write leaves behind. A write that copies
// leaves a new allocation; one that does not, the same.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use pathvector_rib::RouteBuilder;
use pathvector_types::{AsPath, NextHop, Nlri, Origin, PeerType};
use tokio::sync::RwLock;
use tokio_stream::StreamExt as _;
use tonic::Request;

use super::{OriginationServiceImpl, RibServiceImpl, proto};
use crate::DaemonState;
use crate::daemon::mutants::{Mutant, activate};
use proto::{
    ListOriginatedRoutesRequest, ListRoutesRequest, WatchRoutesRequest,
    origination_service_server::OriginationService, rib_service_server::RibService,
};

/// Enough that a listing takes long enough for writes on another thread to
/// overlap it, and many `LIST_CHUNK`s.
const ROUTES: u32 = 50_000;

fn route(i: u32) -> pathvector_rib::Route<Ipv4Addr> {
    let nlri = Nlri::new(Ipv4Addr::from(0x0a00_0000 + i), 32).unwrap();
    RouteBuilder::new(nlri, Origin::Igp, AsPath::from_sequence(vec![]))
        .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 1)))
        .peer_type(PeerType::Local)
        .build()
}

fn state() -> Arc<RwLock<DaemonState>> {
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
    s.originate_routes((0..ROUTES).map(route).collect());
    Arc::new(RwLock::new(s))
}

/// No limit on the writes `writes_during` makes.
const UNBOUNDED: u32 = u32::MAX;

/// The most writes a watch test makes. Each write is one event on the
/// daemon's route broadcast (capacity 1024, `DaemonState::new`), and the
/// test reads none of them until the snapshot is done. More than 1024
/// unread events correctly end the stream with "fell behind" (`DataLoss`),
/// which a loaded runner reached in 27 of 30 runs.
const WATCH_WRITES: u32 = 512;

/// Writes made while `listing` runs (at most `limit`), and how many of them
/// copied the RIB.
/// The writer runs on another worker thread, as a block's RPC would, and
/// takes the write lock whenever the listing does not hold the read lock.
/// (The listing runs on the test's own thread, where a mutant applies.)
async fn writes_during<T>(
    state: &Arc<RwLock<DaemonState>>,
    listing: impl Future<Output = T>,
    limit: u32,
) -> (T, u32, u32) {
    let listing_on = Arc::new(AtomicBool::new(true));
    let writer = tokio::spawn({
        let state = Arc::clone(state);
        let listing_on = Arc::clone(&listing_on);
        async move {
            let (mut writes, mut copies) = (0, 0);
            let mut k = ROUTES * 2;
            while listing_on.load(Ordering::Relaxed) && writes < limit {
                {
                    let mut s = state.write().await;
                    let before = Arc::as_ptr(&s.rib);
                    s.originate_route(route(k));
                    k += 1;
                    writes += 1;
                    if Arc::as_ptr(&s.rib) != before {
                        copies += 1;
                    }
                }
                tokio::task::yield_now().await;
            }
            (writes, copies)
        }
    });
    let out = listing.await;
    listing_on.store(false, Ordering::Relaxed);
    let (writes, copies) = writer.await.unwrap();
    (out, writes, copies)
}

async fn list_all(state: &Arc<RwLock<DaemonState>>) -> Vec<proto::Route> {
    let svc = RibServiceImpl {
        state: Arc::clone(state),
    };
    svc.list_routes(Request::new(ListRoutesRequest {
        peer_address: String::new(),
        page_size: 0,
        page_token: String::new(),
    }))
    .await
    .unwrap()
    .into_inner()
    .routes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writes_during_a_full_route_listing_do_not_copy_the_rib() {
    let state = state();

    let (routes, writes, copies) = writes_during(&state, list_all(&state), UNBOUNDED).await;

    assert!(writes > 0, "no write ran during the listing");
    assert_eq!(copies, 0, "{copies} of {writes} writes copied the RIB");
    // Every route there before the listing, once.
    let prefixes: HashSet<&str> = routes.iter().map(|r| r.prefix.as_str()).collect();
    assert_eq!(prefixes.len(), routes.len(), "a prefix listed twice");
    for i in 0..ROUTES {
        let p = route(i).nlri.to_string();
        assert!(prefixes.contains(p.as_str()), "{p} missing");
    }
}

/// Negative control: a listing that holds the snapshot across its walk, as
/// before #107, makes a write meanwhile copy the RIB.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_copy_check_fails_when_a_listing_holds_the_snapshot() {
    let _mutant = activate(Mutant::ListingHoldsSnapshot);
    let state = state();

    let (_, writes, copies) = writes_during(&state, list_all(&state), UNBOUNDED).await;

    assert!(writes > 0 && copies > 0, "writes {writes}, copies {copies}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writes_during_a_paged_route_listing_do_not_copy_the_rib() {
    let state = state();
    let svc = RibServiceImpl {
        state: Arc::clone(&state),
    };
    let listing = svc.list_routes(Request::new(ListRoutesRequest {
        peer_address: String::new(),
        page_size: 100,
        page_token: String::new(),
    }));

    let (page, writes, copies) = writes_during(&state, listing, UNBOUNDED).await;

    assert_eq!(page.unwrap().into_inner().routes.len(), 100);
    assert!(writes > 0, "no write ran during the listing");
    assert_eq!(copies, 0, "{copies} of {writes} writes copied the RIB");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writes_during_a_watch_snapshot_do_not_copy_the_rib() {
    let state = state();
    let svc = RibServiceImpl {
        state: Arc::clone(&state),
    };
    let watch = svc.watch_routes(Request::new(WatchRoutesRequest {
        peer_address: String::new(),
    }));

    let (stream, writes, copies) = writes_during(&state, watch, WATCH_WRITES).await;

    assert!(writes > 0, "no write ran during the snapshot");
    assert_eq!(copies, 0, "{copies} of {writes} writes copied the RIB");
    // The initial table, then the writes made while it was read: a
    // subscriber applying them in order ends with every route.
    let mut stream = stream.unwrap().into_inner();
    let mut held = HashSet::new();
    let mut initial_done = false;
    let wanted = ROUTES as usize + writes as usize;
    while !(initial_done && held.len() >= wanted) {
        let e = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
            .await
            .expect("the stream stalled")
            .expect("the stream ended")
            .unwrap();
        if e.r#type == proto::RouteEventType::EndInitial as i32 {
            initial_done = true;
            continue;
        }
        held.insert(e.route.unwrap().prefix);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writes_during_a_full_originated_listing_do_not_copy_the_rib() {
    let state = state();
    let svc = OriginationServiceImpl {
        state: Arc::clone(&state),
    };
    let listing = svc.list_originated_routes(Request::new(ListOriginatedRoutesRequest {
        page_size: 0,
        page_token: String::new(),
    }));

    let (resp, writes, copies) = writes_during(&state, listing, UNBOUNDED).await;

    assert!(writes > 0, "no write ran during the listing");
    assert_eq!(copies, 0, "{copies} of {writes} writes copied the RIB");
    let routes = resp.unwrap().into_inner().routes;
    let prefixes: HashSet<String> = routes.iter().map(|r| r.prefix.clone()).collect();
    assert_eq!(prefixes.len(), routes.len(), "a prefix listed twice");
    assert!(routes.len() >= ROUTES as usize);
}

// ── A page is read a chunk per hold, whatever `page_size` asks for ─────────
//
// The oracle is the number of holds of the read lock the call makes, counted
// from the lock-hold histogram (`pathvectord_state_lock_hold_seconds`,
// kind `grpc_read`) that the capacity harness and the survey read. Returning
// `r` routes a chunk per hold takes at least ⌈r / LIST_CHUNK⌉ holds for them;
// one hold for the whole page takes one.

/// `f`'s result and the `grpc_read` holds it made, on this thread.
fn with_read_holds<T>(f: impl Future<Output = T>) -> (T, usize) {
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let out = metrics::with_local_recorder(&recorder, || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    });
    let holds = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(key, ..)| {
            let key = key.key();
            key.name() == "pathvectord_state_lock_hold_seconds"
                && key
                    .labels()
                    .any(|l| l.key() == "kind" && l.value() == "grpc_read")
        })
        .map(|(.., value)| match value {
            DebugValue::Histogram(v) => v.len(),
            other => panic!("expected a histogram, got {other:?}"),
        })
        .sum();
    (out, holds)
}

/// `ListRoutes` with the largest `page_size`: the keys, then the page.
fn huge_route_page() -> (usize, usize) {
    let state = state();
    let svc = RibServiceImpl { state };
    let (resp, holds) = with_read_holds(svc.list_routes(Request::new(ListRoutesRequest {
        peer_address: String::new(),
        page_size: u32::MAX,
        page_token: String::new(),
    })));
    let resp = resp.unwrap().into_inner();
    assert!(
        resp.next_page_token.is_empty(),
        "one page holds the whole table"
    );
    (resp.routes.len(), holds)
}

/// `ListOriginatedRoutes` with the largest `page_size`: one page, as large
/// as its byte budget allows.
fn huge_originated_page() -> (usize, usize) {
    let state = state();
    let svc = OriginationServiceImpl { state };
    let (resp, holds) = with_read_holds(svc.list_originated_routes(Request::new(
        ListOriginatedRoutesRequest {
            page_size: u32::MAX,
            page_token: String::new(),
        },
    )));
    (resp.unwrap().into_inner().routes.len(), holds)
}

#[test]
fn a_huge_route_page_is_read_a_chunk_per_hold() {
    let (routes, holds) = huge_route_page();
    assert_eq!(routes, ROUTES as usize);
    // Reading the keys and converting the page each take a hold per chunk.
    let per_pass = routes.div_ceil(super::LIST_CHUNK);
    assert!(
        holds >= 2 * per_pass,
        "{routes} routes in {holds} holds: at most {} per hold allowed",
        super::LIST_CHUNK
    );
}

#[test]
fn a_huge_originated_page_is_read_a_chunk_per_hold() {
    let (routes, holds) = huge_originated_page();
    assert!(
        routes > super::LIST_CHUNK,
        "only {routes} routes in the page"
    );
    assert!(
        holds >= routes.div_ceil(super::LIST_CHUNK),
        "{routes} routes in {holds} holds: at most {} per hold allowed",
        super::LIST_CHUNK
    );
}

/// Negative control: a page read in one hold, as before, fails the checks.
#[test]
fn the_chunk_check_fails_when_a_page_is_read_in_one_hold() {
    let _mutant = activate(Mutant::PageInOneHold);
    let (routes, holds) = huge_route_page();
    assert!(
        holds < 2 * routes.div_ceil(super::LIST_CHUNK),
        "ListRoutes: {routes} routes in {holds} holds"
    );
    let (routes, holds) = huge_originated_page();
    assert!(
        holds < routes.div_ceil(super::LIST_CHUNK),
        "ListOriginatedRoutes: {routes} routes in {holds} holds"
    );
}

// ── Pages stay consistent while writes go in between chunks ───────────────
//
// ADR-033: a prefix present for the whole of a paged listing appears in
// exactly one page, and pages follow each other in the listing's order,
// however the table changes around it. The writer here adds and removes
// other prefixes, interleaved with the listed ones in both orders (string
// for `ListRoutes`, address for `ListOriginatedRoutes`), between every hold.

/// Runs `listing` while another thread churns prefixes not in `0..ROUTES`:
/// each write originates one and withdraws the one before. Returns the
/// listing's result and the number of writes.
async fn churn_during<T>(
    state: &Arc<RwLock<DaemonState>>,
    listing: impl Future<Output = T>,
) -> (T, u32) {
    let listing_on = Arc::new(AtomicBool::new(true));
    let writer = tokio::spawn({
        let state = Arc::clone(state);
        let listing_on = Arc::clone(&listing_on);
        async move {
            let mut writes = 0_u32;
            // 10.0.195.80/32 onwards: in string order among the listed
            // prefixes ("10.0.195.80/32" < "10.0.196.0/32" < "10.0.20.0/32").
            let churn = |k: u32| route(ROUTES + k % 4_000);
            while listing_on.load(Ordering::Relaxed) {
                {
                    let mut s = state.write().await;
                    s.originate_route(churn(writes + 1));
                    s.withdraw_originated_route(churn(writes).nlri);
                    writes += 1;
                }
                tokio::task::yield_now().await;
            }
            writes
        }
    });
    let out = listing.await;
    listing_on.store(false, Ordering::Relaxed);
    (out, writer.await.unwrap())
}

/// Every prefix in `0..ROUTES` exactly once among `listed`.
fn assert_each_stable_prefix_once(listed: &[String]) {
    let mut seen: HashMap<&str, u32> = HashMap::new();
    for p in listed {
        *seen.entry(p.as_str()).or_default() += 1;
    }
    for i in 0..ROUTES {
        let p = route(i).nlri.to_string();
        assert_eq!(seen.get(p.as_str()).copied(), Some(1), "{p}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn route_pages_skip_and_repeat_nothing_while_the_table_changes() {
    let state = state();
    let svc = RibServiceImpl {
        state: Arc::clone(&state),
    };
    let pages = async {
        let (mut listed, mut token, mut pages) = (Vec::new(), String::new(), 0);
        loop {
            let resp = svc
                .list_routes(Request::new(ListRoutesRequest {
                    peer_address: String::new(),
                    // More than a chunk, so each page spans several holds.
                    page_size: 3_000,
                    page_token: token,
                }))
                .await
                .unwrap()
                .into_inner();
            pages += 1;
            listed.extend(resp.routes.into_iter().map(|r| r.prefix));
            if resp.next_page_token.is_empty() {
                return (listed, pages);
            }
            assert_eq!(Some(&resp.next_page_token), listed.last(), "the token");
            token = resp.next_page_token;
        }
    };

    let ((listed, pages), writes) = churn_during(&state, pages).await;

    assert!(writes > 0 && pages > 1, "writes {writes}, pages {pages}");
    // The order is the prefix string's, strictly: nothing listed twice.
    for w in listed.windows(2) {
        assert!(w[0] < w[1], "{} then {}", w[0], w[1]);
    }
    assert_each_stable_prefix_once(&listed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn originated_pages_skip_and_repeat_nothing_while_the_table_changes() {
    let state = state();
    let svc = OriginationServiceImpl {
        state: Arc::clone(&state),
    };
    let pages = async {
        let (mut listed, mut token, mut pages) = (Vec::new(), String::new(), 0);
        loop {
            let resp = svc
                .list_originated_routes(Request::new(ListOriginatedRoutesRequest {
                    page_size: 3_000,
                    page_token: token,
                }))
                .await
                .unwrap()
                .into_inner();
            pages += 1;
            listed.extend(resp.routes.into_iter().map(|r| r.prefix));
            if resp.next_page_token.is_empty() {
                return (listed, pages);
            }
            token = resp.next_page_token;
        }
    };

    let ((listed, pages), writes) = churn_during(&state, pages).await;

    assert!(writes > 0 && pages > 1, "writes {writes}, pages {pages}");
    // The order is the address's (IPv4 only here), strictly.
    let nlris: Vec<Nlri<Ipv4Addr>> = listed.iter().map(|p| p.parse().unwrap()).collect();
    for w in nlris.windows(2) {
        assert!(w[0] < w[1], "{} then {}", w[0], w[1]);
    }
    assert_each_stable_prefix_once(&listed);
}
