//! #281, ADR-064: an `OriginateRoutes` or `WithdrawOriginatedRoutes` batch is
//! applied in bounded holds of the state lock, and what that may and may not
//! change for a caller.
//!
//! The expectations come from the invariants, not from the code:
//!
//! - **Latency.** A single change made while a batch is being applied waits
//!   for at most one hold of the batch, and a hold does at most `HOLD_TIME`
//!   (2 ms) of work plus one step; so what it waits for does not grow with the
//!   batch, up to the largest request the daemon takes (`MAX_REQUEST_BYTES`).
//! - **Order.** The state after a batch with single changes between its holds
//!   is the state after applying, one at a time and in that order, the
//!   batch's entries up to each hold and the single changes. A model map is
//!   the oracle. With no single change it is the state after the batch
//!   applied in one hold.
//! - **Stopping.** A shutdown that begins part way stops the batch, and the
//!   error names how many entries were applied, which are exactly the first
//!   ones in request order; a caller that goes away leaves exactly the first
//!   entries applied, and nothing more is applied later.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use proptest::prelude::*;
use prost::Message as _;
use tokio::sync::{RwLock, mpsc};
use tonic::{Code, Request};

use super::*;
use crate::daemon::HoldLimits;
use crate::lock_timing::trace::{self, Hold};
use crate::shutdown::coordinator::Management as _;

fn state() -> Arc<RwLock<DaemonState>> {
    let cfg: crate::config::Config = toml::from_str(
        "[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\n\
         [[peers]]\naddress = \"10.0.0.2\"\nremote_as = 65002\n",
    )
    .unwrap();
    let senders = cfg
        .peers
        .iter()
        .map(|p| (p.address, mpsc::channel(64).0))
        .collect();
    Arc::new(RwLock::new(DaemonState::new(
        65001,
        cfg.daemon.bgp_id,
        None,
        None,
        None,
        &cfg.peers,
        senders,
        vec![],
    )))
}

fn service(state: &Arc<RwLock<DaemonState>>, holds: batch::Holds) -> OriginationServiceImpl {
    OriginationServiceImpl {
        state: Arc::clone(state),
        holds,
        store: None,
    }
}

fn limits(prefixes: usize) -> HoldLimits {
    HoldLimits {
        prefixes,
        time: Duration::from_secs(3600),
    }
}

/// The `i`th distinct /32 from 10.0.0.0.
fn entry(i: u32) -> OriginateRouteRequest {
    OriginateRouteRequest {
        prefix: format!("{}/32", Ipv4Addr::from(0x0a00_0000 + i)),
        next_hop: "192.0.2.1".to_owned(),
        ..OriginateRouteRequest::default()
    }
}

/// The largest batch of [`entry`]s whose request is at most `bytes` encoded.
fn batch_of(bytes: usize) -> Vec<OriginateRouteRequest> {
    let mut routes = Vec::new();
    let mut size = 0;
    for i in 0.. {
        let next = entry(i);
        let field = prost::encoding::message::encoded_len(1, &next);
        if size + field > bytes {
            break;
        }
        size += field;
        routes.push(next);
    }
    let request = OriginateRoutesRequest { routes };
    assert!(request.encoded_len() <= bytes);
    request.routes
}

/// Every originated route, `page_size` 0.
async fn listing(state: &Arc<RwLock<DaemonState>>) -> Vec<proto::Route> {
    OriginationServiceImpl::new(Arc::clone(state))
        .list_originated_routes(Request::new(ListOriginatedRoutesRequest {
            page_size: 0,
            page_token: String::new(),
        }))
        .await
        .unwrap()
        .into_inner()
        .routes
}

// ── Latency: a single change waits for one bounded hold ─────────────────────

