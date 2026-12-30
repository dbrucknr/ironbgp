// daemon/ignored_nlri_tests.rs — issue #529: an announced prefix that cannot
// be a unicast destination is ignored, logged and counted.
//
// Expected behaviour, from the RFC text (rfc-editor.org), not from the code:
//
// - RFC 4271 §6.3: "If a prefix in the NLRI field is semantically incorrect
//   (e.g., an unexpected multicast IP address), an error SHOULD be logged
//   locally, and the prefix SHOULD be ignored." No NOTIFICATION is called for,
//   and it is the prefix, not the UPDATE, that is ignored. RFC 7606 changes
//   only what is done about a *syntactically* incorrect NLRI field (§5.3).
// - Which prefixes: RFC 1112 §4, class D addresses, "those with "1110" as
//   their high-order four bits", are host groups, and class E, "those with
//   "1111" as their high-order four bits, are reserved for future addressing
//   modes"; RFC 6890 Table 15 has 240.0.0.0/4 neither a valid destination nor
//   forwardable. RFC 4291 §2.4: IPv6 multicast is FF00::/8.
// - RFC 4271 §9: the new route "SHALL replace the older route in the
//   Adj-RIB-In". So a prefix is kept there, ineligible, as a route whose
//   NEXT_HOP "SHOULD be ignored" (§6.3 (a)) is, and a re-evaluation must judge
//   it as arrival did.
//
// The session under test is internal: RFC 8212's default-reject does not apply
// to it, so nothing else stops such a prefix.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::{Duration, Instant};

use ironbgp_session::message::{
    Capability, MpReachNlri, NotificationMessage, PathAttribute, Prefix, UpdateMessage,
};
use ironbgp_types::{AfiSafi, AsPath, NextHop, Nlri, Origin, PeerType};
use metrics_util::debugging::{DebugValue, DebuggingRecorder};
use tracing::Level;
use tracing_subscriber::EnvFilter;

use super::DaemonState;
use super::family_gate::SUMMARY_INTERVAL;
use super::ingress::IgnoredNlri;
use super::last_feasible_tests::{
    AS_B, FixedOracle, LOCAL_AS, PEER_A, PEER_B, RESOLVABLE_V4, RESOLVABLE_V6, Receivers, drain,
    expire_mrai, sent_to,
};
use super::mutants::{Mutant, activate};
use super::tests::{RecordingFib, make_state, with_recording_fib};

const A: IpAddr = IpAddr::V4(PEER_A);

/// Prefixes that are not unicast destinations: the edges of each block, and
/// the block itself.
const SEMANTIC_V4: [&str; 6] = [
    "224.0.0.0/24",
    "224.0.0.0/4",
    "239.255.255.255/32",
    "240.0.0.0/4",
    "255.255.255.255/32",
    "224.0.0.0/3",
];
const SEMANTIC_V6: [&str; 3] = [
    "ff00::/8",
    "ff02::1/128",
    "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff/128",
];
/// Their neighbours, and prefixes that only cover them. The last two have
/// trailing bits that are "irrelevant" (RFC 4271 §4.3): they are 192.0.0.0/2
/// and 128.0.0.0/1.
const UNICAST_V4: [&str; 6] = [
    "223.255.255.0/24",
    "223.255.255.255/32",
    "0.0.0.0/0",
    "198.51.100.0/24",
    "224.0.0.0/2",
    "240.0.0.0/1",
];
const UNICAST_V6: [&str; 4] = ["::/0", "2001:db8:1::/48", "fe00::/7", "ff00::/7"];

struct Fixture {
    state: DaemonState,
    rx: Receivers,
    fib: std::sync::Arc<RecordingFib>,
}

