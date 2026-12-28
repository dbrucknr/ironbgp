// daemon/gr_stale_timer_tests.rs — issue #216: the RFC 8538 stale timer.
//
// RFC 8538 §4.1 replaces RFC 4724 §4.2's last sentence with: "To put an upper
// bound on the amount of time a router retains the stale routes, an
// implementation MUST support a (configurable) timer, called the "stale timer",
// that imposes this upper bound. A suggested default value for the stale timer
// is 180 seconds. An implementation MAY provide the option to disable the timer
// (i.e., to provide an infinite retention time) but MUST NOT do so by
// default."
//
// RFC 8538 §9: "To mitigate the consequent risk that an attacker could use
// repeated session resets to prevent stale routes from ever being deleted, we
// make the stale timer mandatory".
//
// So the bound is on how long a route stays stale: it starts when the route
// becomes stale, and neither re-establishment nor a further session loss may
// start it again for a route that is still stale. RFC 4724 §4.2: "The
// Receiving Speaker MUST replace the stale routes by the routing updates
// received from the peer", so a re-announced route is no longer stale and the
// bound no longer applies to it.
//
// Most tests hand `on_stale_timer` a time. A time taken *before* the loss plus
// less than the limit must remove nothing; a time taken *after* the loss plus
// the limit must remove everything that loss made stale.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ironbgp_rib::{BestPathChange, PeerId, Staleness};
use ironbgp_session::fsm::SessionInfo;
use ironbgp_session::message::{
    Capability, CeaseError, GracefulRestartFamily, MpReachNlri, NotificationError,
    NotificationMessage, PathAttribute, Prefix, UpdateMessage,
};
use ironbgp_session::transport::{SessionEvent, TerminationReason};
use ironbgp_types::{AfiSafi, AsPath, Asn, Community, NextHop, Origin, PeerType};
use tokio::sync::{RwLock, mpsc};
use tokio::time::Instant;

use super::issue_81_82_tests::support::{
    a, announces4, announces6, b, bh4, bh6, drop_a, eor_v4, eor_v6, established_gr, p4, p6,
    v4_update, v4_withdraw, v6_update,
};
use super::last_feasible_tests::{
    AS_A, AS_B, PEER_A, PEER_B, PEER_C, RESOLVABLE_V4, RESOLVABLE_V6, Receivers, drain, sent_to,
};
use super::{DaemonState, run_event_loop};
use crate::blackhole::BlackholeScope;
use crate::config::StaleRouteTime;
use crate::daemon::tests::RecordingFib;

const ROUTE_V4: &str = "10.0.0.0/8";
const ROUTE_V6: &str = "2001:db8:1::/48";
const OTHER_V4: &str = "172.16.0.0/12";
const HOLE_V4: &str = "192.0.2.77/32";
const HOLE_V6: &str = "2001:db8:ffff::77/128";

/// RFC 8538 §4.1's suggested default.
const DEFAULT: Duration = Duration::from_secs(180);

/// Longer than the clock's resolution, so that two losses have distinct times.
const BETWEEN_LOSSES: Duration = Duration::from_millis(20);

/// Peer A's capabilities: both families, forwarding preserved, with the given
/// Restart Flags and Restart Time.
fn a_capabilities(restart_flags: u8, restart_time: u16) -> Vec<Capability> {
    vec![
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
        Capability::GracefulRestart {
            restart_flags,
            restart_time,
            families: [AfiSafi::IPV4_UNICAST, AfiSafi::IPV6_UNICAST]
                .into_iter()
                .map(|afi_safi| GracefulRestartFamily {
                    afi_safi,
                    forwarding_preserved: true,
                })
                .collect(),
        },
    ]
}

/// A, B and C established; A has a unicast route and an authorized BLACKHOLE
/// request in each family, plus a second IPv4 route.
fn announced() -> (DaemonState, Receivers, Arc<RecordingFib>) {
    announce(established_gr())
}

/// As [`announced`], with the RFC 8538 "N" bit set by both speakers, so that a
/// further loss deletes nothing (§4.1: previously stale routes are deleted only
/// without it).
fn announced_n_bit() -> (DaemonState, Receivers, Arc<RecordingFib>) {
    let (mut state, receivers, fib) = established_gr();
    state.config_capabilities.push(Capability::GracefulRestart {
        restart_flags: 0x04,
        restart_time: 120,
        families: vec![],
    });
    reestablish(&mut state, 0x04);
    announce((state, receivers, fib))
}

