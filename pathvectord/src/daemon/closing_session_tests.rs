// daemon/closing_session_tests.rs — issue #171: once the daemon has decided to
// end a session, nothing more from it may change state.
//
// RFC 4271 §6.7: "If the BGP speaker decides to terminate its BGP connection
// with a neighbor because the number of address prefixes received from the
// neighbor exceeds the locally-configured, upper bound, then the speaker MUST
// send the neighbor a NOTIFICATION message with the Error Code Cease."
// RFC 4486 §4 requires the same with the subcode "Maximum Number of Prefixes
// Reached".
//
// RFC 4271 §8.2.2, Established state: "In response to an AutomaticStop event
// (Event 8), the local system: - sends a NOTIFICATION with a Cease, [...]
// - deletes all routes associated with this connection, - releases all BGP
// resources, - drops the TCP connection, [...] changes its state to Idle."
// The ManualStop (Event 2) and UpdateMsgErr (Event 28) steps end the same way,
// and the section names the prefix limit as "One reason for an AutomaticStop
// event". An UPDATE is only processed in the Established state, which the
// connection leaves with that decision. The daemon decides before the session
// task has acted, so UPDATEs the task already forwarded are still queued.

use std::{
    collections::{BTreeSet, HashMap},
    net::IpAddr,
    sync::{Arc, Mutex},
    time::Instant,
};

use pathvector_rib::BestPathChange;
use pathvector_session::{
    fsm::SessionInfo,
    message::{
        Capability, CeaseError, NotificationError, NotificationMessage, PathAttribute,
        UpdateMessage,
    },
    transport::{SessionCommand, SessionEvent, TerminationReason},
};
use pathvector_types::{AfiSafi, AsPath, Asn, Community, PeerType};
use proptest::prelude::*;
use tokio::sync::{RwLock, mpsc};

use super::issue_81_82_tests::support::{
    a, b, bh4, bh6, eor_v4, eor_v6, established_gr, p4, p6, reestablish_a, v4_update, v4_withdraw,
    v6_update, v6_withdraw,
};
use super::last_feasible_tests::{
    AS_A, AS_B, LOCAL_AS, PEER_A, PEER_B, Receivers, drain, expire_mrai, sent_to,
};
use super::tests::{RecordingFib, make_state, with_recording_fib};
use super::{DaemonState, run_event_loop};
use crate::blackhole::BlackholeScope;

const SEED_V4: &str = "192.0.2.0/25";
const SEED_V6: &str = "2001:db8:ffff::/64";
const HOST_V4: &str = "192.0.2.200/32";
const HOST_V6: &str = "2001:db8:ffff::200/128";
/// Per family; the seed holds one prefix of each.
const LIMIT: u32 = 2;
const RESTART_SECS: u16 = 300;

/// Both ways a max-prefix Cease holds a peer down.
const RESTARTS: [Option<u16>; 2] = [None, Some(RESTART_SECS)];

fn max_prefix_cease() -> NotificationError {
    NotificationError::Cease(CeaseError::MaximumNumberOfPrefixesReached)
}

/// A, B and C established; A limited to [`LIMIT`] prefixes per family, with a
/// blackhole agreement and one route of each family already advertised to B.
fn limited(restart: Option<u16>) -> (DaemonState, Receivers, Arc<RecordingFib>) {
    let (mut state, mut receivers, fib) = established_gr();
    state.peer_max_prefixes_v4.insert(a(), LIMIT);
    state.peer_max_prefixes_v6.insert(a(), LIMIT);
    if let Some(secs) = restart {
        state.peer_max_prefixes_restart.insert(a(), secs);
    }
    let scope = BlackholeScope::new(["192.0.2.0/24", "2001:db8:ffff::/48"]).unwrap();
    state.set_blackhole_scope(a(), Some(&scope));
    assert!(
        state
            .on_route_update(a(), v4_update(SEED_V4, &[]))
            .is_none()
    );
    assert!(
        state
            .on_route_update(a(), v6_update(SEED_V6, &[]))
            .is_none()
    );
    drain(&mut state, &mut receivers);
    (state, receivers, fib)
}