/// A, an internal peer, sends; B, an external one, observes.
fn fixture() -> Fixture {
    let (mut state, mut rx) = make_state(LOCAL_AS, &[(A, LOCAL_AS), (IpAddr::V4(PEER_B), AS_B)]);
    state.set_oracles(FixedOracle, FixedOracle);
    std::sync::Arc::make_mut(&mut state.rib).local_ipv6 = Some("2001:db8::ff".parse().unwrap());
    let fib = with_recording_fib(&mut state);
    let caps = [
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
    ];
    for (peer, kind, asn) in [
        (PEER_B, PeerType::External, AS_B),
        (PEER_A, PeerType::Internal, LOCAL_AS),
    ] {
        state.on_established(IpAddr::V4(peer), peer, kind, asn, 90, &caps, None);
    }
    drain(&mut state, &mut rx);
    Fixture { state, rx, fib }
}

fn n4(p: &str) -> Nlri<Ipv4Addr> {
    p.parse().unwrap()
}
fn n6(p: &str) -> Nlri<Ipv6Addr> {
    p.parse().unwrap()
}

/// One UPDATE announcing `v4` in the NLRI field, `mp_v4` in an
/// `MP_REACH_NLRI` for IPv4, and `v6` in one for IPv6.
fn announce(v4: &[&str], mp_v4: &[&str], v6: &[&str]) -> UpdateMessage {
    let mut attributes = vec![
        PathAttribute::Origin(Origin::Igp),
        PathAttribute::AsPath(AsPath::new()),
        PathAttribute::NextHop(RESOLVABLE_V4),
    ];
    if !mp_v4.is_empty() {
        attributes.push(PathAttribute::MpReachNlri(MpReachNlri {
            afi_safi: AfiSafi::IPV4_UNICAST,
            next_hop: NextHop::V4(RESOLVABLE_V4),
            prefixes: mp_v4.iter().map(|p| Prefix::V4(n4(p))).collect(),
        }));
    }
    if !v6.is_empty() {
        attributes.push(PathAttribute::MpReachNlri(MpReachNlri {
            afi_safi: AfiSafi::IPV6_UNICAST,
            next_hop: NextHop::V6(RESOLVABLE_V6),
            prefixes: v6.iter().map(|p| Prefix::V6(n6(p))).collect(),
        }));
    }
    UpdateMessage {
        withdrawn: vec![],
        attributes,
        announced: v4.iter().map(|p| n4(p)).collect(),
    }
}

/// Runs `f` and returns the ignored-prefix counter for A.
fn counting(f: impl FnOnce()) -> u64 {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    metrics::with_local_recorder(&recorder, f);
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(key, ..)| key.key().name() == "ironbgpd_bgp_nlri_ignored_total")
        .map(|(key, _, _, value)| {
            let labels: BTreeSet<_> = key
                .key()
                .labels()
                .map(|l| (l.key().to_string(), l.value().to_string()))
                .collect();
            let want = [("peer", A.to_string()), ("reason", "semantic".to_string())];
            assert_eq!(labels, want.map(|(k, v)| (k.to_string(), v)).into());
            let DebugValue::Counter(n) = value else {
                panic!("not a counter")
            };
            n
        })
        .sum()
}

/// Every place outside the Adj-RIB-In that a prefix of A's reached.
fn reached(fx: &mut Fixture) -> BTreeSet<(&'static str, String)> {
    let mut out = BTreeSet::new();
    for (n, _) in fx.state.rib.loc_rib.best_routes() {
        out.insert(("loc-rib", n.to_string()));
    }
    for (n, _) in fx.state.rib.loc_rib_v6.best_routes() {
        out.insert(("loc-rib", n.to_string()));
    }
    for c in fx.fib.v4.lock().unwrap().iter() {
        out.insert(("fib", changed(c)));
    }
    for c in fx.fib.v6.lock().unwrap().iter() {
        out.insert(("fib", changed(c)));
    }
    expire_mrai(&mut fx.state);
    for m in sent_to(&mut fx.state, &mut fx.rx, PEER_B) {
        for n in m.announced {
            out.insert(("peer", n.to_string()));
        }
        for a in m.attributes {
            if let PathAttribute::MpReachNlri(r) = a {
                for p in r.prefixes {
                    match p {
                        Prefix::V4(n) => out.insert(("peer", n.to_string())),
                        Prefix::V6(n) => out.insert(("peer", n.to_string())),
                    };
                }
            }
        }
    }
    out
}