fn announce(
    (mut state, mut receivers, fib): (DaemonState, Receivers, Arc<RecordingFib>),
) -> (DaemonState, Receivers, Arc<RecordingFib>) {
    let scope = BlackholeScope::new(["192.0.2.0/24", "2001:db8:ffff::/48"]).unwrap();
    state.set_blackhole_scope(a(), Some(&scope));
    state.on_route_update(a(), v4_update(ROUTE_V4, &[]));
    state.on_route_update(a(), v4_update(OTHER_V4, &[]));
    state.on_route_update(a(), v6_update(ROUTE_V6, &[]));
    state.on_route_update(a(), v4_update(HOLE_V4, &[Community::BLACKHOLE]));
    state.on_route_update(a(), v6_update(HOLE_V6, &[Community::BLACKHOLE]));
    drain(&mut state, &mut receivers);
    (state, receivers, fib)
}

fn reestablish(state: &mut DaemonState, restart_flags: u8) {
    state.on_established(
        a(),
        PEER_A,
        PeerType::External,
        AS_A,
        90,
        &a_capabilities(restart_flags, 120),
        None,
    );
}

fn holds_v4(state: &DaemonState, prefix: &str) -> bool {
    state.adj_ribs_in[&a()].get(&p4(prefix)).is_some()
}

fn holds_v6(state: &DaemonState, prefix: &str) -> bool {
    state.adj_ribs_in_v6[&a()].get(&p6(prefix)).is_some()
}

fn assert_all_held(state: &DaemonState, ctx: &str) {
    for prefix in [ROUTE_V4, OTHER_V4, HOLE_V4] {
        assert!(holds_v4(state, prefix), "{ctx}: {prefix}");
    }
    for prefix in [ROUTE_V6, HOLE_V6] {
        assert!(holds_v6(state, prefix), "{ctx}: {prefix}");
    }
}

/// Every route of A is gone: tables, FIB and null routes.
fn assert_all_removed(state: &DaemonState, fib: &RecordingFib, ctx: &str) {
    for prefix in [ROUTE_V4, OTHER_V4, HOLE_V4] {
        assert!(!holds_v4(state, prefix), "{ctx}: {prefix}");
    }
    for prefix in [ROUTE_V6, HOLE_V6] {
        assert!(!holds_v6(state, prefix), "{ctx}: {prefix}");
    }
    assert!(state.rib.loc_rib.best(&p4(ROUTE_V4)).is_none(), "{ctx}");
    assert!(state.rib.loc_rib_v6.best(&p6(ROUTE_V6)).is_none(), "{ctx}");
    assert!(
        fib.v4
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c, BestPathChange::Withdrawn(n) if *n == p4(ROUTE_V4))),
        "{ctx}: v4 FIB"
    );
    assert!(
        fib.v6
            .lock()
            .unwrap()
            .iter()
            .any(|c| matches!(c, BestPathChange::Withdrawn(n) if *n == p6(ROUTE_V6))),
        "{ctx}: v6 FIB"
    );
    assert_eq!(bh4(fib).last(), Some(&(p4(HOLE_V4), false)), "{ctx}");
    assert_eq!(bh6(fib).last(), Some(&(p6(HOLE_V6), false)), "{ctx}");
}

fn withdraws_v4(msgs: &[UpdateMessage], prefix: &str) -> bool {
    msgs.iter().any(|m| m.withdrawn.contains(&p4(prefix)))
}

fn withdraws_v6(msgs: &[UpdateMessage], prefix: &str) -> bool {
    let prefix = Prefix::V6(p6(prefix));
    msgs.iter()
        .flat_map(|m| &m.attributes)
        .any(|a| matches!(a, PathAttribute::MpUnreachNlri(u) if u.prefixes.contains(&prefix)))
}

/// Loses A's session and returns times taken just before and just after.
fn lose(state: &mut DaemonState) -> (Instant, Instant) {
    let before = Instant::now();
    drop_a(state);
    (before, Instant::now())
}

