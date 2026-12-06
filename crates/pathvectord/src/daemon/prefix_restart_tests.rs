//! RFC 4486 §4's bound on consecutive restarts after a maximum-prefix Cease,
//! and `StartPeer`, the administrative intervention that lifts it (#225).
//!
//! RFC 4486 §4: "An implementation SHOULD impose an upper bound on the number
//! of consecutive automatic retries. Once this bound is reached, the
//! implementation would stop re-trying any BGP connections until some
//! administrative intervention".

use std::net::{IpAddr, Ipv4Addr};

use pathvector_session::message::{PathAttribute, UpdateMessage};
use pathvector_session::transport::{SessionCommand, TerminationReason};
use pathvector_types::{AsPath, Asn, Nlri, Origin, PeerType};
use tokio::sync::mpsc;

use super::startup_gate::StartupGate;
use super::{DaemonState, StartPeerError, handle_session_terminated};
use crate::config::PeerConfig;

const PEER_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
const PEER: IpAddr = IpAddr::V4(PEER_IP);

fn peer(retry_limit: Option<u16>, restart: Option<u16>) -> PeerConfig {
    let mut peer: PeerConfig = toml::from_str(&format!(
        "address = \"{PEER_IP}\"\nremote_as = 65002\nmax_prefixes_v4 = 1"
    ))
    .unwrap();
    peer.automatic_retry_limit = retry_limit;
    peer.max_prefixes_restart = restart;
    peer
}

fn state(peer: &PeerConfig) -> DaemonState {
    let (tx, _rx) = mpsc::channel::<UpdateMessage>(256);
    DaemonState::new(
        65001,
        Ipv4Addr::new(10, 0, 0, 1),
        None,
        None,
        None,
        std::slice::from_ref(peer),
        [(PEER, tx)].into_iter().collect(),
        vec![],
    )
}

fn over_the_limit() -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(65002)])),
            PathAttribute::NextHop(PEER_IP),
        ],
        announced: ["10.0.0.0/8", "192.168.0.0/24"]
            .iter()
            .map(|s| s.parse::<Nlri<Ipv4Addr>>().unwrap())
            .collect(),
    }
}

/// One session: it establishes, exceeds its limit and is stopped with the
/// daemon's Cease (which the session reports as `OperatorStop`). Then the
/// timed hold, if any, ends as the event loop would end it.
fn exceed_once(state: &mut DaemonState) {
    state.on_established(PEER, PEER_IP, PeerType::External, 65002, 90, &[], None);
    assert!(state.on_route_update(PEER, over_the_limit()).is_some());
    handle_session_terminated(state, PEER, TerminationReason::OperatorStop);
}

fn timed_hold(state: &mut DaemonState) -> bool {
    state.max_prefix_idle.remove(&PEER).is_some()
}

/// A bound of 2 restarts twice; the third time over the limit, the session is
/// held down for good.
///
/// Negative control: before the bound, every time over the limit set a timed
/// hold.
#[test]
fn rfc4486_4_prefix_limit_restarts_stop_at_the_bound() {
    let mut state = state(&peer(Some(2), Some(30)));
    for restart in 1..=2 {
        exceed_once(&mut state);
        assert!(timed_hold(&mut state), "restart {restart}");
        assert!(!state.max_prefix_latched.contains(&PEER));
    }
    exceed_once(&mut state);
    assert!(!timed_hold(&mut state));
    assert!(state.max_prefix_latched.contains(&PEER));
}

/// The bound counts consecutive restarts: a session that ends for another
/// reason (here a lost connection) starts the count again.
#[test]
fn a_session_lost_for_another_reason_starts_the_count_again() {
    let mut state = state(&peer(Some(1), Some(30)));
    exceed_once(&mut state);
    assert!(timed_hold(&mut state));
    state.on_established(PEER, PEER_IP, PeerType::External, 65002, 90, &[], None);
    handle_session_terminated(&mut state, PEER, TerminationReason::Unclean);
    exceed_once(&mut state);
    assert!(timed_hold(&mut state), "a new run of restarts");
    exceed_once(&mut state);
    assert!(state.max_prefix_latched.contains(&PEER));
}

/// `automatic_retry_limit = 0` keeps the old behaviour: restarts without end.
#[test]
fn zero_restarts_without_bound() {
    let mut state = state(&peer(Some(0), Some(30)));
    for _ in 0..20 {
        exceed_once(&mut state);
        assert!(timed_hold(&mut state));
    }
}

/// `StartPeer` is the "administrative intervention": it starts the session
/// (RFC 4271 §8.1.2 `ManualStart`, which also lifts the session's own retry
/// bound) and releases the hold-down, with its count, keeping the settings.
#[test]
fn start_peer_releases_a_held_down_peer_and_its_count() {
    let mut state = state(&peer(Some(1), Some(30)));
    exceed_once(&mut state);
    timed_hold(&mut state);
    exceed_once(&mut state);
    assert!(state.max_prefix_latched.contains(&PEER));

    let (tx, mut rx) = mpsc::channel(1);
    assert_eq!(state.start_peer(PEER, Some(&tx)), Ok(()));
    assert!(matches!(rx.try_recv(), Ok(SessionCommand::Start)));
    assert!(!state.is_max_prefix_held(PEER));

    exceed_once(&mut state);
    assert!(timed_hold(&mut state), "the count started again");
    assert_eq!(
        state.peer_max_prefixes_v4.get(&PEER),
        Some(&1),
        "settings kept"
    );
}

/// `StartPeer` also releases a timed hold early.
#[test]
fn start_peer_ends_a_timed_hold() {
    let mut state = state(&peer(None, Some(300)));
    exceed_once(&mut state);
    assert!(state.max_prefix_idle.contains_key(&PEER));
    let (tx, _rx) = mpsc::channel(1);
    assert_eq!(state.start_peer(PEER, Some(&tx)), Ok(()));
    assert!(!state.is_max_prefix_held(PEER));
}

/// What `StartPeer` refuses, changing nothing.
#[test]
fn start_peer_refusals_change_nothing() {
    let mut state = state(&peer(None, None));
    exceed_once(&mut state);
    let (tx, mut rx) = mpsc::channel(1);

    let other = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 9));
    assert_eq!(
        state.start_peer(other, Some(&tx)),
        Err(StartPeerError::NotConfigured)
    );
    assert_eq!(state.start_peer(PEER, None), Err(StartPeerError::NoSession));

    tx.try_send(SessionCommand::Stop).unwrap();
    assert_eq!(state.start_peer(PEER, Some(&tx)), Err(StartPeerError::Busy));
    rx.try_recv().unwrap();

    state.startup_gate = StartupGate::new(30);
    assert_eq!(
        state.start_peer(PEER, Some(&tx)),
        Err(StartPeerError::StartupHeld)
    );
    state.startup_gate = StartupGate::NotEnabled;

    state.pending_removal.insert(PEER);
    assert_eq!(
        state.start_peer(PEER, Some(&tx)),
        Err(StartPeerError::Removing)
    );

    assert!(state.max_prefix_latched.contains(&PEER));
    assert!(rx.try_recv().is_err(), "no Start was sent");
}
