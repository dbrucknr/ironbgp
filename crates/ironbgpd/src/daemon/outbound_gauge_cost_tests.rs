// daemon/outbound_gauge_cost_tests.rs — a session's outbound gauges are
// registered once, not at every turn of the pump (#509).
//
// After every turn it gives a session, the pump publishes what the session is
// still owed and where its table walk is (`pump::publish`): four gauges per
// address family, eight series per session. By name, each publish formatted
// the peer's address and looked the eight series up in the recorder's
// registry; at a 1M-route origination to one peer that was about 4 % of the
// daemon's instructions (the profile is in the PR). The series are the
// session's, so the design needs them looked up once, when the session
// starts (`metrics::OutboundGauges`), and a publish is eight atomic stores.
//
// Hence the bound: registrations of the four outbound gauge names for one
// session are **eight**, at its start, and **none** during a load, however
// many turns it is given. The
// count side of the hold budget (`HoldLimits`, time out of reach) and a small
// UPDATE channel make the turns many and deterministic. The values must be
// what they were by name: after every turn, each family's pending gauge is
// the queue's pending count, and at the end everything reads 0.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Mutex;
use std::time::Duration;

use ironbgp_rib::RouteBuilder;
use ironbgp_types::{AsPath, NextHop, Nlri, Origin, PeerType};
use metrics::{Counter, Gauge, Histogram, Key, KeyName, Metadata, Recorder, SharedString, Unit};
use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};
use tokio::sync::mpsc;

use super::DaemonState;
use super::mutants::{self, Mutant};
use super::outbound_queue::HoldLimits;
use super::pump::published;
use crate::config;

const LOCAL_AS: u32 = 65001;
const LOCAL_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
const PEER: Ipv4Addr = Ipv4Addr::new(10, 0, 1, 1);
const ROUTES: u32 = 20_000;
/// The count side of a hold's budget: twenty holds' worth of routes.
const BUDGET: usize = 1_000;

const NAMES: [&str; 4] = [
    "ironbgpd_bgp_outbound_pending_prefixes",
    "ironbgpd_bgp_outbound_oldest_pending_seconds",
    "ironbgpd_bgp_outbound_walk_prefixes_walked",
    "ironbgpd_bgp_outbound_walk_prefixes_remaining",
];

/// A `DebuggingRecorder` that also counts the gauges registered by name.
struct Counting {
    inner: DebuggingRecorder,
    gauges: Mutex<BTreeMap<String, usize>>,
}

impl Recorder for Counting {
    fn describe_counter(&self, key: KeyName, unit: Option<Unit>, text: SharedString) {
        self.inner.describe_counter(key, unit, text);
    }
    fn describe_gauge(&self, key: KeyName, unit: Option<Unit>, text: SharedString) {
        self.inner.describe_gauge(key, unit, text);
    }
    fn describe_histogram(&self, key: KeyName, unit: Option<Unit>, text: SharedString) {
        self.inner.describe_histogram(key, unit, text);
    }
    fn register_counter(&self, key: &Key, metadata: &Metadata<'_>) -> Counter {
        self.inner.register_counter(key, metadata)
    }
    fn register_gauge(&self, key: &Key, metadata: &Metadata<'_>) -> Gauge {
        *self
            .gauges
            .lock()
            .unwrap()
            .entry(key.name().to_owned())
            .or_default() += 1;
        self.inner.register_gauge(key, metadata)
    }
    fn register_histogram(&self, key: &Key, metadata: &Metadata<'_>) -> Histogram {
        self.inner.register_histogram(key, metadata)
    }
}

impl Counting {
    fn registrations(&self) -> usize {
        let gauges = self.gauges.lock().unwrap();
        NAMES
            .iter()
            .map(|n| gauges.get(*n).copied().unwrap_or(0))
            .sum()
    }
}

/// The value of `name{peer, afi}`.
fn gauge(snapshotter: &Snapshotter, name: &str, afi: &str) -> Option<f64> {
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .find(|(key, ..)| {
            let key = key.key();
            key.name() == name
                && key.labels().any(|l| l.key() == "afi" && l.value() == afi)
                && key
                    .labels()
                    .any(|l| l.key() == "peer" && l.value() == PEER.to_string())
        })
        .map(|(.., value)| match value {
            DebugValue::Gauge(v) => v.into_inner(),
            other => panic!("{name} is not a gauge: {other:?}"),
        })
}

fn route(i: u32) -> ironbgp_rib::Route<Ipv4Addr> {
    RouteBuilder::new(
        Nlri::new(Ipv4Addr::from(0x0b00_0000 + (i << 8)), 24).unwrap(),
        Origin::Igp,
        AsPath::from_sequence(vec![]),
    )
    .next_hop(NextHop::V4(Ipv4Addr::new(192, 0, 2, 1)))
    .peer_type(PeerType::Local)
    .build()
}