/// The peer never comes back, and its Restart Time is longer than the stale
/// timer: the stale timer is the upper bound. Not a second before 180 s.
#[test]
fn a_stale_route_is_removed_after_180_seconds_by_default() {
    let (mut state, mut receivers, fib) = announced();
    let (before, after) = lose(&mut state);
    sent_to(&mut state, &mut receivers, PEER_B);

    state.on_stale_timer(before + DEFAULT - Duration::from_secs(1));
    assert_all_held(&state, "before the limit");

    state.on_stale_timer(after + DEFAULT);
    assert_all_removed(&state, &fib, "at the limit");
    let to_b = sent_to(&mut state, &mut receivers, PEER_B);
    assert!(withdraws_v4(&to_b, ROUTE_V4), "{to_b:?}");
    assert!(withdraws_v6(&to_b, ROUTE_V6), "{to_b:?}");
}

/// Issue #216: the session comes back, and End-of-RIB never arrives. The time
/// still runs from the loss, not from re-establishment.
#[test]
fn reestablishment_without_end_of_rib_does_not_restart_the_time() {
    let (mut state, mut receivers, fib) = announced();
    let (_, after) = lose(&mut state);
    std::thread::sleep(BETWEEN_LOSSES);
    reestablish(&mut state, 0);
    drain(&mut state, &mut receivers);
    assert_all_held(&state, "retained at re-establishment");

    state.on_stale_timer(after + DEFAULT);
    assert_all_removed(&state, &fib, "no End-of-RIB");
    assert!(
        state
            .gr
            .stale_nlri
            .get(&a())
            .is_none_or(std::collections::HashSet::is_empty)
    );
    assert_eq!(state.rib.prefixes_received.get(&a()), Some(&0));
    let to_b = sent_to(&mut state, &mut receivers, PEER_B);
    assert!(withdraws_v4(&to_b, ROUTE_V4), "{to_b:?}");

    // The End-of-RIB arriving late finds nothing left to do.
    state.on_route_update(a(), eor_v4());
    state.on_route_update(a(), eor_v6());
    assert!(sent_to(&mut state, &mut receivers, PEER_B).is_empty());
}

/// RFC 4724 §4.2: a route the peer re-announced is no longer stale, so only the
/// others are removed.
#[test]
fn a_reannounced_route_is_not_removed() {
    let (mut state, _receivers, _fib) = announced();
    let (_, after) = lose(&mut state);
    reestablish(&mut state, 0);
    state.on_route_update(a(), v4_update(ROUTE_V4, &[]));

    state.on_stale_timer(after + DEFAULT);
    assert!(holds_v4(&state, ROUTE_V4), "refreshed");
    assert_eq!(
        state.adj_ribs_in[&a()]
            .get(&p4(ROUTE_V4))
            .map(ironbgp_rib::RouteRef::staleness),
        Some(Staleness::Fresh)
    );
    assert!(state.rib.loc_rib.best(&p4(ROUTE_V4)).is_some());
    assert!(!holds_v4(&state, OTHER_V4), "never refreshed");
    assert!(!holds_v6(&state, ROUTE_V6), "never refreshed");
}

/// RFC 8538 §9: repeated resets must not keep stale routes forever. With the
/// "N" bit nothing is deleted on the second loss, so only the timer bounds them.
#[test]
fn repeated_restarts_with_the_n_bit_do_not_restart_the_time() {
    let (mut state, mut receivers, fib) = announced_n_bit();
    let (_, after_first) = lose(&mut state);

    for _ in 0..3 {
        std::thread::sleep(BETWEEN_LOSSES);
        reestablish(&mut state, 0x04);
        drop_a(&mut state);
        assert_all_held(&state, "retained across a restart");
    }
    drain(&mut state, &mut receivers);

    state.on_stale_timer(after_first + DEFAULT);
    assert_all_removed(&state, &fib, "180 s after the first loss");
}