#[derive(Clone, Copy, Debug)]
enum Family {
    V4,
    V6,
}

/// An UPDATE that takes A over its limit for `family`.
fn over_limit(family: Family) -> UpdateMessage {
    match family {
        Family::V4 => {
            let mut msg = v4_update("198.51.100.0/24", &[]);
            msg.announced.push(p4("203.0.113.0/24"));
            msg
        }
        Family::V6 => {
            let mut msg = v6_update("2001:db8:1::/48", &[]);
            for attr in &mut msg.attributes {
                if let PathAttribute::MpReachNlri(reach) = attr {
                    reach
                        .prefixes
                        .push(pathvector_session::message::Prefix::V6(p6(
                            "2001:db8:2::/48",
                        )));
                }
            }
            msg
        }
    }
}

/// Everything A could queue behind the UPDATE that ends its session. The
/// withdrawals come first, for the resets that leave A's routes in place until
/// `Terminated`.
fn late_updates() -> Vec<(&'static str, UpdateMessage)> {
    let bh = [Community::BLACKHOLE];
    vec![
        ("IPv4 withdrawal", v4_withdraw(SEED_V4)),
        ("IPv6 withdrawal", v6_withdraw(SEED_V6)),
        ("IPv4 announcement", v4_update("10.9.0.0/16", &[])),
        ("IPv6 announcement", v6_update("2001:db8:9::/48", &[])),
        ("IPv4 blackhole", v4_update(HOST_V4, &bh)),
        ("IPv6 blackhole", v6_update(HOST_V6, &bh)),
        ("IPv4 End-of-RIB", eor_v4()),
        ("IPv6 End-of-RIB", eor_v6()),
    ]
}

/// Every table and timer an UPDATE from A could reach.
fn tables(state: &DaemonState, fib: &RecordingFib) -> Vec<String> {
    fn sorted<T: std::fmt::Debug>(items: impl Iterator<Item = T>) -> Vec<String> {
        let mut items: Vec<String> = items.map(|i| format!("{i:?}")).collect();
        items.sort();
        items
    }
    let mut out = vec![
        format!(
            "adj-rib-in v4 {:?}",
            sorted(state.adj_ribs_in[&a()].routes().map(|(n, _)| n))
        ),
        format!(
            "adj-rib-in v6 {:?}",
            sorted(state.adj_ribs_in_v6[&a()].routes().map(|(n, _)| n))
        ),
        format!(
            "loc-rib v4 {:?}",
            sorted(state.rib.loc_rib.best_routes().map(|(n, _)| n))
        ),
        format!(
            "loc-rib v6 {:?}",
            sorted(state.rib.loc_rib_v6.best_routes().map(|(n, _)| n))
        ),
        format!("fib v4 {:?}", fib.v4.lock().unwrap().len()),
        format!("fib v6 {:?}", fib.v6.lock().unwrap().len()),
        format!("blackholes {:?} {:?}", bh4(fib), bh6(fib)),
        format!("eor v4 {}", state.rib.eor_received.contains(&a())),
        format!("eor v6 {}", state.rib.eor_received_v6.contains(&a())),
        format!("restart deadline {:?}", state.max_prefix_idle.get(&a())),
        format!("latched {}", state.max_prefix_latched.contains(&a())),
    ];
    for peer in [b(), IpAddr::V4(super::last_feasible_tests::PEER_C)] {
        out.push(format!(
            "adj-rib-out {peer} v4 {:?} v6 {:?}",
            sorted(state.adj_ribs_out[&peer].routes().map(|(n, _)| n)),
            sorted(state.adj_ribs_out_v6[&peer].routes().map(|(n, _)| n)),
        ));
    }
    out
}