/// How far past `HOLD_TIME` a batch hold's work (CPU time) may run here: a
/// hold reads the clock after each step of 64 entries, and an unoptimised
/// test build applies an entry in some 20–50 µs, so one step can take a few
/// ms. No hold grows a table of the table's size any more: the RIB tables
/// grow a segment at a time (ADR-071). It was 40 ms while they did, which a
/// whole batch of a quarter of the largest size, in one hold, no longer
/// exceeds in a release build (some 11 ms): the negative control below
/// would pass a batch applied in one hold.
const HOLD_TOLERANCE: Duration = Duration::from_millis(10);

/// What [`singles_during`] recorded.
struct Run {
    routes: usize,
    holds: Vec<Hold>,
    /// Each single change, end to end (wall-clock).
    singles: Vec<Duration>,
}

/// How much work a hold did: its thread's CPU time in it.
fn work(hold: &Hold) -> Duration {
    hold.cpu
        .expect("the batch runs on the test's one thread: a hold ends where it began")
}

/// Applies `routes` as one batch with `limits`, on this thread, while another
/// thread makes one single change after another (1 ms apart) through the same
/// handlers, as gRPC would on the daemon's multi-threaded runtime. Every hold
/// of the state lock is traced.
async fn singles_during(routes: Vec<OriginateRouteRequest>, limits: HoldLimits) -> Run {
    let state = state();
    let tracing = trace::start(&state);
    let n = routes.len();
    let stop = Arc::new(AtomicBool::new(false));
    let started = Arc::new(AtomicBool::new(false));
    let singles = {
        let (state, stop, started) = (Arc::clone(&state), Arc::clone(&stop), Arc::clone(&started));
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let service = OriginationServiceImpl::new(state);
                let mut took = Vec::new();
                let mut i = 0_u32;
                while !stop.load(Ordering::SeqCst) {
                    let start = Instant::now();
                    service
                        .originate_route(Request::new(OriginateRouteRequest {
                            // 198.51.100.0 and up: outside the batch's range.
                            prefix: format!("{}/32", Ipv4Addr::from(0xc633_6400 + i)),
                            next_hop: "192.0.2.1".to_owned(),
                            ..OriginateRouteRequest::default()
                        }))
                        .await
                        .unwrap();
                    took.push(start.elapsed());
                    started.store(true, Ordering::SeqCst);
                    i += 1;
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                took
            })
        })
    };
    while !started.load(Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }
    let batch = service(
        &state,
        batch::Holds {
            limits,
            ..batch::Holds::default()
        },
    );
    let response = batch
        .originate_routes(Request::new(OriginateRoutesRequest { routes }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.count as usize, n);
    stop.store(true, Ordering::SeqCst);
    let singles = singles.join().unwrap();
    let holds = tracing.holds();
    let originated = state.read().await.rib.originated_routes.len();
    assert_eq!(originated, n + singles.len(), "everything was applied");
    Run {
        routes: n,
        holds,
        singles,
    }
}

/// The batch holds a queued single change waited for: those that were still
/// held once it was in the lock's queue, and were granted before it. Read
/// from the trace's one order of lock events (`trace::sequence`), not from
/// clocks: a thread descheduled at any point cannot reorder them.
fn waited_for<'a>(single: &Hold, batch: &[&'a Hold]) -> Vec<&'a Hold> {
    let Some(enqueued) = single.enqueued else {
        return Vec::new();
    };
    batch
        .iter()
        .copied()
        .filter(|h| h.released > enqueued && h.granted < single.granted)
        .collect()
}

/// The traced batch holds of `run`.
fn batch_holds(run: &Run) -> Vec<&Hold> {
    run.holds
        .iter()
        .filter(|h| h.kind == "grpc_originate_batch")
        .collect()
}