/// A route re-announced between two losses became stale at the second, and gets
/// the full time from there; one not re-announced keeps the first loss's.
#[test]
fn each_route_is_timed_from_the_loss_that_made_it_stale() {
    let (mut state, _receivers, _fib) = announced_n_bit();
    let (_, after_first) = lose(&mut state);

    std::thread::sleep(BETWEEN_LOSSES);
    reestablish(&mut state, 0x04);
    state.on_route_update(a(), v4_update(ROUTE_V4, &[]));
    let (before_second, after_second) = lose(&mut state);

    state.on_stale_timer(after_first + DEFAULT);
    assert!(after_first + DEFAULT < before_second + DEFAULT);
    assert!(holds_v4(&state, ROUTE_V4), "stale since the second loss");
    assert!(!holds_v4(&state, OTHER_V4), "stale since the first");
    assert!(!holds_v6(&state, ROUTE_V6), "stale since the first");

    state.on_stale_timer(after_second + DEFAULT);
    assert!(!holds_v4(&state, ROUTE_V4), "the second loss's time is up");
}

/// Everything re-announced and then lost again: nothing was left over from the
/// first loss, so the time starts at the second.
#[test]
fn a_fully_refreshed_table_is_timed_from_the_next_loss() {
    let (mut state, _receivers, _fib) = announced();
    let (_, after_first) = lose(&mut state);
    std::thread::sleep(BETWEEN_LOSSES);
    reestablish(&mut state, 0);
    state.on_route_update(a(), v4_update(ROUTE_V4, &[]));
    state.on_route_update(a(), eor_v4());
    state.on_route_update(a(), eor_v6());

    let (before_second, _) = lose(&mut state);
    state.on_stale_timer(after_first + DEFAULT);
    assert!(holds_v4(&state, ROUTE_V4));
    assert!(state.gr.next_stale_deadline() >= Some(before_second + DEFAULT));
}

/// `stale_route_time = 0`: RFC 8538 §4.1's "option to disable the timer". The
/// other bounds still apply.
#[test]
fn a_disabled_timer_removes_nothing() {
    let (mut state, mut receivers, _fib) = announced();
    state.set_stale_route_time(a(), StaleRouteTime::from(0));
    let (_, after) = lose(&mut state);
    drain(&mut state, &mut receivers);

    assert_eq!(state.gr.next_stale_deadline(), None);
    state.on_stale_timer(after + Duration::from_secs(1_000_000));
    assert_all_held(&state, "disabled");

    // RFC 4724 §4.2: End-of-RIB still removes what was not re-announced.
    reestablish(&mut state, 0);
    state.on_route_update(a(), eor_v4());
    assert!(!holds_v4(&state, ROUTE_V4));
}

/// The configured time is the one used, and it is per peer.
#[test]
fn the_configured_time_applies() {
    let (mut state, _receivers, _fib) = announced();
    state.set_stale_route_time(a(), StaleRouteTime::from(30));
    state.set_stale_route_time(b(), StaleRouteTime::from(900));
    let (before, after) = lose(&mut state);

    state.on_stale_timer(before + Duration::from_secs(29));
    assert_all_held(&state, "before 30 s");
    state.on_stale_timer(after + Duration::from_secs(30));
    assert!(!holds_v4(&state, ROUTE_V4), "at 30 s");
}

/// A peer added at runtime, which is also how a sidecar entry is loaded, gets
/// its configured time; removing it forgets it.
#[test]
fn add_peer_applies_the_configured_time() {
    let (mut state, _) = crate::daemon::tests::make_state(65000, &[]);
    let (updates, _rx) = mpsc::channel(1);
    let toml = "address = \"10.9.9.9\"\nremote_as = 65009\nstale_route_time = 30";
    let peer: crate::config::PeerConfig = toml::from_str(toml).unwrap();

    assert!(state.add_peer(&peer, updates));
    assert_eq!(
        state.stale_route_times.get(&peer.address),
        Some(&StaleRouteTime::from(30))
    );
    state.remove_peer(peer.address);
    assert!(!state.stale_route_times.contains_key(&peer.address));
}