/// RFC 4271 §6.7 / §8.2.2: after the Cease is decided, no later UPDATE from the
/// connection changes any table, draws a second NOTIFICATION or moves the
/// restart deadline — whether the peer is latched down or on a timer, and
/// whichever family tripped the limit.
#[test]
fn updates_queued_behind_the_cease_change_nothing() {
    for restart in RESTARTS {
        for family in [Family::V4, Family::V6] {
            let context = format!("restart {restart:?}, {family:?} over limit");
            let (mut state, mut receivers, fib) = limited(restart);
            let cease = state
                .on_route_update(a(), over_limit(family))
                .expect("precondition: the limit is exceeded");
            assert_eq!(cease.error, max_prefix_cease(), "{context}");
            drain(&mut state, &mut receivers);
            let before = tables(&state, &fib);

            for (what, msg) in late_updates() {
                let notification = state.on_route_update(a(), msg);
                assert!(
                    notification.is_none(),
                    "{context}: {what} drew a second NOTIFICATION {notification:?}"
                );
                assert_eq!(tables(&state, &fib), before, "{context}: after {what}");
                let sent = sent_to(&mut state, &mut receivers, PEER_B);
                assert!(sent.is_empty(), "{context}: {what} reached B: {sent:?}");
            }
        }
    }
}

/// A second over-limit UPDATE must not push the restart deadline out.
#[test]
fn a_second_over_limit_update_keeps_the_deadline_and_sends_no_cease() {
    let (mut state, _receivers, _fib) = limited(Some(RESTART_SECS));
    assert!(state.on_route_update(a(), over_limit(Family::V4)).is_some());
    let deadline = state.max_prefix_idle[&a()];
    std::thread::sleep(std::time::Duration::from_millis(5));

    assert!(state.on_route_update(a(), over_limit(Family::V6)).is_none());
    assert_eq!(state.max_prefix_idle[&a()], deadline);
}

/// The refusal belongs to the session that drew the Cease, not to the peer:
/// after its `Terminated`, a new session is served and limited as usual.
#[test]
fn a_new_session_is_unaffected() {
    let (mut state, mut receivers, _fib) = limited(Some(RESTART_SECS));
    assert!(state.on_route_update(a(), over_limit(Family::V4)).is_some());
    state.on_route_update(a(), v4_withdraw(SEED_V4));
    state.on_terminated(a(), TerminationReason::OperatorStop, false);
    // What the idle-hold timer does on expiry.
    state.max_prefix_idle.remove(&a());
    assert_eq!(state.rib.loc_rib.len() + state.rib.loc_rib_v6.len(), 0);

    reestablish_a(&mut state);
    drain(&mut state, &mut receivers);
    assert!(
        state
            .on_route_update(a(), v4_update(SEED_V4, &[]))
            .is_none()
    );
    assert!(state.rib.loc_rib.best(&p4(SEED_V4)).is_some());
    // B was sent this prefix moments ago (RFC 4271 §9.2.1.1).
    expire_mrai(&mut state);
    assert!(
        sent_to(&mut state, &mut receivers, PEER_B)
            .iter()
            .any(|m| m.announced.contains(&p4(SEED_V4))),
        "the new session's route must reach B"
    );
    assert!(
        state.on_route_update(a(), over_limit(Family::V4)).is_some(),
        "the new session is limited like any other"
    );
}

/// RFC 4271 §8.2.2 Event 28: an UPDATE error also ends the connection
/// (RFC 7606 §5.2 "Missing NLRI" keeps this one a session reset), so what is
/// queued behind it is refused the same way.
#[test]
fn updates_queued_behind_an_update_error_reset_change_nothing() {
    let (mut state, mut receivers, fib) = limited(None);
    let reset = UpdateMessage {
        withdrawn: vec![],
        attributes: vec![PathAttribute::AsPath(AsPath::from_sequence(vec![
            Asn::new(AS_A),
        ]))],
        announced: vec![],
    };
    assert!(
        state.on_route_update(a(), reset.clone()).is_some(),
        "precondition: this UPDATE resets the session"
    );
    drain(&mut state, &mut receivers);
    let before = tables(&state, &fib);

    for (what, msg) in late_updates() {
        assert!(state.on_route_update(a(), msg).is_none(), "{what}");
        assert_eq!(tables(&state, &fib), before, "after {what}");
    }
    assert!(
        state.on_route_update(a(), reset).is_none(),
        "no second NOTIFICATION"
    );
}

