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
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ironbgp_rib::RouteBuilder;
use ironbgp_types::{AsPath, NextHop, Nlri, Origin, PeerType};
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

fn route(i: u32) -> ironbgp_rib::Route<Ipv4Addr> {
    let nlri = Nlri::new(Ipv4Addr::from(0x0a00_0000_u32.wrapping_add(i)), 32).unwrap();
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

/// Writes that leave a table an unpaged listing still answers (under 4 MiB),
/// however slowly it runs: a write adds a route it may see.
const FITS_UNPAGED: u32 = 10_000;

/// No limit on the writes `writes_during` makes.
const UNBOUNDED: u32 = u32::MAX;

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

    let (routes, writes, copies) = writes_during(&state, list_all(&state), FITS_UNPAGED).await;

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

    let (_, writes, copies) = writes_during(&state, list_all(&state), FITS_UNPAGED).await;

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
        page_size: ROUTES,
        page_token: String::new(),
    }));

    let (page, writes, copies) = writes_during(&state, listing, UNBOUNDED).await;

    assert_eq!(page.unwrap().into_inner().routes.len(), ROUTES as usize);
    assert!(writes > 0, "no write ran during the listing");
    assert_eq!(copies, 0, "{copies} of {writes} writes copied the RIB");
}

async fn next(stream: &mut super::RouteEventStream) -> proto::RouteEvent {
    tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
        .await
        .expect("the stream stalled")
        .expect("the stream ended")
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writes_during_a_watch_snapshot_do_not_copy_the_rib() {
    let state = state();
    let svc = RibServiceImpl {
        state: Arc::clone(&state),
    };
    let mut stream = svc
        .watch_routes(Request::new(WatchRoutesRequest {
            peer_address: String::new(),
        }))
        .await
        .unwrap()
        .into_inner();
    let mut held = HashSet::new();
    // The snapshot is read as the stream is (ADR-083): the writes go in
    // while it is read, however many (#462).
    let snapshot = async {
        loop {
            let e = next(&mut stream).await;
            if e.r#type == proto::RouteEventType::EndInitial as i32 {
                break;
            }
            held.insert(e.route.unwrap().prefix);
        }
    };

    let ((), writes, copies) = writes_during(&state, snapshot, UNBOUNDED).await;

    assert!(writes > 0, "no write ran during the snapshot");
    assert_eq!(copies, 0, "{copies} of {writes} writes copied the RIB");
    // The initial table, then the writes made while it was read: a
    // subscriber applying them in order ends with every route.
    let wanted = ROUTES as usize + writes as usize;
    while held.len() < wanted {
        held.insert(next(&mut stream).await.route.unwrap().prefix);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writes_during_a_full_originated_listing_do_not_copy_the_rib() {
    let state = state();
    let svc = OriginationServiceImpl::new(Arc::clone(&state));
    let listing = svc.list_originated_routes(Request::new(ListOriginatedRoutesRequest {
        page_size: 0,
        page_token: String::new(),
    }));

    let (resp, writes, copies) = writes_during(&state, listing, FITS_UNPAGED).await;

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
// from the lock-hold histogram (`ironbgpd_state_lock_hold_seconds`,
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
            key.name() == "ironbgpd_state_lock_hold_seconds"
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

/// `ListRoutes` with the largest `page_size`: one page, as large as its byte
/// budget allows.
fn huge_route_page() -> (usize, usize) {
    let state = state();
    let svc = RibServiceImpl { state };
    let (resp, holds) = with_read_holds(svc.list_routes(Request::new(ListRoutesRequest {
        peer_address: String::new(),
        page_size: u32::MAX,
        page_token: String::new(),
    })));
    (resp.unwrap().into_inner().routes.len(), holds)
}

/// `ListOriginatedRoutes` with the largest `page_size`: one page, as large
/// as its byte budget allows.
fn huge_originated_page() -> (usize, usize) {
    let state = state();
    let svc = OriginationServiceImpl::new(state);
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
        holds < routes.div_ceil(super::LIST_CHUNK),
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
// other prefixes, before and after the listed ones, between every hold.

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
            // By turns below 10.0.0.0/32 and above the last listed prefix.
            let churn = |k: u32| {
                let k = k % 4_000;
                route(if k.is_multiple_of(2) {
                    0_u32.wrapping_sub(1 + k)
                } else {
                    ROUTES + k
                })
            };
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
    // The order is the address's (IPv4 only here), strictly: nothing listed
    // twice.
    let nlris: Vec<Nlri<Ipv4Addr>> = listed.iter().map(|p| p.parse().unwrap()).collect();
    for w in nlris.windows(2) {
        assert!(w[0] < w[1], "{} then {}", w[0], w[1]);
    }
    assert_each_stable_prefix_once(&listed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn originated_pages_skip_and_repeat_nothing_while_the_table_changes() {
    let state = state();
    let svc = OriginationServiceImpl::new(Arc::clone(&state));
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

// ── A listing is whole or it fails, whatever the attribute sizes (#115) ────
//
// The limit is the client's: gRPC decodes a message of at most 4 MiB unless
// told otherwise. The size of a response is taken from its encoding, not from
// the daemon's own count.

/// What a gRPC client decodes by default.
const CLIENT_LIMIT: usize = 4 * 1024 * 1024;

/// `route(i)` with `communities` standard communities of five encoded bytes
/// each.
fn rich(i: u32, communities: u32) -> ironbgp_rib::Route<Ipv4Addr> {
    let nlri = Nlri::new(Ipv4Addr::from(0x0a00_0000 + i), 32).unwrap();
    let mut route = RouteBuilder::new(nlri, Origin::Igp, AsPath::from_sequence(vec![]))
        .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 1)))
        .peer_type(PeerType::Local);
    for c in 0..communities {
        route = route.community(ironbgp_types::Community::new(0xf000_0000 + c));
    }
    route.build()
}

fn state_with(routes: Vec<ironbgp_rib::Route<Ipv4Addr>>) -> Arc<RwLock<DaemonState>> {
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
    s.originate_routes(routes);
    Arc::new(RwLock::new(s))
}

/// Which listing: the same rules hold for both.
#[derive(Clone, Copy, Debug)]
enum Listing {
    Best,
    Originated,
}

const LISTINGS: [Listing; 2] = [Listing::Best, Listing::Originated];

/// One response: its prefixes, its token and its encoded size.
struct Listed {
    prefixes: Vec<String>,
    token: String,
    size: usize,
}

async fn list(
    listing: Listing,
    state: &Arc<RwLock<DaemonState>>,
    page_size: u32,
    page_token: &str,
) -> Result<Listed, tonic::Status> {
    use prost::Message as _;
    let page_token = page_token.to_owned();
    let (routes, token, size) = match listing {
        Listing::Best => {
            let svc = RibServiceImpl {
                state: Arc::clone(state),
            };
            let r = svc
                .list_routes(Request::new(ListRoutesRequest {
                    peer_address: String::new(),
                    page_size,
                    page_token,
                }))
                .await?
                .into_inner();
            let size = r.encoded_len();
            (r.routes, r.next_page_token, size)
        }
        Listing::Originated => {
            let svc = OriginationServiceImpl::new(Arc::clone(state));
            let r = svc
                .list_originated_routes(Request::new(ListOriginatedRoutesRequest {
                    page_size,
                    page_token,
                }))
                .await?
                .into_inner();
            let size = r.encoded_len();
            (r.routes, r.next_page_token, size)
        }
    };
    Ok(Listed {
        prefixes: routes.into_iter().map(|r| r.prefix).collect(),
        token,
        size,
    })
}

/// Every page, following the tokens.
async fn pages(listing: Listing, state: &Arc<RwLock<DaemonState>>, page_size: u32) -> Vec<Listed> {
    let mut pages = vec![list(listing, state, page_size, "").await.unwrap()];
    while !pages.last().unwrap().token.is_empty() {
        let token = pages.last().unwrap().token.clone();
        pages.push(list(listing, state, page_size, &token).await.unwrap());
    }
    pages
}

fn names(range: std::ops::Range<u32>) -> Vec<String> {
    range.map(|i| route(i).nlri.to_string()).collect()
}

/// The issue's case: 5,000 routes of 256 communities are 6.6 MB, a page of
/// 5,000 by count. No page may be more than a client decodes.
#[tokio::test]
async fn pages_of_large_routes_fit_the_client_and_leave_nothing_out() {
    let state = state_with((0..5_000).map(|i| rich(i, 256)).collect());
    for listing in LISTINGS {
        let pages = pages(listing, &state, 5_000).await;
        for p in &pages {
            assert!(p.size <= CLIENT_LIMIT, "{listing:?}: {} bytes", p.size);
        }
        let listed: Vec<String> = pages.into_iter().flat_map(|p| p.prefixes).collect();
        assert_eq!(listed, names(0..5_000), "{listing:?}");
    }
}

/// A route larger than a page's bytes comes alone; its neighbours are in the
/// pages around it.
#[tokio::test]
async fn a_route_larger_than_a_page_is_listed_alone() {
    let state = state_with(vec![rich(0, 0), rich(1, 0), rich(2, 700_000), rich(3, 0)]);
    for listing in LISTINGS {
        let pages = pages(listing, &state, 100).await;
        assert!(pages[1].size > super::PAGE_BYTES, "{listing:?}");
        let listed: Vec<Vec<String>> = pages.into_iter().map(|p| p.prefixes).collect();
        assert_eq!(
            listed,
            [names(0..2), names(2..3), names(3..4)],
            "{listing:?}"
        );
    }
}

/// Without a page size: a table that fits is listed whole; one that does not
/// fails, and says what to do. It is never cut short.
#[tokio::test]
async fn an_unpaged_listing_is_whole_or_refused() {
    // 1,315 bytes or so each: 3.9 MB and 6.6 MB.
    let fits = state_with((0..2_900).map(|i| rich(i, 256)).collect());
    let does_not = state_with((0..5_000).map(|i| rich(i, 256)).collect());
    let one_too_large = state_with(vec![rich(0, 900_000)]);
    for listing in LISTINGS {
        let whole = list(listing, &fits, 0, "").await.unwrap();
        assert!(whole.size <= CLIENT_LIMIT);
        assert_eq!(whole.prefixes, names(0..2_900), "{listing:?}");
        assert_eq!(whole.token, "");

        for state in [&does_not, &one_too_large] {
            let Err(refused) = list(listing, state, 0, "").await else {
                panic!("{listing:?}: a listing over the client's limit was sent");
            };
            assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
            assert!(refused.message().contains("page_size"), "{refused}");
        }
    }
}

/// The boundary is the client's own: exactly 4 MiB is decoded, one byte more
/// is not.
#[tokio::test]
async fn an_unpaged_listing_may_be_exactly_as_large_as_a_client_decodes() {
    // Bytes the MED takes (absent, then a varint of 1 to 5 bytes after its
    // tag) make up what communities, five bytes each, do not.
    let table = |communities: u32, med: Option<u32>| {
        let mut last = rich(1, communities);
        last.med = med.map(ironbgp_types::Med::new);
        state_with(vec![rich(0, 0), last])
    };
    let meds = [None, Some(1), Some(1 << 7), Some(1 << 14), Some(1 << 21)];
    // The size with none, to work out the count from: both lengths take the
    // same number of bytes from here to 4 MiB.
    let near = list(Listing::Best, &table(800_000, None), 0, "")
        .await
        .unwrap();
    let missing = CLIENT_LIMIT - near.size;
    let (mut exact, mut over) = (0, 0);
    for wanted in [missing, missing + 1] {
        // MED sizes 0, 2, 3, 4, 5: one has each remainder modulo 5 but 1,
        // which 6 (a tag and five bytes) has.
        let (med, med_len) = [0, 6, 2, 3, 4]
            .into_iter()
            .map(|len| {
                (
                    if len == 6 {
                        Some(1 << 28)
                    } else {
                        meds[len.max(1) - 1]
                    },
                    len,
                )
            })
            .find(|(_, len)| (wanted - len) % 5 == 0)
            .unwrap();
        let communities = 800_000 + u32::try_from((wanted - med_len) / 5).unwrap();
        match list(Listing::Best, &table(communities, med), 0, "").await {
            Ok(listed) => {
                assert_eq!((wanted, listed.size), (missing, CLIENT_LIMIT));
                exact += 1;
            }
            Err(e) => {
                assert_eq!(
                    (wanted, e.code()),
                    (missing + 1, tonic::Code::FailedPrecondition)
                );
                over += 1;
            }
        }
    }
    assert_eq!((exact, over), (1, 1));
}

/// Pages go from IPv4 to IPv6 wherever the count ends one, and a page that
/// ends with the table has no token.
#[tokio::test]
async fn route_pages_cross_from_ipv4_to_ipv6() {
    let state = state_with((0..3).map(route).collect());
    let v6 = |i: u128| {
        let nlri = Nlri::new(Ipv6Addr::from((0x2001_0db8_u128 << 96) + i), 128).unwrap();
        RouteBuilder::new(nlri, Origin::Igp, AsPath::from_sequence(vec![]))
            .next_hop(NextHop::V6("2001:db8:ffff::1".parse().unwrap()))
            .peer_type(PeerType::Local)
            .build()
    };
    state
        .write()
        .await
        .originate_routes_v6((0..3).map(v6).collect());
    let mut all = names(0..3);
    all.extend((0..3).map(|i| v6(i).nlri.to_string()));

    for page_size in 1..=7 {
        let pages = pages(Listing::Best, &state, page_size).await;
        assert_eq!(pages.len(), 6_usize.div_ceil(page_size as usize));
        let listed: Vec<String> = pages.into_iter().flat_map(|p| p.prefixes).collect();
        assert_eq!(listed, all, "page_size {page_size}");
    }
}

/// With a peer filter the token says that another of that peer's routes
/// follows, not that the table goes on: the last match ends the listing.
#[tokio::test]
async fn a_filtered_listing_ends_with_the_last_match() {
    let state = state_with((0..5_000).map(route).collect());
    let peer: IpAddr = "192.0.2.9".parse().unwrap();
    {
        let mut s = state.write().await;
        for i in [100, 4_000] {
            // Beside the originated ones, on prefixes of their own.
            let mut learned = route(10_000 + i);
            learned.peer_type = PeerType::External;
            s.rib_insert_v4(ironbgp_rib::PeerId::from(peer), learned);
        }
        s.originate_routes((20_000..25_000).map(route).collect());
    }
    let svc = RibServiceImpl { state };
    let mut token = String::new();
    for (i, last) in [(10_100, false), (14_000, true)] {
        let page = svc
            .list_routes(Request::new(ListRoutesRequest {
                peer_address: peer.to_string(),
                page_size: 1,
                page_token: token,
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(page.routes.len(), 1);
        assert_eq!(page.routes[0].prefix, route(i).nlri.to_string());
        assert_eq!(page.next_page_token.is_empty(), last);
        token = page.next_page_token;
    }
}

#[tokio::test]
async fn a_token_that_is_not_a_prefix_is_refused() {
    let state = state_with(vec![route(0)]);
    for listing in LISTINGS {
        let Err(e) = list(listing, &state, 10, "page2").await else {
            panic!("{listing:?}: accepted");
        };
        assert_eq!(e.code(), tonic::Code::InvalidArgument, "{listing:?}");
    }
}