/// The alternative takes over when the stale route goes, and the returned peer,
/// which the stale route's split horizon kept it from, is told of it too
/// (RFC 4271 §9.1.3: a newly selected route is advertised to the peers).
#[test]
fn the_returned_peer_is_told_of_the_route_that_takes_over() {
    for by_end_of_rib in [false, true] {
        let (mut state, mut receivers, _fib) = announced();
        announce_alternatives_from_b(&mut state);
        let (_, after) = lose(&mut state);
        reestablish(&mut state, 0);
        for peer in [PEER_A, PEER_B, PEER_C] {
            sent_to(&mut state, &mut receivers, peer);
        }

        if by_end_of_rib {
            state.on_route_update(a(), eor_v4());
            state.on_route_update(a(), eor_v6());
        } else {
            state.on_stale_timer(after + DEFAULT);
        }

        let ctx = format!("by_end_of_rib={by_end_of_rib}");
        let from_b = Some(PeerId::from(b()));
        assert_eq!(state.rib.loc_rib.best_peer(&p4(ROUTE_V4)), from_b, "{ctx}");
        let to_a = sent_to(&mut state, &mut receivers, PEER_A);
        assert!(announces4(&to_a, ROUTE_V4), "{ctx}: {to_a:?}");
        assert!(announces6(&to_a, ROUTE_V6), "{ctx}: {to_a:?}");
        // B's own route is now best: split horizon withdraws A's from B.
        let to_b = sent_to(&mut state, &mut receivers, PEER_B);
        assert!(withdraws_v4(&to_b, ROUTE_V4), "{ctx}: {to_b:?}");
    }
}

/// Whatever else deletes a peer's routes also ends the timing: no timer is left
/// armed.
#[test]
fn nothing_stays_armed_once_the_routes_are_gone() {
    // The Restart Time expires.
    let (mut state, _receivers, _fib) = announced();
    lose(&mut state);
    assert!(state.gr.next_stale_deadline().is_some(), "armed");
    state.gr.deadlines.remove(&a());
    state.on_gr_deadline_expired(a());
    assert_eq!(state.gr.next_stale_deadline(), None, "restart time");

    // The next session ends with a NOTIFICATION and no "N" bit.
    let (mut state, _receivers, _fib) = announced();
    lose(&mut state);
    reestablish(&mut state, 0);
    state.on_terminated(
        a(),
        TerminationReason::Notification(NotificationMessage {
            error: NotificationError::Cease(CeaseError::AdministrativeReset),
            data: vec![],
        }),
        false,
    );
    assert_eq!(state.gr.next_stale_deadline(), None, "notification");

    // The peer returns without Graceful Restart: RFC 4724 §4.2 removes all.
    let (mut state, _receivers, _fib) = announced();
    lose(&mut state);
    state.on_established(a(), PEER_A, PeerType::External, AS_A, 90, &[], None);
    assert_eq!(state.gr.next_stale_deadline(), None, "no capability");

    // The peer is removed.
    let (mut state, _receivers, _fib) = announced();
    lose(&mut state);
    state.remove_peer(a());
    assert_eq!(state.gr.next_stale_deadline(), None, "removed");
}

/// B's announcement of the prefixes A holds, with a longer AS_PATH so that A's
/// routes, stale or not, are preferred.
fn announce_alternatives_from_b(state: &mut DaemonState) {
    let path = PathAttribute::AsPath(AsPath::from_sequence(vec![
        Asn::new(AS_B),
        Asn::new(64_900),
    ]));
    state.on_route_update(
        b(),
        UpdateMessage {
            withdrawn: vec![],
            attributes: vec![
                PathAttribute::Origin(Origin::Igp),
                path.clone(),
                PathAttribute::NextHop(RESOLVABLE_V4),
            ],
            announced: vec![p4(ROUTE_V4)],
        },
    );
    state.on_route_update(
        b(),
        UpdateMessage {
            withdrawn: vec![],
            attributes: vec![
                PathAttribute::Origin(Origin::Igp),
                path,
                PathAttribute::MpReachNlri(MpReachNlri {
                    afi_safi: AfiSafi::IPV6_UNICAST,
                    next_hop: NextHop::V6(RESOLVABLE_V6),
                    prefixes: vec![Prefix::V6(p6(ROUTE_V6))],
                }),
            ],
            announced: vec![],
        },
    );
}

