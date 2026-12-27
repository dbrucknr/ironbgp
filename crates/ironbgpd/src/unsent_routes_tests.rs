//! Issue #651: routes the send path keeps from a peer are each counted, and
//! write one line at once and one a minute, however many there are. Driven
//! through the pipeline itself (`propagate_prefix`, `pack_updates`).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::{Duration, Instant};

use ironbgp_policy::{DefaultAction, Policy};
use ironbgp_rib::next_hop::NextHopTreatment;
use ironbgp_rib::oracle::AlwaysReachable;
use ironbgp_rib::{AdjRibOut, LocRib, PeerId, Route, RouteBuilder};
use ironbgp_types::{AsPath, AsPathSegment, Asn, Community, IpAddress, NextHop, Nlri};
use ironbgp_types::{Origin, PeerType};
use metrics_util::debugging::{DebugValue, DebuggingRecorder};
use tracing::Level;
use tracing_subscriber::EnvFilter;

use super::{Detail, Reason, SUMMARY_INTERVAL, Unsent, log_due};
use crate::daemon::mutants::{Mutant, activate};
use crate::log_capture::{Captured, Line, capture};
use crate::outbound::{self, PrefixDecision, PrefixDecisionV6};

const LOCAL_AS: u32 = 65001;
const OURS: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
const A: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
const B: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 3);
const FLOOD: u16 = 1000;

fn prefix(i: u16) -> Nlri<Ipv4Addr> {
    let [high, low] = i.to_be_bytes();
    Nlri::new(Ipv4Addr::new(20, high, low, 0), 24).unwrap()
}

/// What `f` adds to `ironbgpd_bgp_routes_not_sent_total`, by peer, family and
/// reason.
fn counting(f: impl FnOnce()) -> BTreeMap<[String; 3], u64> {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    metrics::with_local_recorder(&recorder, f);
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter(|(key, ..)| key.key().name() == "ironbgpd_bgp_routes_not_sent_total")
        .map(|(key, _, _, value)| {
            let labels: BTreeMap<_, _> = key.key().labels().map(|l| (l.key(), l.value())).collect();
            assert_eq!(labels.len(), 3, "{labels:?}");
            let DebugValue::Counter(n) = value else {
                panic!("not a counter")
            };
            (["peer", "afi", "reason"].map(|l| labels[l].to_owned()), n)
        })
        .collect()
}

fn counted(peer: Ipv4Addr, reason: &str, n: u64) -> ([String; 3], u64) {
    ([peer.to_string(), "ipv4".to_owned(), reason.to_owned()], n)
}

fn lines(captured: &Captured) -> Vec<Line> {
    let mut lines = captured.lines();
    lines.retain(|l| l.level <= Level::WARN);
    lines
}

/// A way to have a route kept from an iBGP peer.
#[derive(Clone, Copy, Debug)]
enum Fault {
    AsZero,
    AsSet,
    PeersOwnAddress,
    NextHopRequired,
    OriginatorUnknown,
}

impl Fault {
    fn route<T: IpAddress>(self, nlri: Nlri<T>, to: Ipv4Addr) -> Route<T> {
        let path = match self {
            Self::AsZero => AsPath::from_sequence(vec![Asn::new(64496), Asn::ZERO]),
            Self::AsSet => AsPath::from_segments(vec![AsPathSegment::Set(vec![Asn::new(64496)])]),
            _ => AsPath::new(),
        };
        let (peer_type, next_hop) = match self {
            Self::AsZero | Self::AsSet => (PeerType::External, Ipv4Addr::new(192, 0, 2, 1)),
            Self::PeersOwnAddress => (PeerType::Local, to),
            Self::NextHopRequired => (PeerType::Local, Ipv4Addr::new(192, 0, 2, 1)),
            Self::OriginatorUnknown => (PeerType::Internal, Ipv4Addr::new(192, 0, 2, 1)),
        };
        let mut route = RouteBuilder::new(nlri, Origin::Igp, path)
            .next_hop(NextHop::V4(next_hop))
            .peer_type(peer_type)
            .build();
        if matches!(self, Self::NextHopRequired) {
            route.rare_mut().next_hop_required = true;
        }
        route
    }

