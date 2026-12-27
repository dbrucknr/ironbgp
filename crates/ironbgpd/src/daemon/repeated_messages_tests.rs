//! Issue #651: a peer that repeats ROUTE-REFRESH or End-of-RIB does not choose
//! how much is logged, and every message is counted.
//!
//! RFC 2918 §4 has each request answered and sets no limit on how many come.
//! RFC 4724 §2 describes the End-of-RIB marker and forbids no second one.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Instant;

use ironbgp_session::message::{Capability, MpUnreachNlri, PathAttribute, UpdateMessage};
use ironbgp_session::transport::TerminationReason;
use ironbgp_types::{AfiSafi, PeerType};
use metrics_util::debugging::{DebugValue, DebuggingRecorder};
use tokio::sync::RwLock;
use tracing_subscriber::EnvFilter;

use super::DaemonState;
use super::family_gate::{FamilyLabel, SUMMARY_INTERVAL};
use super::mutants::{Mutant, activate};
use super::repeated_messages::{Message, log_summaries};
use super::tests::make_state;
use crate::log_capture::{Captured, Line, capture, capture_lock_state};
use crate::unsent_routes::{Detail, Reason, Unsent};

const A: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
const B: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 3);
const V4: AfiSafi = AfiSafi::IPV4_UNICAST;
const V6: AfiSafi = AfiSafi::IPV6_UNICAST;
const REFRESHES: &str = "ironbgpd_bgp_route_refresh_requests_total";
const MARKERS: &str = "ironbgpd_bgp_end_of_rib_received_total";

fn establish(state: &mut DaemonState, peer: Ipv4Addr) {
    let capabilities = [
        Capability::MultiProtocol(V4),
        Capability::MultiProtocol(V6),
        Capability::RouteRefresh,
    ];
    let peer_type = PeerType::External;
    state.on_established(peer.into(), peer, peer_type, 65002, 90, &capabilities, None);
}

/// A and B, established. The receivers are kept so that their sessions stay.
fn state() -> (DaemonState, impl Sized) {
    let (mut state, receivers) = make_state(65001, &[(A.into(), 65002), (B.into(), 65002)]);
    establish(&mut state, A);
    establish(&mut state, B);
    (state, receivers)
}

fn end_of_rib(family: AfiSafi) -> UpdateMessage {
    let mut marker = UpdateMessage {
        withdrawn: vec![],
        attributes: vec![],
        announced: vec![],
    };
    if family != V4 {
        marker.attributes = vec![PathAttribute::MpUnreachNlri(MpUnreachNlri {
            afi_safi: family,
            prefixes: vec![],
        })];
    }
    marker
}

/// What `f` adds to `metric`, by peer and family.
fn counting(metric: &str, f: impl FnOnce()) -> BTreeMap<(String, String), u64> {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    metrics::with_local_recorder(&recorder, f);
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(key, ..)| key.key().name() == metric)
        .map(|(key, _, _, value)| {
            let labels: BTreeMap<_, _> = key.key().labels().map(|l| (l.key(), l.value())).collect();
            assert_eq!(labels.len(), 2, "{labels:?}");
            let DebugValue::Counter(n) = value else {
                panic!("not a counter")
            };
            ((labels["peer"].to_owned(), labels["family"].to_owned()), n)
        })
        .collect()
}

fn counted(peer: Ipv4Addr, family: &str, n: u64) -> ((String, String), u64) {
    ((peer.to_string(), family.to_owned()), n)
}

/// The lines about these messages at INFO.
fn lines(captured: &Captured) -> Vec<Line> {
    let mut lines = captured.lines();
    lines.retain(|l| l.message.contains("End-of-RIB") || l.message.contains("ROUTE-REFRESH"));
    lines
}

fn logged() -> (Captured, tracing::subscriber::DefaultGuard) {
    // The targets these lines have always had, as `docs/` shows them.
    capture(EnvFilter::new(
        "ironbgpd::daemon::route=info,ironbgpd::daemon::route_refresh=info",
    ))
}

/// Peer, family and count of each line.
fn told(lines: &[Line]) -> Vec<(&str, &str, Option<&str>)> {
    let field = |l, name| Line::field(l, name).unwrap();
    lines
        .iter()
        .map(|l| (field(l, "peer"), field(l, "family"), l.field("count")))
        .collect()
}