/// A withdrawal before the limit leaves the timer nothing to do for that route.
#[test]
fn a_withdrawn_route_is_not_removed_twice() {
    let (mut state, mut receivers, fib) = announced();
    let (_, after) = lose(&mut state);
    reestablish(&mut state, 0);
    state.on_route_update(a(), v4_withdraw(ROUTE_V4));
    drain(&mut state, &mut receivers);
    let before = fib.v4.lock().unwrap().len();

    state.on_stale_timer(after + DEFAULT);
    let withdrawals = fib.v4.lock().unwrap()[before..]
        .iter()
        .filter(|c| matches!(c, BestPathChange::Withdrawn(n) if *n == p4(ROUTE_V4)))
        .count();
    assert_eq!(withdrawals, 0);
}

// ── The event loop ──────────────────────────────────────────────────────────
//
// These drive `run_event_loop` with session events and a paused clock, so the
// timer fires only if the loop itself arms and handles it. The peer's Restart
// Time is the largest there is, so that it cannot be what removes the routes.

const LONGEST_RESTART_TIME: u16 = 4095;

struct Loop {
    state: Arc<RwLock<DaemonState>>,
    events: mpsc::Sender<(IpAddr, SessionEvent)>,
    /// The Restart Time A advertises.
    restart_time: u16,
    _receivers: Receivers,
}

impl Loop {
    async fn start() -> Self {
        Self::start_with(LONGEST_RESTART_TIME).await
    }

    async fn start_with(restart_time: u16) -> Self {
        let (state, receivers, _fib) = established_gr();
        let state = Arc::new(RwLock::new(state));
        let (events, event_rx) = mpsc::channel(16);
        tokio::spawn(run_event_loop(
            event_rx,
            Arc::clone(&state),
            Arc::new(Mutex::new(HashMap::new())),
            None,
        ));
        let this = Self {
            state,
            events,
            restart_time,
            _receivers: receivers,
        };
        this.establish().await;
        this
    }

    async fn send(&self, event: SessionEvent) {
        self.events.send((a(), event)).await.unwrap();
        // The paused clock only advances once the loop is idle.
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    async fn establish(&self) {
        self.send(SessionEvent::Established(SessionInfo {
            peer_as: AS_A,
            peer_bgp_id: PEER_A,
            hold_time: 90,
            peer_capabilities: a_capabilities(0, self.restart_time),
            peer_type: PeerType::External,
            local_addr: Some(std::net::IpAddr::V4(
                crate::daemon::tests::INJECTED_LOCAL_V4,
            )),
            without_capabilities: false,
            updates: None,
            connection: None,
        }))
        .await;
    }

    async fn announce(&self, prefix: &str) {
        self.send(SessionEvent::RouteUpdate(v4_update(prefix, &[])))
            .await;
    }

    async fn lose(&self) {
        self.send(SessionEvent::Terminated(TerminationReason::Unclean))
            .await;
    }

    async fn holds(&self, prefix: &str) -> bool {
        self.state.read().await.adj_ribs_in[&a()]
            .get(&p4(prefix))
            .is_some()
    }
}

#[tokio::test(start_paused = true)]
async fn the_event_loop_removes_stale_routes_after_180_seconds() {
    let daemon = Loop::start().await;
    daemon.announce(ROUTE_V4).await;
    daemon.lose().await;

    tokio::time::sleep(Duration::from_secs(179)).await;
    assert!(daemon.holds(ROUTE_V4).await, "at 179 s");
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!daemon.holds(ROUTE_V4).await, "at 181 s");
}

#[tokio::test(start_paused = true)]
async fn the_event_loop_does_not_wait_for_a_missing_end_of_rib() {
    let daemon = Loop::start().await;
    daemon.announce(ROUTE_V4).await;
    daemon.announce(OTHER_V4).await;
    daemon.lose().await;

    tokio::time::sleep(Duration::from_secs(100)).await;
    daemon.establish().await;
    daemon.announce(OTHER_V4).await;

    tokio::time::sleep(Duration::from_secs(79)).await;
    assert!(daemon.holds(ROUTE_V4).await, "179 s after the loss");
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!daemon.holds(ROUTE_V4).await, "181 s after the loss");
    assert!(daemon.holds(OTHER_V4).await, "re-announced");
}