fn changed<A: ironbgp_types::IpAddress>(c: &ironbgp_rib::BestPathChange<A>) -> String {
    match c {
        ironbgp_rib::BestPathChange::Announced(n, _)
        | ironbgp_rib::BestPathChange::Withdrawn(n) => n.to_string(),
        ironbgp_rib::BestPathChange::Unchanged => "unchanged".to_string(),
    }
}

fn everywhere(prefixes: &[&str]) -> BTreeSet<(&'static str, String)> {
    ["loc-rib", "fib", "peer"]
        .into_iter()
        .flat_map(|place| prefixes.iter().map(move |p| (place, (*p).to_string())))
        .collect()
}

/// What A's UPDATE of `v4`, `mp_v4` and `v6` did.
struct Outcome {
    fx: Fixture,
    notification: Option<NotificationMessage>,
    counted: u64,
    reached: BTreeSet<(&'static str, String)>,
}

fn outcome(v4: &[&str], mp_v4: &[&str], v6: &[&str]) -> Outcome {
    let mut fx = fixture();
    let mut notification = None;
    let counted = counting(|| {
        notification = fx.state.on_route_update(A, announce(v4, mp_v4, v6));
    });
    let reached = reached(&mut fx);
    Outcome {
        fx,
        notification,
        counted,
        reached,
    }
}

/// Each prefix alone, in each field that can carry it: it reaches nothing, is
/// counted once, and the session is left up.
#[test]
fn a_multicast_or_reserved_prefix_is_ignored_and_counted() {
    for p in SEMANTIC_V4 {
        for (v4, mp_v4) in [(&[p][..], &[][..]), (&[], &[p])] {
            let seen = outcome(v4, mp_v4, &[]);
            assert_eq!(seen.reached, BTreeSet::new(), "{p}");
            assert_eq!(seen.counted, 1, "{p}");
            assert_eq!(seen.notification, None, "{p}");
        }
    }
    for p in SEMANTIC_V6 {
        let seen = outcome(&[], &[], &[p]);
        assert_eq!(seen.reached, BTreeSet::new(), "{p}");
        assert_eq!(seen.counted, 1, "{p}");
        assert_eq!(seen.notification, None, "{p}");
    }
}

/// The prefixes next to the blocks, and those that cover them, are used.
#[test]
fn a_unicast_or_covering_prefix_is_used() {
    for p in UNICAST_V4 {
        let seen = outcome(&[p], &[], &[]);
        assert!(
            seen.reached.iter().any(|(place, _)| *place == "loc-rib"),
            "{p}"
        );
        assert_eq!(seen.counted, 0, "{p}");
    }
    for p in UNICAST_V6 {
        let seen = outcome(&[], &[], &[p]);
        assert!(
            seen.reached.iter().any(|(place, _)| *place == "loc-rib"),
            "{p}"
        );
        assert_eq!(seen.counted, 0, "{p}");
    }
}

/// "The prefix SHOULD be ignored": the others in its UPDATE are not.
#[test]
fn the_other_prefixes_of_the_update_are_used() {
    let seen = outcome(
        &["224.0.0.0/24", "198.51.100.0/24", "240.0.0.0/8"],
        &["233.0.0.0/8", "203.0.113.0/24"],
        &["ff05::/16", "2001:db8:1::/48"],
    );
    assert_eq!(
        seen.reached,
        everywhere(&["198.51.100.0/24", "203.0.113.0/24", "2001:db8:1::/48"])
    );
    assert_eq!(seen.counted, 4);
    assert_eq!(seen.notification, None);
}

/// Re-evaluating the import policy reads the prefix back from the Adj-RIB-In,
/// where §9 has it. It must not become usable there.
fn reached_after_reevaluation() -> BTreeSet<(&'static str, String)> {
    let mut seen = outcome(&["224.0.0.0/24"], &[], &["ff05::/16"]);
    assert_eq!(seen.fx.state.adj_ribs_in[&A].len(), 1);
    assert_eq!(seen.fx.state.adj_ribs_in_v6[&A].len(), 1);
    seen.fx.state.reevaluate_all_import_policies();
    reached(&mut seen.fx)
}

#[test]
fn reevaluation_does_not_bring_an_ignored_prefix_into_use() {
    assert_eq!(reached_after_reevaluation(), BTreeSet::new());
}

/// §6.3's "logged locally": the first names the peer and the prefix. Later
/// ones in the interval are left to a summary, and a new session starts over.
#[test]
fn the_first_ignored_prefix_is_logged_and_the_rest_are_summarised() {
    let (captured, _log) = crate::log_capture::capture(EnvFilter::new("warn"));
    let warnings = || -> Vec<_> {
        captured
            .lines()
            .into_iter()
            .filter(|l| l.message.contains("multicast or reserved"))
            .collect()
    };
    let mut fx = fixture();
    for _ in 0..500 {
        let update = announce(&["224.0.0.0/24", "224.0.1.0/24"], &[], &[]);
        assert_eq!(fx.state.on_route_update(A, update), None);
    }
    let lines = warnings();
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert_eq!(lines[0].level, Level::WARN);
    assert_eq!(lines[0].field("peer"), Some("10.0.0.2"));
    assert_eq!(lines[0].field("prefix"), Some("224.0.0.0/24"));
    assert_eq!(lines[0].field("prefixes"), Some("2"));

    // One more, when the interval has passed: 500 UPDATEs since the first
    // line, of two prefixes each but this one.
    let mut ignored = None;
    IgnoredNlri::add(&mut ignored, AfiSafi::IPV4_UNICAST, &n4("225.0.0.0/8"));
    let later = Instant::now() + SUMMARY_INTERVAL + Duration::from_secs(1);
    ignored
        .unwrap()
        .report(&mut fx.state.ignored_nlri_log, A, later);
    let lines = warnings();
    assert_eq!(lines.len(), 2, "{lines:#?}");
    assert_eq!(lines[1].field("updates"), Some("500"));
    assert_eq!(lines[1].field("prefixes"), Some("999"));
    assert_eq!(lines[1].field("last_prefix"), Some("225.0.0.0/8"));

    let caps = [Capability::MultiProtocol(AfiSafi::IPV4_UNICAST)];
    fx.state
        .on_established(A, PEER_A, PeerType::Internal, LOCAL_AS, 90, &caps, None);
    fx.state
        .on_route_update(A, announce(&["224.0.0.0/24"], &[], &[]));
    assert_eq!(warnings().len(), 3);
}

/// Each mutant breaks the check that guards it.
#[test]
fn negative_controls_fail_their_checks() {
    {
        // As before #529.
        let _m = activate(Mutant::SemanticNlriAccepted);
        let seen = outcome(&["224.0.0.0/24"], &[], &["ff00::/8"]);
        assert_eq!(seen.reached, everywhere(&["224.0.0.0/24", "ff00::/8"]));
        assert_eq!(seen.counted, 0);
    }
    {
        let _m = activate(Mutant::IgnoredNlriNotRechecked);
        let after = reached_after_reevaluation();
        assert!(after.contains(&("loc-rib", "224.0.0.0/24".to_string())));
        assert!(after.contains(&("loc-rib", "ff05::/16".to_string())));
    }
    {
        let _m = activate(Mutant::IgnoredNlriUncounted);
        assert_eq!(outcome(&["224.0.0.0/24"], &[], &[]).counted, 0);
    }
}