/// Fills A's outbound channel and returns a route from B that A therefore
/// cannot be sent, with the receiver to keep the channel open.
fn overflow_a(state: &mut DaemonState) -> (UpdateMessage, mpsc::Receiver<UpdateMessage>) {
    let (full_tx, full_rx) = mpsc::channel(1);
    full_tx.try_send(eor_v4()).unwrap();
    state.update_senders.insert(a(), full_tx);

    let mut from_b = v4_update("10.8.0.0/16", &[]);
    for attr in &mut from_b.attributes {
        if let PathAttribute::AsPath(path) = attr {
            *path = AsPath::from_sequence(vec![Asn::new(AS_B)]);
        }
    }
    (from_b, full_rx)
}

/// RFC 4271 §8.2.2 AutomaticStop: a peer whose outbound channel overflowed is
/// reset with Cease/Out of Resources, so once that reset is issued its queued
/// UPDATEs are refused too.
#[test]
fn updates_queued_behind_a_stalled_peers_reset_change_nothing() {
    let (mut state, mut receivers, fib) = limited(None);
    let (from_b, _full) = overflow_a(&mut state);
    assert!(state.on_route_update(b(), from_b).is_none());
    state.flush_pending();
    // What the event loop does before it sends the reset.
    assert_eq!(state.take_stalled_peers(), vec![a()]);
    drain(&mut state, &mut receivers);
    let before = tables(&state, &fib);

    for (what, msg) in late_updates() {
        assert!(state.on_route_update(a(), msg).is_none(), "{what}");
        assert_eq!(tables(&state, &fib), before, "after {what}");
    }
    assert!(state.take_stalled_peers().is_empty(), "no second reset");
}

/// RFC 4271 §8.2.2 ManualStop: a peer being removed is sent its stop at once;
/// what its session had already forwarded is refused.
#[test]
fn updates_from_a_peer_being_removed_change_nothing() {
    let (mut state, mut receivers, fib) = limited(None);
    // What `RemovePeer` records before it sends the stop.
    state.pending_removal.insert(a());
    drain(&mut state, &mut receivers);
    let before = tables(&state, &fib);

    for (what, msg) in late_updates() {
        assert!(state.on_route_update(a(), msg).is_none(), "{what}");
        assert_eq!(tables(&state, &fib), before, "after {what}");
    }
}

// ── Through `run_event_loop` ──────────────────────────────────────────────

type Commands = mpsc::Receiver<SessionCommand>;
type StopMap = Arc<Mutex<HashMap<IpAddr, mpsc::Sender<SessionCommand>>>>;

struct Loop {
    state: Arc<RwLock<DaemonState>>,
    stop_senders: StopMap,
    a_commands: Commands,
}

impl Loop {
    fn new(state: DaemonState) -> Self {
        let (a_tx, a_commands) = mpsc::channel(256);
        let stop_senders = Arc::new(Mutex::new(HashMap::from([(a(), a_tx)])));
        Self {
            state: Arc::new(RwLock::new(state)),
            stop_senders,
            a_commands,
        }
    }

    /// Runs the loop over `events`, all queued before it starts: the first is
    /// handled on its own arm and the rest are eligible for the drain loop.
    async fn run(&self, events: Vec<(IpAddr, SessionEvent)>) {
        if events.is_empty() {
            return;
        }
        let (event_tx, event_rx) = mpsc::channel(events.len());
        for event in events {
            event_tx.send(event).await.unwrap();
        }
        drop(event_tx);
        run_event_loop(
            event_rx,
            Arc::clone(&self.state),
            Arc::clone(&self.stop_senders),
            None,
        )
        .await;
    }