/// One iBGP session, Established over an empty table, with an UPDATE channel
/// of 4: the pump stops for room often.
fn session() -> (
    DaemonState,
    mpsc::Receiver<ironbgp_session::message::UpdateMessage>,
) {
    let mut toml = format!("[daemon]\nlocal_as = {LOCAL_AS}\nbgp_id = \"{LOCAL_ID}\"\n");
    write!(
        toml,
        "[[peers]]\naddress = \"{PEER}\"\nremote_as = {LOCAL_AS}\n\
         import_default = \"accept\"\nexport_default = \"accept\"\n"
    )
    .unwrap();
    let cfg: config::Config = toml::from_str(&toml).unwrap();
    let (tx, rx) = mpsc::channel(4);
    let mut state = DaemonState::new(
        LOCAL_AS,
        LOCAL_ID,
        None,
        None,
        None,
        &cfg.peers,
        HashMap::from([(IpAddr::V4(PEER), tx)]),
        vec![],
    );
    state.hold_limits = HoldLimits {
        prefixes: BUDGET,
        time: Duration::from_secs(3_600),
    };
    state.on_established(
        IpAddr::V4(PEER),
        PEER,
        PeerType::Internal,
        LOCAL_AS,
        90,
        &[],
        None,
    );
    (state, rx)
}

/// For a load of [`ROUTES`] through one session, checking the gauges' values
/// after every turn: `(registrations when the session starts, registrations
/// during the load, publishes during the load)`.
fn load() -> (usize, usize, usize) {
    let recorder = Counting {
        inner: DebuggingRecorder::new(),
        gauges: Mutex::new(BTreeMap::new()),
    };
    let snapshotter = recorder.inner.snapshotter();
    let mut at_start = 0;
    metrics::with_local_recorder(&recorder, || {
        let (mut state, mut rx) = session();
        at_start = recorder.registrations();
        published::take();
        state.originate_routes((0..ROUTES).map(route).collect());
        let mut received = 0;
        for _ in 0..100_000 {
            while let Ok(update) = rx.try_recv() {
                received += update.announced.len();
            }
            let queue = &state.outbound[&IpAddr::V4(PEER)];
            #[allow(clippy::cast_precision_loss)]
            let pending = (queue.v4.pending() as f64, queue.v6.pending() as f64);
            assert_eq!(
                (
                    gauge(&snapshotter, NAMES[0], "ipv4"),
                    gauge(&snapshotter, NAMES[0], "ipv6"),
                ),
                (Some(pending.0), Some(pending.1)),
                "the pending gauges after a turn"
            );
            let requests = state.room.take();
            if requests.is_empty() && received == ROUTES as usize {
                break;
            }
            for request in requests {
                state.on_room(request.peer, request.generation);
            }
        }
        assert_eq!(received, ROUTES as usize, "every route reaches the peer");
        for name in NAMES {
            for afi in ["ipv4", "ipv6"] {
                assert_eq!(gauge(&snapshotter, name, afi), Some(0.0), "{name} {afi}");
            }
        }
        // The session ends: its series read 0 (none is left at a stale value).
        state.end_peer_queue(IpAddr::V4(PEER));
        for name in NAMES {
            for afi in ["ipv4", "ipv6"] {
                assert_eq!(
                    gauge(&snapshotter, name, afi),
                    Some(0.0),
                    "ended: {name} {afi}"
                );
            }
        }
    });
    let publishes = published::take();
    (at_start, recorder.registrations() - at_start, publishes)
}

#[test]
fn a_sessions_outbound_gauges_are_registered_once_however_many_turns_it_has() {
    let (at_start, during, publishes) = load();
    // Precondition: the bound is tested past one turn, by a wide margin.
    assert!(
        publishes >= ROUTES as usize / BUDGET,
        "{publishes} publishes"
    );
    assert_eq!((at_start, during), (8, 0), "over {publishes} publishes");
}

/// Negative control: by name at every publish (`Mutant::OutboundGaugesByName`,
/// as before #509), each publish registers all eight series again.
#[test]
fn the_gauge_registration_count_fails_when_gauges_are_set_by_name() {
    let _mutant = mutants::activate(Mutant::OutboundGaugesByName);
    let (at_start, during, publishes) = load();
    assert!(publishes >= ROUTES as usize / BUDGET);
    assert!(at_start >= 8, "{at_start}");
    // Every publish of the load registers the eight series again.
    assert_eq!(during, 8 * publishes);
}

/// A session that ends owing routes leaves its series at 0, through the
/// handles as it did by name.
#[test]
fn a_session_that_ends_owing_routes_leaves_its_gauges_at_zero() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    metrics::with_local_recorder(&recorder, || {
        let (mut state, _rx) = session();
        state.originate_routes((0..ROUTES).map(route).collect());
        let owed = gauge(&snapshotter, NAMES[0], "ipv4");
        assert!(owed.is_some_and(|n| n > 0.0), "precondition: {owed:?} owed");
        state.end_peer_queue(IpAddr::V4(PEER));
        for name in NAMES {
            for afi in ["ipv4", "ipv6"] {
                assert_eq!(gauge(&snapshotter, name, afi), Some(0.0), "{name} {afi}");
            }
        }
    });
}