// ── RIB size gauges on the timer paths (#459) ───────────────────────────────
//
// The stale timer and the Restart Time deadline change the tables from the
// event loop's timers, not from a batch of session events. The gauges must
// follow. Expected values are the tests' own counts of what A announced; each
// gauge is first seen at a nonzero value, so a gauge left alone fails.

/// A debugging recorder for the whole test, event loop included: the paused
/// runtime is current-thread, so the spawned loop runs under the guard.
struct Gauges {
    snapshotter: metrics_util::debugging::Snapshotter,
    _guard: metrics::LocalRecorderGuard<'static>,
}

impl Gauges {
    fn install() -> Self {
        let recorder = Box::leak(Box::new(metrics_util::debugging::DebuggingRecorder::new()));
        Self {
            snapshotter: recorder.snapshotter(),
            _guard: metrics::set_default_local_recorder(recorder),
        }
    }

    fn get(&self, name: &str, label: (&str, &str)) -> Option<f64> {
        self.snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find_map(|(key, _, _, value)| {
                let key = key.key();
                let labelled = key
                    .labels()
                    .any(|l| l.key() == label.0 && l.value() == label.1);
                match value {
                    metrics_util::debugging::DebugValue::Gauge(v)
                        if key.name() == name && labelled =>
                    {
                        Some(v.into_inner())
                    }
                    _ => None,
                }
            })
    }

    fn adj_rib_in_a(&self) -> Option<f64> {
        self.get(
            "ironbgpd_bgp_adj_rib_in_prefixes",
            ("peer", &a().to_string()),
        )
    }

    fn loc_rib_v4(&self) -> Option<f64> {
        self.get("ironbgpd_bgp_loc_rib_prefixes", ("afi", "ipv4"))
    }
}

/// `n` distinct IPv4 prefixes for A to announce.
fn prefixes(n: u8) -> Vec<String> {
    (0..n).map(|i| format!("198.18.{i}.0/24")).collect()
}

/// RFC 8538 §4.1 stale timer: A announces N routes, its session is lost and
/// the routes kept stale, it returns and announces only M of them again, and
/// sends no End-of-RIB. When the stale timer removes the other N − M, the
/// Adj-RIB-In gauge for A reads M.
#[tokio::test(start_paused = true)]
async fn the_stale_timer_updates_the_adj_rib_in_gauge() {
    const N: u8 = 6;
    const M: u8 = 2;
    let gauges = Gauges::install();
    let daemon = Loop::start().await;
    let all = prefixes(N);
    for prefix in &all {
        daemon.announce(prefix).await;
    }
    assert_eq!(
        gauges.adj_rib_in_a(),
        Some(f64::from(N)),
        "after announcing"
    );
    daemon.lose().await;

    tokio::time::sleep(Duration::from_secs(100)).await;
    daemon.establish().await;
    for prefix in &all[..usize::from(M)] {
        daemon.announce(prefix).await;
    }
    assert_eq!(
        gauges.adj_rib_in_a(),
        Some(f64::from(N)),
        "precondition: the stale routes are still held"
    );

    tokio::time::sleep(Duration::from_secs(81)).await;
    assert!(!daemon.holds(&all[usize::from(M)]).await, "swept");
    assert_eq!(
        gauges.adj_rib_in_a(),
        Some(f64::from(M)),
        "Adj-RIB-In gauge after the stale timer removed {} routes",
        N - M
    );
}

/// RFC 4724 §4.2: A announces N routes and its session is lost with its
/// routes retained; it does not return within its Restart Time, so they are
/// deleted. The Loc-RIB gauge reads 0 (A was the only source) and so does
/// A's Adj-RIB-In gauge.
#[tokio::test(start_paused = true)]
async fn the_restart_time_deadline_updates_the_rib_gauges() {
    const N: u8 = 5;
    const RESTART_TIME: u16 = 5;
    let gauges = Gauges::install();
    let daemon = Loop::start_with(RESTART_TIME).await;
    for prefix in &prefixes(N) {
        daemon.announce(prefix).await;
    }
    assert_eq!(gauges.loc_rib_v4(), Some(f64::from(N)), "after announcing");
    daemon.lose().await;
    assert_eq!(
        gauges.loc_rib_v4(),
        Some(f64::from(N)),
        "precondition: the routes are retained during the Restart Time"
    );

    tokio::time::sleep(Duration::from_secs(u64::from(RESTART_TIME) + 1)).await;
    assert!(
        daemon.state.read().await.rib.loc_rib.is_empty(),
        "the deadline deleted the routes"
    );
    assert_eq!(
        gauges.loc_rib_v4(),
        Some(0.0),
        "Loc-RIB gauge after the deadline"
    );
    assert_eq!(
        gauges.adj_rib_in_a(),
        Some(0.0),
        "A's Adj-RIB-In gauge after the deadline"
    );
}

