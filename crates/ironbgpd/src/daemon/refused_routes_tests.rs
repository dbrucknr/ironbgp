// daemon/refused_routes_tests.rs — issue #651: the announcements an UPDATE has
// refused are all counted, and what a peer that keeps sending them can have
// logged is bounded.
//
// What makes each UPDATE's routes unusable is RFC text, not the code's:
//
// - RFC 4271 §6.3: the NEXT_HOP "MUST NOT be the IP address of the receiving
//   speaker" and must be "a valid IP host address"; RFC 7606 §3(e) makes the
//   second treat-as-withdraw. RFC 2545 §3 has the same address in an
//   MP_REACH_NLRI.
// - RFC 7606 §3(d): a missing well-known mandatory attribute, treat-as-withdraw.
// - RFC 7607 §2: AS 0 in AS_PATH. RFC 9774 §3: AS_SET.
// - RFC 5065 §5: an AS_CONFED_SEQUENCE from a peer outside the confederation.
// - RFC 7999 §3.3: a BLACKHOLE request without an agreement.
//
// The bound is ADR-057's, as for the other discards: the first at once, then
// one summary a minute with how many there were.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::time::{Duration, Instant};

use ironbgp_session::message::{Capability, MpReachNlri, PathAttribute, Prefix, UpdateMessage};
use ironbgp_types::{
    AfiSafi, AsPath, AsPathSegment, Asn, Community, NextHop, Nlri, Origin, PeerType,
};
use metrics_util::debugging::{DebugValue, DebuggingRecorder};
use tracing_subscriber::EnvFilter;

use super::DaemonState;
use super::family_gate::SUMMARY_INTERVAL;
use super::last_feasible_tests::{AS_B, LOCAL_AS, PEER_B, RESOLVABLE_V4, RESOLVABLE_V6};
use super::mutants::{Mutant, activate};
use super::refused_routes::{Reason, Refused, log_summaries};
use super::tests::make_state;
use crate::log_capture::{Captured, Line, capture};

const B: IpAddr = IpAddr::V4(PEER_B);
/// This side's address on the session: no next hop for it.
const OURS: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);

/// One external peer, B.
fn state() -> DaemonState {
    let (mut state, _rx) = make_state(LOCAL_AS, &[(B, AS_B)]);
    establish(&mut state);
    state
}

fn establish(state: &mut DaemonState) {
    let caps = [
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
    ];
    state.on_established(
        B,
        PEER_B,
        PeerType::External,
        AS_B,
        90,
        &caps,
        Some(IpAddr::V4(OURS)),
    );
}

/// `n` prefixes, each its own /24.
fn prefixes(n: u16) -> Vec<Nlri<Ipv4Addr>> {
    (0..n)
        .map(|i| {
            let [a, b] = i.to_be_bytes();
            format!("20.{a}.{b}.0/24").parse().unwrap()
        })
        .collect()
}

fn update(attributes: Vec<PathAttribute>, announced: Vec<Nlri<Ipv4Addr>>) -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes,
        announced,
    }
}

fn path(segments: Vec<AsPathSegment>) -> PathAttribute {
    PathAttribute::AsPath(AsPath::from_segments(segments))
}

fn good_path() -> PathAttribute {
    PathAttribute::AsPath(AsPath::from_sequence(vec![Asn::new(AS_B)]))
}

fn next_hop(addr: Ipv4Addr) -> PathAttribute {
    PathAttribute::NextHop(addr)
}

const ORIGIN: PathAttribute = PathAttribute::Origin(Origin::Igp);

/// What `n` prefixes with NEXT_HOP `addr` look like.
fn with_next_hop(addr: Ipv4Addr, n: u16) -> UpdateMessage {
    update(vec![ORIGIN, good_path(), next_hop(addr)], prefixes(n))
}

/// The WARN lines about routes from B.
fn warnings(captured: &Captured) -> Vec<Line> {
    captured
        .lines()
        .into_iter()
        .filter(|l| l.level == tracing::Level::WARN && l.field("peer").is_some())
        .filter(|l| !l.message.contains("next hop; IPv6 routes"))
        .filter(|l| !l.message.contains("Graceful Restart capability"))
        .collect()
}