    /// The NOTIFICATIONs A's session has been told to send since the last call.
    fn a_notifications(&mut self) -> Vec<NotificationMessage> {
        std::iter::from_fn(|| self.a_commands.try_recv().ok())
            .filter_map(|c| match c {
                SessionCommand::Notification(n) | SessionCommand::AutomaticStop(n) => Some(n),
                _ => None,
            })
            .collect()
    }
}

fn from_a(msg: UpdateMessage) -> (IpAddr, SessionEvent) {
    (a(), SessionEvent::RouteUpdate(msg))
}

/// An event of B's that changes nothing, to start or interrupt a batch.
fn from_b() -> (IpAddr, SessionEvent) {
    (b(), SessionEvent::RouteUpdate(eor_v4()))
}

/// The three places `run_event_loop` can meet a late UPDATE.
#[derive(Clone, Copy, Debug)]
enum Path {
    /// The late UPDATE starts a batch of its own.
    FirstEvent,
    /// It is coalesced behind another peer's event.
    DrainLoop,
    /// The Cease itself is decided in the drain loop, which leaves early with
    /// the late UPDATEs still queued.
    CeaseInDrainLoop,
}

#[tokio::test]
async fn event_loop_refuses_updates_queued_behind_the_cease() {
    for restart in RESTARTS {
        for path in [Path::FirstEvent, Path::DrainLoop, Path::CeaseInDrainLoop] {
            for (what, late) in late_updates() {
                let context = format!("restart {restart:?}, {path:?}, {what}");
                let (state, _receivers, fib) = limited(restart);
                let mut daemon = Loop::new(state);
                let cease = from_a(over_limit(Family::V4));
                let (setup, rest) = match path {
                    Path::FirstEvent => (vec![cease], vec![from_a(late)]),
                    Path::DrainLoop => (vec![cease], vec![from_b(), from_a(late)]),
                    Path::CeaseInDrainLoop => (vec![], vec![from_b(), cease, from_a(late)]),
                };
                daemon.run(setup).await;
                let before = match path {
                    // The same state, from a twin that saw only the Cease.
                    Path::CeaseInDrainLoop => {
                        let (state, _receivers, twin_fib) = limited(restart);
                        let twin = Loop::new(state);
                        twin.run(vec![from_a(over_limit(Family::V4))]).await;
                        let mut tables = tables(&*twin.state.read().await, &twin_fib);
                        // Two daemons arm their deadlines at different times.
                        tables.retain(|line| !line.starts_with("restart deadline"));
                        tables
                    }
                    _ => tables(&*daemon.state.read().await, &fib),
                };

                daemon.run(rest).await;

                let mut after = tables(&*daemon.state.read().await, &fib);
                if matches!(path, Path::CeaseInDrainLoop) {
                    after.retain(|line| !line.starts_with("restart deadline"));
                }
                assert_eq!(after, before, "{context}");
                let notifications = daemon.a_notifications();
                assert_eq!(
                    notifications.iter().map(|n| &n.error).collect::<Vec<_>>(),
                    vec![&max_prefix_cease()],
                    "{context}"
                );
            }
        }
    }
}

#[tokio::test]
async fn event_loop_refuses_updates_queued_behind_a_stalled_peers_reset() {
    let (mut state, _receivers, fib) = limited(None);
    let (overflow, _full) = overflow_a(&mut state);
    let mut daemon = Loop::new(state);
    daemon
        .run(vec![(b(), SessionEvent::RouteUpdate(overflow))])
        .await;
    let before = tables(&*daemon.state.read().await, &fib);

    for (what, msg) in late_updates() {
        daemon.run(vec![from_a(msg)]).await;
        assert_eq!(tables(&*daemon.state.read().await, &fib), before, "{what}");
    }
    assert_eq!(
        daemon
            .a_notifications()
            .iter()
            .map(|n| &n.error)
            .collect::<Vec<_>>(),
        vec![&NotificationError::Cease(CeaseError::OutOfResources)],
        "one reset"
    );
}