/// What is wrong with `run`, against the bound. Empty if nothing is.
///
/// - **Order** (counted): tokio's `RwLock` is first in, first out, so a
///   single change in the queue gets the lock before any batch hold asked for
///   after it. The batch asks for its next hold only after it releases the
///   last, so a single change waits for at most one batch hold: the one under
///   way when it queued, or one already queued ahead of it.
/// - **Work** (CPU time, which a loaded machine does not inflate): no batch
///   hold, and so none a single change waits for, does more than `HOLD_TIME`
///   + [`HOLD_TOLERANCE`].
fn violations(run: &Run) -> Vec<String> {
    let bound = crate::daemon::HoldLimits::DAEMON.time + HOLD_TOLERANCE;
    let batch = batch_holds(run);
    let mut wrong: Vec<String> = batch
        .iter()
        .filter(|h| work(h) > bound)
        .map(|h| format!("a batch hold did {:?} of work, over {bound:?}", work(h)))
        .collect();
    for single in run.holds.iter().filter(|h| h.kind == "grpc_originate") {
        let waited = waited_for(single, &batch);
        if waited.len() > 1 {
            wrong.push(format!(
                "a single change waited for {} batch holds after it queued",
                waited.len()
            ));
        }
        if let Some(h) = waited.iter().find(|h| work(h) > bound) {
            wrong.push(format!(
                "a single change waited for a batch hold that did {:?} of work",
                work(h)
            ));
        }
    }
    wrong
}

/// Prints what a run measured: the batch's holds and their work, and the
/// single changes' end-to-end latency (wall-clock, so for the record only).
fn report(run: &Run) {
    let batch: Vec<&Hold> = run
        .holds
        .iter()
        .filter(|h| h.kind == "grpc_originate_batch")
        .collect();
    let mut singles = run.singles.clone();
    singles.sort();
    let p99 = singles
        .get(singles.len().saturating_sub(1) * 99 / 100)
        .copied()
        .unwrap_or_default();
    eprintln!(
        "{} routes: {} batch holds, most work in one {:?}, longest wall-clock {:?}; {} single \
         changes, p99 {p99:?}, max {:?}",
        run.routes,
        batch.len(),
        batch.iter().map(|h| work(h)).max(),
        batch.iter().map(|h| h.wall).max(),
        singles.len(),
        singles.last(),
    );
}

/// #281: while a batch of the largest size the daemon takes (just under
/// `MAX_REQUEST_BYTES`, some 144,000 routes) is applied, and while one a
/// quarter of that size is, a single change waits for at most one batch hold,
/// and no batch hold does more than its bound of work. Both hold at either
/// size: what a single change waits for does not grow with the batch.
#[tokio::test]
async fn a_single_change_waits_for_one_bounded_hold_of_a_batch_of_any_size() {
    for bytes in [MAX_REQUEST_BYTES, MAX_REQUEST_BYTES / 4] {
        let routes = batch_of(bytes);
        let n = routes.len();
        let run = singles_during(routes, HoldLimits::DAEMON).await;
        report(&run);
        let batch = batch_holds(&run);
        assert!(
            batch.len() >= n.div_ceil(crate::daemon::HoldLimits::DAEMON.prefixes),
            "precondition: {n} routes in {} holds, at most 4,096 each",
            batch.len()
        );
        assert!(
            run.holds
                .iter()
                .filter(|h| h.kind == "grpc_originate")
                .any(|h| !waited_for(h, &batch).is_empty()),
            "precondition: a single change queued behind a batch hold"
        );
        let wrong = violations(&run);
        assert!(wrong.is_empty(), "{n} routes: {wrong:?}");
    }
}

/// Negative control: a batch applied in one hold, as before #281, fails the
/// same check, at the largest size (some 40 ms of work in a release build,
/// four times the tolerance).
#[tokio::test]
async fn the_check_fails_for_a_batch_in_one_hold() {
    let run = singles_during(batch_of(MAX_REQUEST_BYTES), limits(usize::MAX)).await;
    report(&run);
    let wrong = violations(&run);
    assert!(
        wrong
            .iter()
            .any(|w| w.starts_with("a single change waited for a batch hold that did")),
        "the check missed a single change waiting for a whole batch: {wrong:?}"
    );
}