/// The issue's case: an UPDATE of 1,000 prefixes with one bad NEXT_HOP wrote
/// 1,000 lines. And a flood of them: one line.
#[test]
fn a_bad_next_hop_is_one_line_however_many_prefixes_and_updates() {
    let (captured, _guard) = capture(EnvFilter::new("warn"));
    let mut state = state();
    assert_eq!(state.on_route_update(B, with_next_hop(OURS, 1000)), None);
    assert_eq!(warnings(&captured).len(), 1);
    for _ in 0..200 {
        assert_eq!(state.on_route_update(B, with_next_hop(OURS, 10)), None);
    }
    assert_eq!(warnings(&captured).len(), 1);
}

/// Runs `f` and returns `ironbgpd_bgp_routes_refused_total` for B, by reason.
fn counting(f: impl FnOnce()) -> BTreeMap<String, u64> {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    metrics::with_local_recorder(&recorder, f);
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(key, ..)| key.key().name() == "ironbgpd_bgp_routes_refused_total")
        .map(|(key, _, _, value)| {
            let labels: BTreeMap<_, _> = key.key().labels().map(|l| (l.key(), l.value())).collect();
            assert_eq!(labels.len(), 2, "{labels:?}");
            assert_eq!(labels["peer"], B.to_string());
            let DebugValue::Counter(n) = value else {
                panic!("not a counter")
            };
            (labels["reason"].to_string(), n)
        })
        .collect()
}

/// A reason, an UPDATE of three prefixes refused for it, and the field and
/// value with which the line must name the cause.
type Case = (
    &'static str,
    UpdateMessage,
    Option<(&'static str, &'static str)>,
);

fn each_reason() -> Vec<Case> {
    let three = || prefixes(3);
    let hop = || next_hop(RESOLVABLE_V4);
    let sequence =
        |asns: &[u32]| AsPathSegment::Sequence(asns.iter().copied().map(Asn::new).collect());
    let set = |asns: &[u32]| AsPathSegment::Set(asns.iter().copied().map(Asn::new).collect());
    let confed = AsPathSegment::ConfedSequence(vec![Asn::new(64999)]);
    let v6 = |next_hop| {
        let mp = PathAttribute::MpReachNlri(MpReachNlri {
            afi_safi: AfiSafi::IPV6_UNICAST,
            next_hop,
            prefixes: ["2a00:1::/32", "2a00:2::/32", "2a00:3::/32"]
                .map(|p| Prefix::V6(p.parse().unwrap()))
                .to_vec(),
        });
        update(vec![ORIGIN, good_path(), mp], vec![])
    };
    vec![
        (
            "missing_attribute",
            update(vec![ORIGIN, hop()], three()),
            // RFC 4271 §5.1.2: AS_PATH is type code 2.
            Some(("missing_attr_type", "2")),
        ),
        (
            "as_zero",
            update(
                vec![ORIGIN, path(vec![sequence(&[AS_B, 0])]), hop()],
                three(),
            ),
            Some(("as_path", "65003 0")),
        ),
        (
            "as_set",
            update(
                vec![ORIGIN, path(vec![sequence(&[AS_B]), set(&[64500])]), hop()],
                three(),
            ),
            Some(("as_path", "65003 {64500}")),
        ),
        (
            "confed_as_path",
            update(
                vec![ORIGIN, path(vec![confed, sequence(&[AS_B])]), hop()],
                three(),
            ),
            Some(("as_path", "(64999) 65003")),
        ),
        (
            "next_hop_invalid",
            with_next_hop(Ipv4Addr::LOCALHOST, 3),
            Some(("next_hop", "127.0.0.1")),
        ),
        (
            "next_hop_own_address",
            with_next_hop(OURS, 3),
            Some(("next_hop", "10.0.0.1")),
        ),
        (
            "next_hop_invalid",
            v6(NextHop::V6("ff02::1".parse().unwrap())),
            Some(("next_hop", "ff02::1")),
        ),
        (
            "blackhole_denied",
            update(
                vec![
                    ORIGIN,
                    good_path(),
                    hop(),
                    PathAttribute::Communities(vec![Community::BLACKHOLE]),
                ],
                three(),
            ),
            None,
        ),
    ]
}

