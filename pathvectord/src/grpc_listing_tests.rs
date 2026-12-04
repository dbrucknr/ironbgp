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

/// Writes made while `listing` runs, and how many of them copied the RIB.
/// The writer runs on another worker thread, as a block's RPC would, and
/// takes the write lock whenever the listing does not hold the read lock.
/// (The listing runs on the test's own thread, where a mutant applies.)
async fn writes_during<T>(
    state: &Arc<RwLock<DaemonState>>,
    listing: impl Future<Output = T>,
) -> (T, u32, u32) {
    let listing_on = Arc::new(AtomicBool::new(true));
    let writer = tokio::spawn({
        let state = Arc::clone(state);
        let listing_on = Arc::clone(&listing_on);
        async move {
            let (mut writes, mut copies) = (0, 0);
            let mut k = ROUTES * 2;
            while listing_on.load(Ordering::Relaxed) {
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

    let (routes, writes, copies) = writes_during(&state, list_all(&state)).await;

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

    let (_, writes, copies) = writes_during(&state, list_all(&state)).await;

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

    let (page, writes, copies) = writes_during(&state, listing).await;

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

    let (stream, writes, copies) = writes_during(&state, watch).await;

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

    let (resp, writes, copies) = writes_during(&state, listing).await;

    assert!(writes > 0, "no write ran during the listing");
    assert_eq!(copies, 0, "{copies} of {writes} writes copied the RIB");
    let routes = resp.unwrap().into_inner().routes;
    let prefixes: HashSet<String> = routes.iter().map(|r| r.prefix.clone()).collect();
    assert_eq!(prefixes.len(), routes.len(), "a prefix listed twice");
    assert!(routes.len() >= ROUTES as usize);
}