/// Negative control for the order count, from sequence numbers alone: a
/// single change granted after two batch holds that were both held once it
/// queued is caught; one that waited only for the hold under way is not; and
/// the wall clock plays no part.
#[test]
fn the_order_count_catches_a_wait_through_two_holds() {
    let hold = |kind, enqueued, granted, released| Hold {
        kind,
        enqueued,
        granted,
        released,
        acquired: Instant::now(),
        wall: Duration::ZERO,
        cpu: Some(Duration::from_millis(1)),
        blocked: None,
        usage: None,
    };
    let run = |holds| Run {
        routes: 0,
        holds,
        singles: Vec::new(),
    };
    // Batch hold granted 0, single queued 1, batch released 2, single
    // granted 3: it waited for the hold under way only.
    let one = run(vec![
        hold("grpc_originate_batch", None, 0, 2),
        hold("grpc_originate", Some(1), 3, 4),
        hold("grpc_originate_batch", Some(5), 6, 7),
    ]);
    assert!(violations(&one).is_empty());
    // The batch took the lock again (granted 3) before the single change
    // queued at 1 had it (granted 5): overtaken.
    let two = run(vec![
        hold("grpc_originate_batch", None, 0, 2),
        hold("grpc_originate_batch", None, 3, 4),
        hold("grpc_originate", Some(1), 5, 6),
    ]);
    assert_eq!(
        violations(&two),
        ["a single change waited for 2 batch holds after it queued"]
    );
}

// ── Order: the state is that of the holds applied one at a time ─────────────

/// The prefixes the property draws from: few, so that single changes and
/// batch entries often name the same one.
fn prefix(i: u8) -> String {
    if i % 4 == 3 {
        format!(
            "{}/64",
            Ipv6Addr::new(0x2001, 0xdb8, 0, u16::from(i), 0, 0, 0, 0)
        )
    } else {
        format!("{}/24", Ipv4Addr::new(10, 1, i, 0))
    }
}

fn route(i: u8, med: u32) -> OriginateRouteRequest {
    let v6 = i % 4 == 3;
    OriginateRouteRequest {
        prefix: prefix(i),
        next_hop: if v6 { "2001:db8::1" } else { "192.0.2.1" }.to_owned(),
        med: Some(med),
        ..OriginateRouteRequest::default()
    }
}

/// A single change between two holds.
#[derive(Debug, Clone)]
enum Single {
    Originate(u8, u32),
    Withdraw(u8),
}

/// The model: prefix to MED of every originated route.
type Model = BTreeMap<String, u32>;

/// What the daemon lists, as the model has it.
async fn as_model(state: &Arc<RwLock<DaemonState>>) -> Model {
    listing(state)
        .await
        .into_iter()
        .map(|r| (r.prefix, r.med.expect("every route has a MED here")))
        .collect()
}

/// Applies `entries` of a batch (originate or withdraw) to the model.
fn model_batch(model: &mut Model, originate: bool, entries: &[(u8, u32)]) {
    for &(i, med) in entries {
        if originate {
            model.insert(prefix(i), med);
        } else {
            model.remove(&prefix(i));
        }
    }
}