/// Whatever makes the routes unusable: every prefix is counted under its
/// reason, and a flood writes one line, with the peer, the reason, how many
/// prefixes and what was wrong.
#[test]
fn every_reason_is_counted_and_its_flood_is_one_line() {
    for (reason, update, cause) in each_reason() {
        let (captured, _guard) = capture(EnvFilter::new("warn"));
        let mut state = state();
        let counted = counting(|| {
            for _ in 0..50 {
                assert_eq!(state.on_route_update(B, update.clone()), None, "{reason}");
            }
        });
        let lines = warnings(&captured);
        assert_eq!(lines.len(), 1, "{reason}: {lines:#?}");
        assert_eq!(counted, [(reason.to_string(), 150)].into(), "{reason}");
        assert_eq!(lines[0].field("peer"), Some("10.0.0.3"));
        assert_eq!(lines[0].field("reason"), Some(reason));
        assert_eq!(lines[0].field("prefixes"), Some("3"));
        if let Some((name, value)) = cause {
            assert_eq!(lines[0].field(name), Some(value), "{reason}: {lines:#?}");
        }
    }
}

/// Usable routes beside a refused one are neither counted nor named, and an
/// UPDATE with nothing wrong writes nothing.
#[test]
fn usable_routes_are_not_reported() {
    let (captured, _guard) = capture(EnvFilter::new("warn"));
    let mut state = state();
    let good_v6 = |attributes: &mut Vec<PathAttribute>| {
        attributes.push(PathAttribute::MpReachNlri(MpReachNlri {
            afi_safi: AfiSafi::IPV6_UNICAST,
            next_hop: NextHop::V6(RESOLVABLE_V6),
            prefixes: vec![Prefix::V6("2a00:1::/32".parse().unwrap())],
        }));
    };
    let mut good = with_next_hop(RESOLVABLE_V4, 2);
    good_v6(&mut good.attributes);
    let mut mixed = with_next_hop(OURS, 2);
    good_v6(&mut mixed.attributes);
    let counted = counting(|| {
        assert_eq!(state.on_route_update(B, good), None);
    });
    assert_eq!(counted, BTreeMap::new());
    assert_eq!(warnings(&captured).len(), 0);
    let counted = counting(|| {
        assert_eq!(state.on_route_update(B, mixed), None);
    });
    assert_eq!(counted, [("next_hop_own_address".to_string(), 2)].into());
    let lines = warnings(&captured);
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert_eq!(
        lines[0].field("first_prefixes"),
        Some("20.0.0.0/24,20.0.1.0/24")
    );
}

/// The peer's own AS loop is ordinary: counted, and not worth a WARN line (RFC
/// 4271 §9.1.2 only excludes the route).
#[test]
fn an_as_loop_is_counted_without_a_warning() {
    let (captured, _guard) = capture(EnvFilter::new("warn"));
    let mut state = state();
    let looped = PathAttribute::AsPath(AsPath::from_sequence(vec![
        Asn::new(AS_B),
        Asn::new(LOCAL_AS),
    ]));
    let counted = counting(|| {
        let update = update(vec![ORIGIN, looped, next_hop(RESOLVABLE_V4)], prefixes(3));
        assert_eq!(state.on_route_update(B, update), None);
    });
    assert_eq!(counted, [("as_loop".to_string(), 3)].into());
    assert_eq!(warnings(&captured).len(), 0);
}

/// A peer that flaps gets no new lines for the same fault: a new session does
/// not start the minute over.
#[test]
fn a_new_session_gives_no_new_line_within_the_minute() {
    let (captured, _guard) = capture(EnvFilter::new("warn"));
    let mut state = state();
    for _ in 0..20 {
        state.on_route_update(B, with_next_hop(OURS, 3));
        establish(&mut state);
    }
    let lines = warnings(&captured);
    assert_eq!(lines.len(), 1, "{lines:#?}");
}