// ── Interleavings ─────────────────────────────────────────────────────────

/// One step of a generated run. `Announce`/`Withdraw`/`Terminate` apply while
/// A has a session and `Establish` while it has none; others are skipped, so
/// every generated sequence is one a session could emit.
#[derive(Clone, Debug)]
enum Step {
    Announce(Vec<u8>),
    Withdraw(Vec<u8>),
    Terminate,
    Establish,
    /// B's event, shifting where A's events fall in a batch.
    Noise,
    /// The restart timer expires (timed peers only).
    Expire,
    /// Run what is queued as one or more batches.
    Run,
}

fn step() -> impl Strategy<Value = Step> {
    let prefixes = || prop::collection::vec(0u8..5, 1..=3);
    prop_oneof![
        4 => prefixes().prop_map(Step::Announce),
        2 => prefixes().prop_map(Step::Withdraw),
        2 => Just(Step::Terminate),
        2 => Just(Step::Establish),
        2 => Just(Step::Noise),
        1 => Just(Step::Expire),
        3 => Just(Step::Run),
    ]
}

fn prefix(i: u8) -> String {
    format!("10.{i}.0.0/16")
}

/// What RFC 4271 §6.7 / §8.2.2 require, independently of the daemon's tables.
#[derive(Default)]
struct Model {
    /// The daemon has a session for A that it has not decided to end.
    open: bool,
    /// A is held down by a max-prefix Cease.
    held: bool,
    received: BTreeSet<String>,
    /// What other peers and the FIB were last told. The UPDATE that exceeds
    /// the limit is not propagated.
    exported: BTreeSet<String>,
    ceases: usize,
}

/// A configured with limit [`LIMIT`], B an internal peer (so that MRAI holds
/// nothing back), neither yet established for A.
fn interleaving_daemon(restart: Option<u16>) -> (Loop, Arc<RecordingFib>, Receivers) {
    let (mut state, receivers) = make_state(LOCAL_AS, &[(a(), AS_A), (b(), LOCAL_AS)]);
    let fib = with_recording_fib(&mut state);
    state.peer_max_prefixes_v4.insert(a(), LIMIT);
    if let Some(secs) = restart {
        state.peer_max_prefixes_restart.insert(a(), secs);
    }
    state.on_established(
        b(),
        PEER_B,
        PeerType::Internal,
        LOCAL_AS,
        90,
        &[Capability::MultiProtocol(AfiSafi::IPV4_UNICAST)],
        None,
    );
    (Loop::new(state), fib, receivers)
}

fn a_established() -> (IpAddr, SessionEvent) {
    (
        a(),
        SessionEvent::Established(SessionInfo {
            peer_as: AS_A,
            peer_bgp_id: PEER_A,
            hold_time: 90,
            peer_capabilities: vec![Capability::FourByteAsn(AS_A)],
            peer_type: PeerType::External,
            local_addr: None,
        }),
    )
}

/// The prefixes the FIB holds after the recorded changes.
fn fib_v4(fib: &RecordingFib) -> BTreeSet<String> {
    let mut installed = BTreeSet::new();
    for change in fib.v4.lock().unwrap().iter() {
        match change {
            BestPathChange::Announced(n, _) => {
                installed.insert(n.to_string());
            }
            BestPathChange::Withdrawn(n) => {
                installed.remove(&n.to_string());
            }
            BestPathChange::Unchanged => {}
        }
    }
    installed
}