    /// Decides, and applies, what `to` is sent for `prefixes` such routes.
    fn flood(self, to: Ipv4Addr, prefixes: u16) {
        let peer = PeerId::from(to);
        let mut adj_rib_out = match self {
            Self::OriginatorUnknown => AdjRibOut::new_reflecting(peer, PeerType::Internal, 7),
            _ => AdjRibOut::new(peer, PeerType::Internal),
        };
        let mut loc_rib = LocRib::new();
        for i in 0..prefixes {
            let source = PeerId::from(Ipv4Addr::new(10, 0, 0, 9));
            loc_rib.insert(source, self.route(prefix(i), to), &AlwaysReachable);
            let decision = outbound::propagate_prefix(
                prefix(i),
                &loc_rib,
                &mut adj_rib_out,
                &HashSet::from([to.into()]),
                &Policy::new(DefaultAction::Accept),
                PeerType::Internal,
                LOCAL_AS,
                LOCAL_AS,
                &BTreeSet::new(),
                (!matches!(self, Self::PeersOwnAddress)).then_some(OURS),
                NextHopTreatment::from(matches!(self, Self::NextHopRequired)),
                false,
            );
            assert!(
                matches!(decision, PrefixDecision::NoChange(n) if n == prefix(i)),
                "{self:?}"
            );
        }
        assert_eq!(adj_rib_out.len(), 0, "{self:?}");
    }
}

/// Of a thousand routes kept back for one reason: every one is counted, the
/// first is named at once with what is wrong with it, and the summary has the
/// others.
#[test]
fn a_flood_for_any_reason_is_one_line_and_one_summary() {
    let cases = [
        (
            Fault::AsZero,
            "as_zero",
            Level::WARN,
            "RFC 7607",
            Some(("as_path", "64496 0")),
        ),
        (
            Fault::AsSet,
            "as_set",
            Level::WARN,
            "RFC 9774",
            Some(("as_path", "{64496}")),
        ),
        (
            Fault::PeersOwnAddress,
            "peers_own_address",
            Level::WARN,
            "NEXT_HOP is the peer's own address",
            None,
        ),
        (
            Fault::NextHopRequired,
            "next_hop_required",
            Level::WARN,
            "originated with a required NEXT_HOP",
            Some(("instead", "Some(V4(10.0.0.1))")),
        ),
        (
            Fault::OriginatorUnknown,
            "originator_unknown",
            Level::ERROR,
            "BGP Identifier is unknown",
            None,
        ),
    ];
    for (fault, reason, level, says, cause) in cases {
        let (captured, _guard) = capture(EnvFilter::new("warn"));
        let count = counting(|| fault.flood(A, FLOOD));
        assert_eq!(count, [counted(A, reason, FLOOD.into())].into());

        let first = lines(&captured);
        assert_eq!(first.len(), 1, "{first:#?}");
        let first = &first[0];
        assert_eq!(first.level, level);
        assert!(first.message.contains(says), "{first:#?}");
        assert_eq!(first.field("peer"), Some("10.0.0.2"));
        assert_eq!(first.field("afi"), Some("ipv4"));
        assert_eq!(first.field("reason"), Some(reason));
        assert_eq!(first.field("prefix"), Some("20.0.0.0/24"));
        assert_eq!(first.field("routes"), Some("1"));
        if let Some((field, value)) = cause {
            assert_eq!(first.field(field), Some(value));
        }

        let now = Instant::now();
        log_due(now);
        assert_eq!(lines(&captured).len(), 1, "within the minute");
        log_due(now + SUMMARY_INTERVAL);
        let all = lines(&captured);
        assert_eq!(all.len(), 2, "{all:#?}");
        assert_eq!(all[1].level, level);
        assert_eq!(all[1].field("peer"), Some("10.0.0.2"));
        assert_eq!(all[1].field("reason"), Some(reason));
        // With the first, what the metric has.
        assert_eq!(all[1].field("routes"), Some("999"));
        // A quiet minute, and nothing is kept.
        log_due(now + 2 * SUMMARY_INTERVAL);
        log_due(now + 3 * SUMMARY_INTERVAL);
        assert_eq!(lines(&captured).len(), 2);
    }
}

/// One peer's flood, or one reason's, does not hide another's first route.
#[test]
fn another_peer_or_reason_has_its_own_first_line() {
    let (captured, _guard) = capture(EnvFilter::new("warn"));
    let count = counting(|| {
        Fault::AsZero.flood(A, FLOOD);
        Fault::AsZero.flood(B, 1);
        Fault::PeersOwnAddress.flood(A, 1);
    });
    let expected = [
        counted(A, "as_zero", 1000),
        counted(B, "as_zero", 1),
        counted(A, "peers_own_address", 1),
    ];
    assert_eq!(count, expected.into());
    let lines = lines(&captured);
    let told: Vec<_> = lines
        .iter()
        .map(|l| (l.field("peer").unwrap(), l.field("reason").unwrap()))
        .collect();
    assert_eq!(
        told,
        [
            ("10.0.0.2", "as_zero"),
            ("10.0.0.3", "as_zero"),
            ("10.0.0.2", "peers_own_address"),
        ]
    );
}