/// Runs one case: `initial` originated first, then a batch of `entries`
/// (originated, or withdrawn if `originate` is false) with at most
/// `per_hold` per hold, and `singles[k]` made after the batch's `k`th hold.
/// After each hold the daemon's listing must be the model's; at the end too.
/// With no single change, the end state must equal that of the same batch
/// applied in one hold.
async fn order_case(
    initial: Vec<(u8, u32)>,
    originate: bool,
    entries: Vec<(u8, u32)>,
    per_hold: usize,
    singles: Vec<Vec<Single>>,
) {
    let state = state();
    let plain = OriginationServiceImpl::new(Arc::clone(&state));
    let mut model = Model::new();
    for &(i, med) in &initial {
        plain
            .originate_route(Request::new(route(i, med)))
            .await
            .unwrap();
    }
    model_batch(&mut model, true, &initial);
    assert_eq!(as_model(&state).await, model, "initial");

    let (between, mut paused) = mpsc::channel(1);
    let batched = service(
        &state,
        batch::Holds {
            limits: limits(per_hold),
            between: Some(between),
            ..batch::Holds::default()
        },
    );
    // Owns the service, so that the pause channel closes when the call ends.
    let entries_ = &entries;
    let call = async move {
        let entries = entries_;
        if originate {
            batched
                .originate_routes(Request::new(OriginateRoutesRequest {
                    routes: entries.iter().map(|&(i, med)| route(i, med)).collect(),
                }))
                .await
                .map(|r| r.into_inner().count)
        } else {
            batched
                .withdraw_originated_routes(Request::new(WithdrawOriginatedRoutesRequest {
                    prefixes: entries.iter().map(|&(i, _)| prefix(i)).collect(),
                }))
                .await
                .map(|r| r.into_inner().count)
        }
    };
    let drive = async {
        let mut applied = 0;
        let mut hold = 0;
        while let Some(pause) = paused.recv().await {
            let pause: batch::Between = pause;
            assert!(
                pause.applied > applied && pause.applied - applied <= per_hold,
                "a hold applied {} entries; at most {per_hold}",
                pause.applied - applied
            );
            model_batch(&mut model, originate, &entries[applied..pause.applied]);
            applied = pause.applied;
            assert_eq!(as_model(&state).await, model, "after hold {hold}");
            for single in singles.get(hold).into_iter().flatten() {
                match *single {
                    Single::Originate(i, med) => {
                        plain
                            .originate_route(Request::new(route(i, med)))
                            .await
                            .unwrap();
                        model.insert(prefix(i), med);
                    }
                    Single::Withdraw(i) => {
                        plain
                            .withdraw_originated_route(Request::new(
                                WithdrawOriginatedRouteRequest { prefix: prefix(i) },
                            ))
                            .await
                            .unwrap();
                        model.remove(&prefix(i));
                    }
                }
            }
            hold += 1;
            pause.resume.send(()).unwrap();
        }
        (applied, model)
    };
    let (count, (applied, mut model)) = tokio::join!(call, drive);
    assert_eq!(count.unwrap() as usize, entries.len());
    model_batch(&mut model, originate, &entries[applied..]);
    let end = as_model(&state).await;
    assert_eq!(end, model, "at the end");

    if singles.iter().all(Vec::is_empty) {
        // The same batch in one hold, on a daemon in the same initial state.
        let atomic = state_with(&initial).await;
        let one = service(
            &atomic,
            batch::Holds {
                limits: limits(usize::MAX),
                ..batch::Holds::default()
            },
        );
        if originate {
            one.originate_routes(Request::new(OriginateRoutesRequest {
                routes: entries.iter().map(|&(i, med)| route(i, med)).collect(),
            }))
            .await
            .unwrap();
        } else {
            one.withdraw_originated_routes(Request::new(WithdrawOriginatedRoutesRequest {
                prefixes: entries.iter().map(|&(i, _)| prefix(i)).collect(),
            }))
            .await
            .unwrap();
        }
        assert_eq!(
            listing(&state).await,
            listing(&atomic).await,
            "in holds and in one hold, the same routes"
        );
    }
}

async fn state_with(initial: &[(u8, u32)]) -> Arc<RwLock<DaemonState>> {
    let state = state();
    let plain = OriginationServiceImpl::new(Arc::clone(&state));
    for &(i, med) in initial {
        plain
            .originate_route(Request::new(route(i, med)))
            .await
            .unwrap();
    }
    state
}

/// A batch's entries: no two for one prefix with different MEDs (the daemon
/// refuses that, ADR-018), and identical ones now and then.
fn entries() -> impl Strategy<Value = Vec<(u8, u32)>> {
    prop::collection::vec((0_u8..24, 0_u32..4), 0..40).prop_map(|drawn| {
        let mut first: BTreeMap<u8, u32> = BTreeMap::new();
        drawn
            .into_iter()
            .map(|(i, med)| (i, *first.entry(i).or_insert(med)))
            .collect()
    })
}