async fn check_interleaving(restart: Option<u16>, steps: Vec<Step>) -> Result<(), TestCaseError> {
    let (mut daemon, fib, mut receivers) = interleaving_daemon(restart);
    let mut model = Model::default();
    let mut queued = Vec::new();
    let mut session_up = false;
    let mut notifications = Vec::new();
    // The deadline of the latest Cease, once seen.
    let mut armed: Option<(usize, Instant)> = None;

    for step in steps.into_iter().chain([Step::Run]) {
        match step {
            Step::Announce(ids) if session_up => {
                let mut msg = v4_update(&prefix(ids[0]), &[]);
                msg.announced = ids.iter().map(|&i| p4(&prefix(i))).collect();
                queued.push(from_a(msg));
                if model.open {
                    model.received.extend(ids.into_iter().map(prefix));
                    if model.received.len() > LIMIT as usize {
                        // RFC 4271 §8.2.2: the connection's routes are deleted
                        // with the Cease.
                        model.received.clear();
                        model.exported.clear();
                        model.open = false;
                        model.held = true;
                        model.ceases += 1;
                    } else {
                        model.exported = model.received.clone();
                    }
                }
            }
            Step::Withdraw(ids) if session_up => {
                let mut msg = v4_withdraw(&prefix(ids[0]));
                msg.withdrawn = ids.iter().map(|&i| p4(&prefix(i))).collect();
                queued.push(from_a(msg));
                if model.open {
                    for i in ids {
                        model.received.remove(&prefix(i));
                    }
                    model.exported = model.received.clone();
                }
            }
            Step::Terminate if session_up => {
                session_up = false;
                queued.push((
                    a(),
                    SessionEvent::Terminated(TerminationReason::OperatorStop),
                ));
                model.open = false;
                model.received.clear();
                model.exported.clear();
            }
            Step::Establish if !session_up => {
                session_up = true;
                queued.push(a_established());
                model.open = !model.held;
            }
            Step::Noise => queued.push(from_b()),
            Step::Expire | Step::Run => {
                daemon.run(std::mem::take(&mut queued)).await;
                notifications.extend(daemon.a_notifications());
                for rx in receivers.values_mut() {
                    while rx.try_recv().is_ok() {}
                }

                let mut state = daemon.state.write().await;
                let received: BTreeSet<String> = state.adj_ribs_in[&a()]
                    .routes()
                    .map(|(n, _)| n.to_string())
                    .collect();
                let loc_rib: BTreeSet<String> = state
                    .rib
                    .loc_rib
                    .best_routes()
                    .map(|(n, _)| n.to_string())
                    .collect();
                let adj_out: BTreeSet<String> = state.adj_ribs_out[&b()]
                    .routes()
                    .map(|(n, _)| n.to_string())
                    .collect();
                prop_assert_eq!(&received, &model.received, "Adj-RIB-In");
                prop_assert_eq!(&loc_rib, &model.received, "Loc-RIB");
                prop_assert_eq!(&adj_out, &model.exported, "B's Adj-RIB-Out");
                prop_assert_eq!(fib_v4(&fib), model.exported.clone(), "FIB");
                let ceases = notifications
                    .iter()
                    .filter(|n| n.error == max_prefix_cease())
                    .count();
                prop_assert_eq!(ceases, model.ceases, "one Cease per exceeded session");
                if let Some(&deadline) = state.max_prefix_idle.get(&a()) {
                    if let Some((at, previous)) = armed
                        && at == model.ceases
                    {
                        prop_assert_eq!(deadline, previous, "restart deadline moved");
                    }
                    armed = Some((model.ceases, deadline));
                }

                if matches!(step, Step::Expire) && restart.is_some() {
                    state.max_prefix_idle.remove(&a());
                    model.held = false;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

proptest! {
    /// Any interleaving of A's UPDATEs, the Cease they draw, `Terminated` and
    /// `Established`, however the loop batches them.
    #[test]
    fn prop_nothing_changes_after_the_cease(
        timed in any::<bool>(),
        steps in prop::collection::vec(step(), 1..40),
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let steps = std::iter::once(Step::Establish).chain(steps).collect();
        runtime.block_on(check_interleaving(timed.then_some(RESTART_SECS), steps))?;
    }
}