/// Every route refused is in one line: the first, a later summary, or the
/// heartbeat's though the flood has stopped. After a quiet minute the next one
/// is a first one again.
#[test]
fn every_refused_route_is_told_of_though_the_flood_has_stopped() {
    let (captured, _guard) = capture(EnvFilter::new("warn"));
    let mut state = state();
    let start = Instant::now();
    let flood = |state: &mut DaemonState| {
        for _ in 0..100 {
            state.on_route_update(B, with_next_hop(OURS, 7));
        }
    };
    let heartbeat = |state: &DaemonState, after: Duration| {
        log_summaries(state.take_refused_summaries(start + after));
    };
    flood(&mut state);
    heartbeat(&state, Duration::from_secs(30));
    assert_eq!(warnings(&captured).len(), 1, "within the minute");

    heartbeat(&state, SUMMARY_INTERVAL + Duration::from_secs(1));
    let lines = warnings(&captured);
    assert_eq!(lines.len(), 2, "{lines:#?}");
    assert_eq!(lines[1].field("peer"), Some("10.0.0.3"));
    assert_eq!(lines[1].field("reason"), Some("next_hop_own_address"));
    assert_eq!(lines[1].field("updates"), Some("99"));
    assert_eq!(lines[1].field("prefixes"), Some("693"));

    // A quiet minute: nothing to say, and nothing kept.
    heartbeat(&state, 2 * SUMMARY_INTERVAL + Duration::from_secs(2));
    assert_eq!(warnings(&captured).len(), 2);
    state.on_route_update(B, with_next_hop(OURS, 7));
    let lines = warnings(&captured);
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[2].field("next_hop"), Some("10.0.0.1"));
}

/// The heartbeat itself asks for the summaries.
#[tokio::test]
async fn the_heartbeat_writes_the_summary() {
    let (captured, _guard) = capture(EnvFilter::new("warn"));
    let state = state();
    for at in [Instant::now().checked_sub(SUMMARY_INTERVAL * 2).unwrap(); 5] {
        Refused::unnamed(Reason::NextHopInvalid, 3).report(&mut state.refused_log(), B, at);
    }
    assert_eq!(warnings(&captured).len(), 1);
    let state = std::sync::Arc::new(tokio::sync::RwLock::new(state));
    super::event_loop::on_heartbeat(&state).await;
    let lines = warnings(&captured);
    assert_eq!(lines.len(), 2, "{lines:#?}");
    assert_eq!(lines[1].field("prefixes"), Some("12"));
}

/// Removing the peer tells of the rest at once, and forgets it.
#[test]
fn removing_the_peer_tells_of_the_rest() {
    let (captured, _guard) = capture(EnvFilter::new("warn"));
    let mut state = state();
    for _ in 0..3 {
        state.on_route_update(B, with_next_hop(OURS, 7));
    }
    state.remove_peer(B);
    let lines = warnings(&captured);
    assert_eq!(lines.len(), 2, "{lines:#?}");
    assert_eq!(lines[1].field("prefixes"), Some("14"));
    let later = Instant::now() + 2 * SUMMARY_INTERVAL;
    assert_eq!(state.take_refused_summaries(later), vec![]);
}

/// Each mutant breaks the check that guards it.
#[test]
fn negative_controls_fail_their_checks() {
    let run = |mutant| {
        let _mutant = activate(mutant);
        let (captured, _guard) = capture(EnvFilter::new("warn"));
        let mut state = state();
        let counted = counting(|| {
            for _ in 0..20 {
                state.on_route_update(B, with_next_hop(OURS, 3));
            }
        });
        (warnings(&captured).len(), counted)
    };
    let counted = [("next_hop_own_address".to_string(), 60)].into();
    assert_eq!(run(Mutant::RefusedUnbounded), (20, counted));
    assert_eq!(run(Mutant::RefusedUncounted), (1, BTreeMap::new()));
}