/// RFC 4271 §9.2: routes too large for one UPDATE, reported by each batch, of
/// both families: every route is counted, not every batch.
#[test]
fn routes_too_large_are_counted_by_route_and_not_by_batch() {
    fn large<T: IpAddress>(nlri: Nlri<T>, next_hop: NextHop) -> Route<T> {
        let route = RouteBuilder::new(nlri, Origin::Igp, AsPath::new()).next_hop(next_hop);
        (0..1100u32)
            .fold(route, |route, c| route.community(Community::new(c)))
            .build()
    }
    let v6: Nlri<Ipv6Addr> = "2001:db8::/32".parse().unwrap();
    let (captured, _guard) = capture(EnvFilter::new("warn"));
    let count = counting(|| {
        for batch in 0..20 {
            let decisions = (0..3)
                .map(|i| large(prefix(batch * 3 + i), NextHop::V4(OURS)))
                .map(PrefixDecision::Announce)
                .collect();
            let packed =
                outbound::pack_updates(A.into(), decisions, 4096, PeerType::External, true, None);
            assert_eq!(packed.withheld.0.len(), 3);
        }
        let route = large(v6, NextHop::V6("2001:db8::1".parse().unwrap()));
        let decisions = vec![PrefixDecisionV6::Announce(route)];
        outbound::pack_updates_v6(A.into(), decisions, 4096, PeerType::External, true, None);
    });
    let mut expected = BTreeMap::from([counted(A, "too_large", 60)]);
    expected.insert(["10.0.0.2", "ipv6", "too_large"].map(str::to_owned), 1);
    assert_eq!(count, expected);
    log_due(Instant::now() + SUMMARY_INTERVAL);
    let lines = lines(&captured);
    assert_eq!(lines.len(), 3, "{lines:#?}");
    assert_eq!(lines[0].field("max_len"), Some("4096"));
    assert_eq!(lines[0].field("routes"), Some("3"));
    assert_eq!(lines[0].field("prefix"), Some("20.0.0.0/24"));
    assert_eq!(lines[1].field("afi"), Some("ipv6"));
    assert_eq!(lines[2].field("routes"), Some("57"));
}

/// The verdict only read, as the export readback and an `EXACT` origination
/// do, is neither counted nor logged.
#[test]
fn a_verdict_that_is_only_read_leaves_no_trace() {
    let (captured, _guard) = capture(EnvFilter::new("debug"));
    let mut loc_rib = LocRib::new();
    let route = Fault::AsZero.route(prefix(0), A);
    loc_rib.insert(PeerId::from(B), route, &AlwaysReachable);
    let count = counting(|| {
        let verdict = outbound::export_verdict_v4(
            prefix(0),
            &loc_rib,
            &AdjRibOut::new(PeerId::from(A), PeerType::Internal),
            &HashSet::new(),
            &Policy::new(DefaultAction::Accept),
            PeerType::Internal,
            LOCAL_AS,
            LOCAL_AS,
            &BTreeSet::new(),
            Some(OURS),
            NextHopTreatment::from(false),
            false,
        );
        assert!(matches!(verdict, outbound::Verdict::Withheld(_)));
    });
    assert_eq!(count, BTreeMap::new());
    assert_eq!(captured.lines().len(), 0);
}

fn at(now: Instant) {
    Unsent {
        peer: IpAddr::V4(A),
        afi: "ipv4",
        reason: Reason::PeersOwnAddress,
        routes: 1,
        prefix: &prefix(0),
        detail: Detail::None,
    }
    .report_at(now);
}

/// A flood that goes on has its summary each minute from the routes
/// themselves.
#[test]
fn a_flood_that_goes_on_is_summarised_once_a_minute() {
    let (captured, _guard) = capture(EnvFilter::new("warn"));
    let start = Instant::now();
    for second in 0..=180 {
        at(start + Duration::from_secs(second));
    }
    let lines = lines(&captured);
    let routes: Vec<_> = lines.iter().map(|l| l.field("routes").unwrap()).collect();
    assert_eq!(routes, ["1", "60", "60", "60"]);
}

/// DEBUG has every route, once.
#[test]
fn debug_names_every_route() {
    let (captured, _guard) = capture(EnvFilter::new("ironbgpd::unsent_routes=debug"));
    Fault::AsZero.flood(A, 20);
    let named: BTreeSet<_> = captured
        .lines()
        .iter()
        .map(|l| l.field("prefix").unwrap().to_owned())
        .collect();
    assert_eq!(named, (0..20).map(|i| prefix(i).to_string()).collect());
    assert_eq!(captured.lines().len(), 20);
}

/// Each mutant breaks the check that guards it, and only that.
#[test]
fn negative_controls_fail_their_checks() {
    let run = |mutant| {
        let _mutant = activate(mutant);
        let (captured, _guard) = capture(EnvFilter::new("warn"));
        let count = counting(|| Fault::AsZero.flood(A, FLOOD));
        (lines(&captured).len(), count)
    };
    let count = [counted(A, "as_zero", 1000)].into();
    assert_eq!(run(Mutant::LinesUnbounded), (1000, count));
    assert_eq!(run(Mutant::UnsentUncounted), (1, BTreeMap::new()));
}