/// RFC 4724 §4.2: the retained routes are deleted "if the session does not get
/// re-established within the "Restart Time" that the peer advertised
/// previously", so not sooner and not later. The deadline is set and waited
/// for on one clock: here tokio's is a minute ahead of the machine's, and a
/// deadline taken from the machine's would be long past (#253).
#[tokio::test(start_paused = true)]
async fn the_restart_time_is_counted_on_the_clock_its_timer_uses() {
    const RESTART_TIME: u16 = 5;
    let prefix = "198.51.100.0/24";
    let daemon = Loop::start_with(RESTART_TIME).await;
    daemon.announce(prefix).await;
    tokio::time::advance(Duration::from_secs(60)).await;
    daemon.lose().await;

    tokio::time::sleep(Duration::from_secs(u64::from(RESTART_TIME) - 1)).await;
    assert!(
        daemon.holds(prefix).await,
        "deleted before the Restart Time"
    );
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!daemon.holds(prefix).await, "held past the Restart Time");
}

// ── A real session ──────────────────────────────────────────────────────────

mod real_session {
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::{Duration, Instant};

    use ironbgp_session::message::Capability;
    use ironbgp_types::Nlri;

    use super::super::session_restart_tests::{Daemon, PeerConn, announce, wait_for};
    use super::a_capabilities;
    use crate::config::StaleRouteTime;

    const PEER_AS: u32 = 65002;
    const PEER: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    async fn connect(daemon: &Daemon) -> PeerConn {
        let (stream, _) = daemon.listener.accept().await.unwrap();
        let mut capabilities = vec![Capability::FourByteAsn(PEER_AS)];
        // Both ends set the "N" bit, so a further loss deletes nothing.
        capabilities.extend(a_capabilities(0x04, 120).into_iter().skip(2));
        PeerConn::handshake_with(stream, capabilities).await
    }

    /// A peer that restarts again and again and never sends End-of-RIB loses
    /// its route a stale time after the first loss.
    #[tokio::test]
    async fn repeated_restarts_do_not_keep_a_stale_route() {
        // Each reconnection waits the one-second `IdleHoldTime` (the harness
        // turns damping off), so the limit has to span several of them.
        let limit = Duration::from_secs(4);
        let daemon = Daemon::start_with_stale_route_time(StaleRouteTime::from(4)).await;
        let prefix: Nlri<Ipv4Addr> = "192.0.2.0/24".parse().unwrap();
        let held = async || {
            daemon.state.read().await.adj_ribs_in[&PEER]
                .get(&prefix)
                .is_some()
        };

        let mut conn = connect(&daemon).await;
        daemon.wait_until_registered().await;
        conn.send(announce(&[[192, 0, 2, 0]])).await;
        wait_for("the route to be held", held).await;

        let lost = Instant::now();
        drop(conn);
        daemon.wait_until_unregistered().await;
        // Reconnect and drop until the limit is nearly up, leaving room for the
        // reconnection below. Were the time restarted by any of these losses,
        // the route would outlast the check at the end.
        while lost.elapsed() < limit.mul_f32(0.6) {
            let conn = connect(&daemon).await;
            daemon.wait_until_registered().await;
            assert!(held().await, "retained after {:?}", lost.elapsed());
            drop(conn);
            daemon.wait_until_unregistered().await;
        }
        let _conn = connect(&daemon).await;
        daemon.wait_until_registered().await;

        wait_for("the stale route to be removed", async || !held().await).await;
        let elapsed = lost.elapsed();
        assert!(elapsed >= limit, "removed early, after {elapsed:?}");
        assert!(
            elapsed < limit.mul_f32(1.5),
            "the time was restarted: {elapsed:?}"
        );
    }
}