/// A thousand requests of one peer: one line at once, one with the other 999,
/// and the metric has them all. Another family's and another peer's first
/// request are told of at once all the same.
#[test]
fn a_flood_of_route_refreshes_is_one_line_and_one_summary() {
    let (captured, _guard) = logged();
    let (mut state, _receivers) = state();
    let count = counting(REFRESHES, || {
        for _ in 0..1000 {
            state.on_route_refresh(A.into(), V4);
        }
        state.on_route_refresh(A.into(), V6);
        state.on_route_refresh(B.into(), V4);
    });
    let expected = [
        counted(A, "ipv4_unicast", 1000),
        counted(A, "ipv6_unicast", 1),
        counted(B, "ipv4_unicast", 1),
    ];
    assert_eq!(count, expected.into());
    let first = [
        ("10.0.0.2", "ipv4_unicast", None),
        ("10.0.0.2", "ipv6_unicast", None),
        ("10.0.0.3", "ipv4_unicast", None),
    ];
    assert_eq!(told(&lines(&captured)), first);
    assert!(
        lines(&captured)[0]
            .message
            .starts_with("re-advertising Adj-RIB-Out on ROUTE-REFRESH (RFC 2918 §4)")
    );

    let now = Instant::now();
    log_summaries(state.take_message_summaries(now));
    assert_eq!(lines(&captured).len(), 3, "within the minute");
    log_summaries(state.take_message_summaries(now + SUMMARY_INTERVAL));
    let all = lines(&captured);
    assert_eq!(told(&all)[3..], [("10.0.0.2", "ipv4_unicast", Some("999"))]);
    assert!(all[3].message.contains("ROUTE-REFRESH"));
}

/// Requests that go on past a minute are told of while they last: the one that
/// finds the minute over writes the summary, itself included.
#[test]
fn requests_that_go_on_are_summarised_while_they_last() {
    let (captured, _guard) = logged();
    let (state, _receivers) = state();
    let refresh = Message::RouteRefresh(FamilyLabel::of(V4));
    let start = Instant::now();
    for _ in 0..10 {
        state.report_message(A.into(), refresh, start);
    }
    state.report_message(A.into(), refresh, start + SUMMARY_INTERVAL);
    state.report_message(A.into(), refresh, start + SUMMARY_INTERVAL);
    let expected = [
        ("10.0.0.2", "ipv4_unicast", None),
        ("10.0.0.2", "ipv4_unicast", Some("10")),
    ];
    assert_eq!(told(&lines(&captured)), expected);
}

/// A request that is not answered is neither counted nor logged: the peer has
/// no session (RFC 2918 §4 is about an established one).
#[test]
fn a_request_that_is_not_answered_is_not_counted() {
    let (captured, _guard) = logged();
    let (mut state, _receivers) = state();
    state.on_terminated(A.into(), TerminationReason::Unclean, false);
    let count = counting(REFRESHES, || state.on_route_refresh(A.into(), V4));
    assert_eq!(count, BTreeMap::new());
    assert_eq!(lines(&captured).len(), 0);
}

/// Each session's first End-of-RIB of a family has its line, whatever came
/// before it: Graceful Restart is watched by it. Repeats are summarised.
#[test]
fn each_sessions_first_end_of_rib_is_logged_and_repeats_are_summarised() {
    for (family, label, first) in [
        (
            V4,
            "ipv4_unicast",
            "received IPv4 End-of-RIB marker (RFC 4724 §2)",
        ),
        (
            V6,
            "ipv6_unicast",
            "received IPv6 unicast End-of-RIB marker (RFC 4724 §2)",
        ),
    ] {
        let (captured, _guard) = logged();
        let (mut state, _receivers) = state();
        let count = counting(MARKERS, || {
            for _ in 0..500 {
                assert_eq!(state.on_route_update(A.into(), end_of_rib(family)), None);
            }
            state.on_terminated(A.into(), TerminationReason::Unclean, false);
            establish(&mut state, A);
            for _ in 0..500 {
                assert_eq!(state.on_route_update(A.into(), end_of_rib(family)), None);
            }
        });
        assert_eq!(count, [counted(A, label, 1000)].into());
        log_summaries(state.take_message_summaries(Instant::now() + SUMMARY_INTERVAL));
        assert_eq!(captured.with_message(first).len(), 2);
        let all = lines(&captured);
        assert_eq!(all.len(), 4, "{all:#?}");
        // The second marker's own line, the second session's first, and the
        // rest: 1000 in all.
        assert!(all[1].message.starts_with("another End-of-RIB"));
        assert_eq!(all[2].message, first);
        assert!(all[3].message.contains("End-of-RIB"));
        assert_eq!(all[3].field("family"), Some(label));
        assert_eq!(all[3].field("count"), Some("997"));
    }
}