fn single() -> impl Strategy<Value = Single> {
    prop_oneof![
        (0_u8..24, 10_u32..14).prop_map(|(i, med)| Single::Originate(i, med)),
        (0_u8..24).prop_map(Single::Withdraw),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    /// #281: whatever the hold limit (driven down to one entry a hold, many
    /// times below the batch), and whatever single changes land between
    /// holds, each prefix ends as the last write to it left it, in the order
    /// the lock took them; a reader between two holds sees exactly the first
    /// entries applied; and with nothing between the holds the result is the
    /// batch applied in one hold.
    #[test]
    fn a_batch_in_holds_is_its_entries_in_order_with_singles_between(
        initial in prop::collection::vec((0_u8..24, 20_u32..22), 0..12),
        originate in any::<bool>(),
        entries in entries(),
        per_hold in 1_usize..6,
        singles in prop::collection::vec(prop::collection::vec(single(), 0..3), 0..8),
    ) {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(order_case(initial, originate, entries, per_hold, singles));
    }
}

/// Last writer wins, both ways round, for one prefix: a single change made
/// before the batch's hold for that prefix is replaced by the batch's entry;
/// one made after it replaces it.
#[tokio::test]
async fn the_later_of_a_batch_entry_and_a_single_change_stays() {
    // Six entries, two a hold: prefix 4 is applied in the third hold and
    // prefix 0 in the first. After the first hold, prefix 4 is changed (the
    // batch's later entry replaces it); after the second, prefix 0 (it
    // replaces the batch's earlier entry).
    let entries: Vec<(u8, u32)> = (0..6).map(|i| (i, 1)).collect();
    let state = state();
    let (between, mut paused) = mpsc::channel(1);
    let batched = service(
        &state,
        batch::Holds {
            limits: limits(2),
            between: Some(between),
            ..batch::Holds::default()
        },
    );
    let plain = OriginationServiceImpl::new(Arc::clone(&state));
    let request = Request::new(OriginateRoutesRequest {
        routes: entries.iter().map(|&(i, med)| route(i, med)).collect(),
    });
    // Owns the service, so that the pause channel closes when the call ends.
    let call = async move { batched.originate_routes(request).await };
    let drive = async {
        let mut k = 0;
        while let Some(pause) = paused.recv().await {
            let pause: batch::Between = pause;
            match k {
                0 => {
                    plain
                        .originate_route(Request::new(route(4, 99)))
                        .await
                        .unwrap();
                }
                1 => {
                    plain
                        .originate_route(Request::new(route(0, 77)))
                        .await
                        .unwrap();
                }
                _ => {}
            }
            k += 1;
            pause.resume.send(()).unwrap();
        }
    };
    let (response, ()) = tokio::join!(call, drive);
    response.unwrap();
    let end = as_model(&state).await;
    assert_eq!(
        end.get(&prefix(4)),
        Some(&1),
        "the batch's entry came later"
    );
    assert_eq!(
        end.get(&prefix(0)),
        Some(&77),
        "the single change came later"
    );
}

// ── Stopping part way ───────────────────────────────────────────────────────

/// A shutdown that begins between two holds stops the batch: the error is
/// `UNAVAILABLE`, says how many entries were applied, and those are exactly
/// the first ones in request order. Nothing more is applied.
#[tokio::test]
async fn a_shutdown_part_way_stops_the_batch_and_says_how_much_was_applied() {
    for withdraw in [false, true] {
        let state = state();
        let lifecycle = crate::management::Lifecycle::default();
        let (between, mut paused) = mpsc::channel(1);
        let batched = service(
            &state,
            batch::Holds {
                limits: limits(3),
                lifecycle: lifecycle.clone(),
                between: Some(between),
            },
        );
        let routes: Vec<_> = (0..20).map(entry).collect();
        if withdraw {
            OriginationServiceImpl::new(Arc::clone(&state))
                .originate_routes(Request::new(OriginateRoutesRequest {
                    routes: routes.clone(),
                }))
                .await
                .unwrap();
        }
        // Owns the service, so that the pause channel closes when the call
        // ends.
        let routes_ = &routes;
        let call = async move {
            let routes = routes_;
            if withdraw {
                batched
                    .withdraw_originated_routes(Request::new(WithdrawOriginatedRoutesRequest {
                        prefixes: routes.iter().map(|r| r.prefix.clone()).collect(),
                    }))
                    .await
                    .map(drop)
            } else {
                batched
                    .originate_routes(Request::new(OriginateRoutesRequest {
                        routes: routes.clone(),
                    }))
                    .await
                    .map(drop)
            }
        };
        let drive = async {
            let mut seen = Vec::new();
            while let Some(pause) = paused.recv().await {
                let pause: batch::Between = pause;
                seen.push(pause.applied);
                if pause.applied >= 6 {
                    lifecycle.refuse_mutations();
                }
                pause.resume.send(()).unwrap();
            }
            seen
        };
        let (status, seen) = tokio::join!(call, drive);
        let status = status.expect_err("stopped part way");
        assert_eq!(seen, [3, 6], "no hold after the shutdown began");
        assert_eq!(status.code(), Code::Unavailable, "{status:?}");
        assert!(
            status
                .message()
                .contains("the first 6 of the 20 entries, in request order, were applied"),
            "{status:?}"
        );
        let listed: Vec<String> = listing(&state)
            .await
            .into_iter()
            .map(|r| r.prefix)
            .collect();
        let expected: Vec<String> = if withdraw {
            routes[6..].iter().map(|r| r.prefix.clone()).collect()
        } else {
            routes[..6].iter().map(|r| r.prefix.clone()).collect()
        };
        assert_eq!(listed, expected, "withdraw: {withdraw}");
    }
}

/// A shutdown that began before the batch's first hold applies none of it.
#[tokio::test]
async fn a_shutdown_before_the_first_hold_applies_nothing() {
    let state = state();
    let lifecycle = crate::management::Lifecycle::default();
    lifecycle.refuse_mutations();
    let batched = service(
        &state,
        batch::Holds {
            lifecycle,
            ..batch::Holds::default()
        },
    );
    let status = batched
        .originate_routes(Request::new(OriginateRoutesRequest {
            routes: (0..5).map(entry).collect(),
        }))
        .await
        .expect_err("refused");
    assert_eq!(status.code(), Code::Unavailable);
    assert!(
        status.message().contains("none of the 5 entries"),
        "{status:?}"
    );
    assert!(listing(&state).await.is_empty());
}

/// A caller that goes away between two holds (the handler is dropped) leaves
/// exactly the first entries applied, and nothing more is applied after.
#[tokio::test]
async fn a_cancelled_batch_leaves_exactly_its_first_entries() {
    let state = state();
    let (between, mut paused) = mpsc::channel(1);
    let batched = service(
        &state,
        batch::Holds {
            limits: limits(4),
            between: Some(between),
            ..batch::Holds::default()
        },
    );
    let routes: Vec<_> = (0..20).map(entry).collect();
    let mut call = Box::pin(
        batched.originate_routes(Request::new(OriginateRoutesRequest {
            routes: routes.clone(),
        })),
    );
    let mut pauses = 0;
    let applied = loop {
        tokio::select! {
            _ = &mut call => panic!("the batch finished"),
            pause = paused.recv() => {
                let pause: batch::Between = pause.unwrap();
                pauses += 1;
                if pauses == 2 {
                    // Not resumed: the caller goes away here.
                    break pause.applied;
                }
                pause.resume.send(()).unwrap();
            }
        }
    };
    drop(call);
    assert_eq!(applied, 8);
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    let listed: Vec<String> = listing(&state)
        .await
        .into_iter()
        .map(|r| r.prefix)
        .collect();
    let expected: Vec<String> = routes[..applied].iter().map(|r| r.prefix.clone()).collect();
    assert_eq!(listed, expected);
}

// ── A refusal's message fits in its trailer ─────────────────────────────────

/// A list of problems is described by its count, then as many of the first as
/// fit, then how many are not shown, in at most `MESSAGE_BYTES`; a few short
/// problems are all shown; a first problem too long to fit is shown in part;
/// multi-byte characters are never split.
#[test]
fn a_refusal_lists_the_count_and_the_first_problems_within_the_budget() {
    let few: Vec<String> = (0..3).map(|i| format!("problem {i}")).collect();
    assert_eq!(
        batch::bounded_list(&few, "nothing was originated"),
        "3 problem(s), nothing was originated: problem 0; problem 1; problem 2"
    );

    let many: Vec<String> = (0..100_000)
        .map(|i| format!("routes[{i}] is wrong"))
        .collect();
    let message = batch::bounded_list(&many, "nothing was originated");
    assert!(message.len() <= batch::MESSAGE_BYTES, "{}", message.len());
    assert!(message.starts_with("100000 problem(s), nothing was originated: routes[0] is wrong;"));
    let shown = message.matches(" is wrong").count();
    assert!(shown > 10, "{message}");
    assert!(
        message.ends_with(&format!("; and {} more not shown", 100_000 - shown)),
        "{message}"
    );

    let huge = vec!["é".repeat(10_000), "next".to_owned()];
    let message = batch::bounded_list(&huge, "nothing was originated");
    assert!(message.len() <= batch::MESSAGE_BYTES, "{}", message.len());
    assert!(message.ends_with("…; and 1 more not shown"), "{message}");

    let echoed = batch::bounded(tonic::Status::invalid_argument("x".repeat(4 << 20)));
    assert_eq!(echoed.code(), Code::InvalidArgument);
    assert!(echoed.message().len() <= batch::MESSAGE_BYTES);
    assert!(
        echoed
            .message()
            .ends_with(&format!("({} bytes, cut)", 4 << 20))
    );
}

/// ADR-073: the originated-route store must never lack a route the RIB still
/// originates, or a later start claims preserved state that was not. A
/// withdrawal cut off before it is applied (its caller went away while it
/// waited for the state lock) must leave the route in the store, single and
/// batch alike. Codex review of #481.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_withdrawal_cut_off_before_it_is_applied_leaves_the_route_in_the_store() {
    use crate::originated_store::{Opened, OriginatedStore};
    for batch in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store");
        let (store, _) = OriginatedStore::open(&path, Arc::new(|_| {}));
        // Confirmed, as by sessions whose first OPEN cleared F (#501), so
        // that the next start may believe it.
        store.as_ref().unwrap().confirm().await;
        let state = state();
        let svc = OriginationServiceImpl {
            state: Arc::clone(&state),
            holds: batch::Holds::default(),
            store: store.clone(),
        };
        svc.originate_route(Request::new(entry(0))).await.unwrap();
        let prefix = entry(0).prefix;
        let held = state.write().await;
        let withdrawal = async {
            if batch {
                svc.withdraw_originated_routes(Request::new(WithdrawOriginatedRoutesRequest {
                    prefixes: vec![prefix.clone()],
                }))
                .await
                .map(drop)
            } else {
                svc.withdraw_originated_route(Request::new(WithdrawOriginatedRouteRequest {
                    prefix: prefix.clone(),
                }))
                .await
                .map(drop)
            }
        };
        assert!(
            tokio::time::timeout(Duration::from_millis(500), withdrawal)
                .await
                .is_err(),
            "the withdrawal should wait for the state lock"
        );
        drop(held);
        assert_eq!(
            state.read().await.rib.originated_routes.len(),
            1,
            "the route is still originated"
        );
        drop(svc);
        drop(store);
        let (_, opened) = OriginatedStore::open(&path, Arc::new(|_| {}));
        let Opened::Intact(contents) = opened else {
            panic!("batch {batch}: {opened:?}");
        };
        assert_eq!(
            (contents.originations, contents.withdrawals),
            (1, 0),
            "batch {batch}: the store dropped a route the RIB still originates"
        );
    }
}