/// DEBUG has each message once: the first by its INFO line, and the others by
/// one of their own.
#[test]
fn debug_has_every_message() {
    let (mut state, _receivers) = state();
    let (captured, _guard) = capture(EnvFilter::new(
        "ironbgpd::daemon::route=debug,ironbgpd::daemon::route_refresh=debug",
    ));
    for _ in 0..20 {
        state.on_route_refresh(A.into(), V4);
        state.on_route_update(A.into(), end_of_rib(V4));
    }
    let lines = captured.lines();
    let of = |start| {
        let matching = lines.iter().filter(|l| l.message.starts_with(start));
        matching.count()
    };
    assert_eq!(of("re-advertising Adj-RIB-Out on ROUTE-REFRESH"), 1);
    assert_eq!(of("answering ROUTE-REFRESH"), 19);
    assert_eq!(of("received IPv4 End-of-RIB marker"), 1);
    assert_eq!(of("another End-of-RIB from the peer"), 1);
    assert_eq!(of("repeated End-of-RIB"), 18);
}

/// The heartbeat writes the summaries of a flood that is over, those of the
/// messages and of the routes not sent, with the state lock released (#623).
#[tokio::test(flavor = "current_thread")]
async fn the_heartbeat_writes_the_summaries_with_the_lock_released() {
    let (state, _receivers) = state();
    let before = Instant::now().checked_sub(SUMMARY_INTERVAL * 2).unwrap();
    for _ in 0..5 {
        state.report_message(
            A.into(),
            super::repeated_messages::Message::RouteRefresh(super::family_gate::FamilyLabel::of(
                V4,
            )),
            before,
        );
        Unsent {
            peer: A.into(),
            afi: "ipv4",
            reason: Reason::PeersOwnAddress,
            routes: 1,
            prefix: &"192.0.2.0/24",
            detail: Detail::None,
        }
        .report_at(before);
    }
    let state = Arc::new(RwLock::new(state));
    let (states, _guard) = capture_lock_state(&state);
    super::event_loop::on_heartbeat(&state).await;
    states.assert_released("more ROUTE-REFRESH requests answered");
    states.assert_released("more routes not advertised since the last line");
}

/// Each mutant breaks the check that guards it, and only that.
#[test]
fn negative_controls_fail_their_checks() {
    let run = |mutant, metric, message: &dyn Fn(&mut DaemonState)| {
        let (mut state, _receivers) = state();
        let _mutant = activate(mutant);
        let (captured, _guard) = logged();
        let count = counting(metric, || (0..100).for_each(|_| message(&mut state)));
        (lines(&captured).len(), count)
    };
    let refresh = |state: &mut DaemonState| state.on_route_refresh(IpAddr::V4(A), V4);
    let marker = |state: &mut DaemonState| {
        state.on_route_update(A.into(), end_of_rib(V4));
    };
    let count: BTreeMap<_, _> = [counted(A, "ipv4_unicast", 100)].into();
    let unbounded = (100, count);
    assert_eq!(run(Mutant::LinesUnbounded, REFRESHES, &refresh), unbounded);
    assert_eq!(run(Mutant::LinesUnbounded, MARKERS, &marker), unbounded);
    let none = BTreeMap::new();
    assert_eq!(
        run(Mutant::MessageUncounted, REFRESHES, &refresh),
        (1, none.clone())
    );
    assert_eq!(run(Mutant::MessageUncounted, MARKERS, &marker), (2, none));
}
