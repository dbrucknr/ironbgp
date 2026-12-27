//! What a station is sent of the Loc-RIB.
//!
//! The oracle is a model of the table that each test keeps from its own
//! writes, prefix to next hop, with a next hop that no other write uses. The
//! station's side applies the UPDATEs as RFC 4271 §3.1 says a receiver does,
//! and must end with exactly the model.

use std::{
    collections::{BTreeMap, HashMap},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use bytes::Bytes;
use ironbgp_bmp::message::{BmpMessage, PeerType as BmpPeerType};
use ironbgp_rib::{Route, RouteBuilder};
use ironbgp_session::message::{BgpMessage, Capability, PathAttribute, Prefix, UpdateMessage};
use ironbgp_types::{AfiSafi, AsPath, IpAddress, LargeCommunity, NextHop, Nlri, Origin, PeerType};
use metrics_util::debugging::{DebugValue, DebuggingRecorder};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::RwLock,
};

use super::{
    Stations,
    loc_rib::{Feed, Speaker},
    station::{Ended, Station, Timing},
};
use crate::{
    DaemonState,
    config::{BmpStationConfig, BmpView},
};

/// Several chunks.
const TABLE_V4: u32 = 5_000;
const TABLE_V6: u32 = 2_500;
/// Octets a connection holds: far less than the dump, so that the writer waits
/// for the reader.
const PIPE: usize = 1_024;
const STATION: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 9));
const ROUTER_ID: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);

fn v4(i: u32) -> Nlri<Ipv4Addr> {
    Nlri::new(Ipv4Addr::from(0x0a00_0000 + i), 32).unwrap()
}

fn v6(i: u32) -> Nlri<Ipv6Addr> {
    Nlri::new(Ipv6Addr::from(0x2001_0db8_u128 << 96 | u128::from(i)), 128).unwrap()
}

fn hop_v4(version: u32) -> Ipv4Addr {
    Ipv4Addr::from(0xc612_0000 + version)
}

fn hop_v6(version: u32) -> Ipv6Addr {
    Ipv6Addr::from(0x2001_0db8_ffff_u128 << 80 | u128::from(version))
}

fn builder_v4(i: u32) -> RouteBuilder<Ipv4Addr> {
    RouteBuilder::new(v4(i), Origin::Igp, AsPath::from_sequence(vec![])).peer_type(PeerType::Local)
}

fn builder_v6(i: u32) -> RouteBuilder<Ipv6Addr> {
    RouteBuilder::new(v6(i), Origin::Igp, AsPath::from_sequence(vec![])).peer_type(PeerType::Local)
}

fn route_v4(i: u32, version: u32) -> Route<Ipv4Addr> {
    builder_v4(i).next_hop(NextHop::V4(hop_v4(version))).build()
}

fn route_v6(i: u32, version: u32) -> Route<Ipv6Addr> {
    builder_v6(i).next_hop(NextHop::V6(hop_v6(version))).build()
}

type Table = BTreeMap<String, String>;

struct Daemon {
    state: Arc<RwLock<DaemonState>>,
    model: Table,
    version: u32,
}

impl Daemon {
    fn new(routes_v4: u32, routes_v6: u32) -> Self {
        let mut s = DaemonState::new(
            65001,
            ROUTER_ID,
            None,
            None,
            None,
            &[],
            HashMap::<IpAddr, _>::new(),
            vec![],
        );
        s.originate_routes((0..routes_v4).map(|i| route_v4(i, 0)).collect());
        s.originate_routes_v6((0..routes_v6).map(|i| route_v6(i, 0)).collect());
        let model_v4 = (0..routes_v4).map(|i| (v4(i).to_string(), hop_v4(0).to_string()));
        let model_v6 = (0..routes_v6).map(|i| (v6(i).to_string(), hop_v6(0).to_string()));
        Self {
            state: Arc::new(RwLock::new(s)),
            model: model_v4.chain(model_v6).collect(),
            version: 0,
        }
    }

    fn speaker(&self) -> Speaker {
        Speaker {
            state: Arc::downgrade(&self.state),
            local_as: 65001,
            router_id: ROUTER_ID,
        }
    }

    async fn feed(&self) -> Feed {
        Feed::subscribe(&self.speaker(), STATION, metrics::Gauge::noop())
            .await
            .expect("the daemon runs")
    }

    async fn announce(&mut self, i: u32) {
        self.version += 1;
        let mut s = self.state.write().await;
        s.originate_route(route_v4(i, self.version));
        s.originate_route_v6(route_v6(i, self.version));
        self.model
            .insert(v4(i).to_string(), hop_v4(self.version).to_string());
        self.model
            .insert(v6(i).to_string(), hop_v6(self.version).to_string());
    }

    async fn withdraw(&mut self, i: u32) {
        let mut s = self.state.write().await;
        s.withdraw_originated_route(v4(i));
        s.withdraw_originated_route_v6(v6(i));
        self.model.remove(&v4(i).to_string());
        self.model.remove(&v6(i).to_string());
    }
}

/// The UPDATE of a Route Monitoring message, and the time its header gives.
/// The rest of the header is checked here: RFC 9069 §5.1.
fn monitored(message: &[u8]) -> (UpdateMessage, Option<SystemTime>) {
    let Ok(BmpMessage::RouteMonitoring { peer, .. }) = BmpMessage::decode(message) else {
        panic!("not Route Monitoring: {message:?}");
    };
    assert_eq!(peer.peer_type, BmpPeerType::LocRib);
    // Flags, distinguisher and address, after the 6-octet common header.
    assert_eq!(message[7..32], [0; 25]);
    assert_eq!((peer.peer_as, peer.bgp_id), (65001, ROUTER_ID));
    // The UPDATE follows the 42-octet per-peer header.
    let Ok(BgpMessage::Update(update)) = BgpMessage::decode(&message[48..]) else {
        panic!("no UPDATE in {message:?}");
    };
    let since_epoch = Duration::new(
        u64::from(peer.timestamp_secs),
        peer.timestamp_micros * 1_000,
    );
    // RFC 7854 §4.2: "If zero, the time is unavailable."
    let time = (!since_epoch.is_zero()).then(|| SystemTime::UNIX_EPOCH + since_epoch);
    (update, time)
}

/// What a station that applies every UPDATE holds.
#[derive(Default)]
struct Reader {
    table: Table,
    /// End-of-RIBs read, of IPv4 and of IPv6.
    ended: (u32, u32),
    times: Vec<Option<SystemTime>>,
}

impl Reader {
    fn read(&mut self, message: &[u8]) {
        let (update, time) = monitored(message);
        self.times.push(time);
        if update == crate::outbound::eor_ipv4() {
            self.ended.0 += 1;
            return;
        }
        if update == crate::outbound::eor_ipv6() {
            self.ended.1 += 1;
            return;
        }
        for nlri in &update.withdrawn {
            self.withdraw(&nlri.to_string());
        }
        for attribute in &update.attributes {
            match attribute {
                PathAttribute::MpReachNlri(reach) => {
                    let NextHop::V6(hop) = reach.next_hop else {
                        panic!("{reach:?}");
                    };
                    for prefix in &reach.prefixes {
                        let Prefix::V6(nlri) = prefix else {
                            panic!("{prefix:?}");
                        };
                        self.table.insert(nlri.to_string(), hop.to_string());
                    }
                }
                PathAttribute::MpUnreachNlri(unreach) => {
                    for prefix in &unreach.prefixes {
                        let Prefix::V6(nlri) = prefix else {
                            panic!("{prefix:?}");
                        };
                        self.withdraw(&nlri.to_string());
                    }
                }
                _ => {}
            }
        }
        for nlri in &update.announced {
            let hop = update.attributes.iter().find_map(|a| match a {
                PathAttribute::NextHop(hop) => Some(hop.to_string()),
                _ => None,
            });
            self.table
                .insert(nlri.to_string(), hop.expect("a NEXT_HOP"));
        }
    }

    /// Only what the station was given is withdrawn.
    fn withdraw(&mut self, nlri: &str) {
        assert!(self.table.remove(nlri).is_some(), "{nlri} was not held");
    }

    /// Reads until nothing is owed.
    async fn drain(&mut self, feed: &mut Feed) {
        while let Some(message) = feed.next().await {
            self.read(&message);
        }
    }
}

// ── The peer ─────────────────────────────────────────────────────────────────

/// RFC 9069 §5.2: "Capabilities MUST include the 4-octet ASN and all necessary
/// capabilities to represent the Loc-RIB Route Monitoring messages", in a sent
/// OPEN that the received one repeats, and the name is "global".
#[tokio::test]
async fn the_loc_rib_peer_has_the_capabilities_its_routes_use() {
    for (local_as, two_octets) in [(65001, 65001), (4_200_000_000, 23456)] {
        let speaker = Speaker {
            local_as,
            ..Daemon::new(0, 0).speaker()
        };
        let Ok(BmpMessage::PeerUp(up)) = BmpMessage::decode(&speaker.loc_rib_up()) else {
            panic!("not a Peer Up");
        };
        assert_eq!(up.peer.peer_type, BmpPeerType::LocRib);
        assert_eq!((up.peer.peer_as, up.peer.bgp_id), (local_as, ROUTER_ID));
        assert_eq!(up.table_names(), ["global"]);
        assert_eq!(up.sent_open, up.received_open);
        assert_eq!(up.sent_open.my_as, two_octets);
        assert_eq!(
            up.sent_open.capabilities,
            [
                Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
                Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
                Capability::FourByteAsn(local_as),
                Capability::ExtendedMessage,
            ]
        );
    }
}

// ── The dump ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_dump_is_the_table_once_then_one_end_of_rib_for_each_family() {
    for (routes_v4, routes_v6) in [(TABLE_V4, TABLE_V6), (0, 3), (0, 0), (2_048, 2_048)] {
        let daemon = Daemon::new(routes_v4, routes_v6);
        let mut feed = daemon.feed().await;
        let mut reader = Reader::default();
        while let Some(message) = feed.next().await {
            // The caller has not written this one yet.
            assert!(!feed.is_complete());
            reader.read(&message);
        }
        assert_eq!(reader.table, daemon.model);
        assert_eq!(reader.ended, (1, 1));
        assert!(feed.is_complete());
        // When each was installed is not kept (ADR-121, decision 12).
        assert!(reader.times.iter().all(Option::is_none));
        assert!(feed.next().await.is_none(), "and nothing is said twice");
    }
}

/// ADR-121, decision 6: a prefix changed while the dump is under way is
/// reported before the End-of-RIB, in its latest state, on either side of the
/// walk; one changed after the walk's end does not have to be.
#[tokio::test]
async fn end_of_rib_comes_after_everything_there_was_and_what_changed_meanwhile() {
    let mut daemon = Daemon::new(TABLE_V4, TABLE_V6);
    let mut feed = daemon.feed().await;
    let mut reader = Reader::default();
    // One message: the walk is past the first chunk and no further.
    reader.read(&feed.next().await.unwrap());
    // Behind the walk, ahead of it, and past its end.
    daemon.announce(1).await;
    daemon.withdraw(2).await;
    daemon.announce(TABLE_V6 - 1).await;
    daemon.withdraw(TABLE_V6 - 2).await;
    daemon.announce(TABLE_V4 + 7).await;
    // Came and went unseen.
    daemon.announce(TABLE_V4 + 8).await;
    daemon.withdraw(TABLE_V4 + 8).await;
    let expected = daemon.model.clone();
    let family = |table: &Table, v6: bool| -> Table {
        let keep = |(k, _): &(&String, &String)| k.contains(':') == v6;
        table
            .iter()
            .filter(keep)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    };
    let mut at_end = (None, None);
    while at_end.0.is_none() || at_end.1.is_none() {
        reader.read(&feed.next().await.expect("End-of-RIB comes"));
        if reader.ended.0 == 1 && at_end.0.is_none() {
            at_end.0 = Some(family(&reader.table, false));
        }
        if reader.ended.1 == 1 && at_end.1.is_none() {
            at_end.1 = Some(family(&reader.table, true));
        }
    }
    assert_eq!(at_end.0.unwrap(), family(&expected, false));
    assert_eq!(at_end.1.unwrap(), family(&expected, true));
    reader.drain(&mut feed).await;
    assert_eq!(reader.table, expected);
    assert_eq!(reader.ended, (1, 1));
}

/// Changes that never stop don't keep the dump from being complete: here more
/// than one chunk of them is made for every message read.
#[tokio::test]
async fn end_of_rib_comes_under_endless_change() {
    let mut daemon = Daemon::new(TABLE_V4, 10);
    let mut feed = daemon.feed().await;
    let mut reader = Reader::default();
    let mut next = 0;
    // The table is a few chunks; each round reads one message of it, or of
    // what was marked before the walk ended.
    for _ in 0..200 {
        {
            let mut s = daemon.state.write().await;
            daemon.version += 1;
            let changed = (0..3_000).map(|i| (next + i) % TABLE_V4);
            s.originate_routes(changed.map(|i| route_v4(i, daemon.version)).collect());
            next += 3_000;
        }
        reader.read(&feed.next().await.expect("there is always more"));
        if reader.ended == (1, 1) {
            return;
        }
    }
    panic!("no End-of-RIB: {:?}", reader.ended);
}

// ── Changes ──────────────────────────────────────────────────────────────────

/// Deterministic churn between reads of one message: the station ends with the
/// table, however far behind it was.
#[tokio::test]
async fn a_station_ends_with_the_table_whatever_changes_while_it_reads() {
    let mut daemon = Daemon::new(TABLE_V4, TABLE_V6);
    let mut feed = daemon.feed().await;
    let mut reader = Reader::default();
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    for round in 0..4_000 {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let i = u32::try_from((seed >> 33) % 6_000).unwrap();
        if seed & (1 << 20) == 0 {
            daemon.announce(i).await;
        } else {
            daemon.withdraw(i).await;
        }
        if round % 40 == 0
            && let Some(message) = feed.next().await
        {
            reader.read(&message);
        }
    }
    reader.drain(&mut feed).await;
    assert_eq!(reader.table, daemon.model);
    assert_eq!(reader.ended, (1, 1));
}

/// RFC 7854 §4.2: the timestamp is the time when the routes were installed.
/// Two changes made apart have a time each, and a prefix that changed twice
/// before it was sent has that of the state it is sent in.
#[tokio::test]
async fn a_change_has_the_time_of_its_last_change() {
    let mut daemon = Daemon::new(3, 3);
    let mut feed = daemon.feed().await;
    Reader::default().drain(&mut feed).await;
    // The header counts microseconds.
    let pause = || std::thread::sleep(Duration::from_millis(2));
    daemon.announce(0).await;
    pause();
    let between = SystemTime::now();
    pause();
    daemon.withdraw(1).await;
    pause();
    let later = SystemTime::now();
    pause();
    daemon.announce(0).await;
    let after = SystemTime::now();

    // Prefix 0 is sent first, since it was first to change.
    let mut seen = vec![];
    while let Some(message) = feed.next().await {
        let time = monitored(&message).1.expect("a change has a time");
        assert!(between < time && time <= after, "{time:?}");
        seen.push(if time > later {
            "announced"
        } else {
            "withdrawn"
        });
    }
    seen.sort_unstable();
    assert_eq!(seen, ["announced", "announced", "withdrawn", "withdrawn"]);
}

/// A prefix that changes again keeps its place among those a slow station is
/// owed, so equal times need not be next to each other: here the four are owed
/// with times 2, 1, 2, 2. Each is still sent with its own (RFC 9069 §5.1).
#[tokio::test]
async fn each_change_has_its_own_time_in_any_order() {
    let daemon = Daemon::new(4, 4);
    let mut feed = daemon.feed().await;
    Reader::default().drain(&mut feed).await;
    // One call is one change, with one time.
    let change = async |changed: &[u32], version| {
        let mut s = daemon.state.write().await;
        s.originate_routes(changed.iter().map(|&i| route_v4(i, version)).collect());
        s.originate_routes_v6(changed.iter().map(|&i| route_v6(i, version)).collect());
    };
    change(&[0, 1, 2, 3], 1).await;
    std::thread::sleep(Duration::from_millis(2));
    let between = SystemTime::now();
    std::thread::sleep(Duration::from_millis(2));
    change(&[0, 2, 3], 2).await;

    let mut later = BTreeMap::new();
    while let Some(message) = feed.next().await {
        let time = monitored(&message).1.expect("a change has a time");
        let mut reader = Reader::default();
        reader.read(&message);
        later.extend(reader.table.into_keys().map(|nlri| (nlri, time > between)));
    }
    let expected = (0..4).flat_map(|i| [(v4(i).to_string(), i != 1), (v6(i).to_string(), i != 1)]);
    assert_eq!(later, expected.collect());
}

/// What `changed` waits for is not missed, and without a change it waits: a
/// station that is owed nothing costs nothing.
#[tokio::test]
async fn only_a_change_wakes_the_station() {
    let mut daemon = Daemon::new(1, 1);
    let mut feed = daemon.feed().await;
    Reader::default().drain(&mut feed).await;
    assert!(futures::poll!(std::pin::pin!(feed.changed())).is_pending());
    daemon.announce(0).await;
    let woken = tokio::time::timeout(Duration::from_secs(10), feed.changed()).await;
    assert!(woken.is_ok());
    assert!(feed.next().await.is_some());
}

/// The gauge says how many prefixes the station is owed, and nothing once its
/// connection is gone: the next one starts from none.
#[tokio::test]
async fn the_prefixes_a_station_is_owed_are_counted() {
    let mut daemon = Daemon::new(3, 3);
    let bits = Arc::new(AtomicU64::new(0));
    let owed = || f64::from_bits(bits.load(Ordering::SeqCst)).to_string();
    let gauge = metrics::Gauge::from_arc(Arc::clone(&bits));
    let mut feed = Feed::subscribe(&daemon.speaker(), STATION, gauge)
        .await
        .expect("the daemon runs");
    Reader::default().drain(&mut feed).await;
    assert_eq!(owed(), "0");
    // One prefix of each family, then another, then the first again.
    for (i, expected) in [(0, "2"), (1, "4"), (0, "4")] {
        daemon.announce(i).await;
        assert_eq!(owed(), expected);
    }
    Reader::default().drain(&mut feed).await;
    assert_eq!(owed(), "0");
    daemon.announce(2).await;
    assert_eq!(owed(), "2");
    drop(feed);
    assert_eq!(owed(), "0");
}

/// A station does not keep the daemon's state alive, and has nothing to say
/// once it is gone.
#[tokio::test]
async fn nothing_is_sent_once_the_state_is_gone() {
    let daemon = Daemon::new(1, 1);
    let speaker = daemon.speaker();
    let mut feed = daemon.feed().await;
    drop(daemon);
    assert!(feed.next().await.is_none());
    let late = Feed::subscribe(&speaker, STATION, metrics::Gauge::noop()).await;
    assert!(late.is_none());
}

// ── Single routes ────────────────────────────────────────────────────────────

async fn messages_of(daemon: &Daemon) -> Vec<Bytes> {
    let mut feed = daemon.feed().await;
    let mut messages = vec![];
    while let Some(message) = feed.next().await {
        messages.push(message);
    }
    messages
}

/// A route originated without a next hop is sent to each peer with our address
/// toward it. The Loc-RIB has no such address, and RFC 4271 §5.1.3 makes
/// `NEXT_HOP` mandatory, so the unspecified address says that it is this router.
#[tokio::test]
async fn a_route_with_no_next_hop_of_its_own_shows_the_unspecified_address() {
    let daemon = Daemon::new(0, 0);
    {
        let mut s = daemon.state.write().await;
        s.originate_route(builder_v4(0).build());
        s.originate_route_v6(builder_v6(0).build());
    }
    let mut reader = Reader::default();
    for message in messages_of(&daemon).await {
        reader.read(&message);
    }
    let expected = [
        (v4(0).to_string(), "0.0.0.0".to_owned()),
        (v6(0).to_string(), "::".to_owned()),
    ];
    assert_eq!(reader.table, Table::from(expected));
}

/// The route with `count` large communities, 12 octets each.
fn with_communities<A: IpAddress>(route: RouteBuilder<A>, count: u32) -> Route<A> {
    (0..count)
        .fold(route, |route, i| {
            route.large_community(LargeCommunity::new(65001, 0, i))
        })
        .build()
}

/// A route received in a message longer than 4,096 octets (RFC 8654) is shown
/// like any other, alone in a message as long as it needs; the others stay in
/// messages any reader takes.
#[tokio::test]
async fn a_route_too_long_for_a_standard_update_gets_a_longer_one() {
    let mut daemon = Daemon::new(3, 3);
    {
        let mut s = daemon.state.write().await;
        let large = 1_000;
        let hop = NextHop::V4(hop_v4(9));
        s.originate_route(with_communities(builder_v4(1).next_hop(hop), large));
        s.originate_route(with_communities(builder_v4(2).next_hop(hop), large));
        let hop = NextHop::V6(hop_v6(9));
        s.originate_route_v6(with_communities(builder_v6(1).next_hop(hop), large));
    }
    for (nlri, hop) in [
        (v4(1).to_string(), hop_v4(9).to_string()),
        (v4(2).to_string(), hop_v4(9).to_string()),
        (v6(1).to_string(), hop_v6(9).to_string()),
    ] {
        daemon.model.insert(nlri, hop);
    }
    let messages = messages_of(&daemon).await;
    let mut reader = Reader::default();
    for message in &messages {
        reader.read(message);
    }
    assert_eq!(reader.table, daemon.model);
    // The UPDATE is what follows 48 octets of BMP.
    let long = messages.iter().filter(|m| m.len() - 48 > 4_096).count();
    assert_eq!(long, 3);
}

/// One that does not fit even the longest message can't be shown. The station
/// must not go on holding what was there before.
#[tokio::test]
async fn a_route_too_long_for_any_update_is_taken_back() {
    let mut daemon = Daemon::new(2, 2);
    let mut feed = daemon.feed().await;
    let mut reader = Reader::default();
    reader.drain(&mut feed).await;
    {
        let mut s = daemon.state.write().await;
        let large = 5_500;
        s.originate_route(with_communities(builder_v4(1), large));
        s.originate_route_v6(with_communities(builder_v6(1), large));
    }
    daemon.model.remove(&v4(1).to_string());
    daemon.model.remove(&v6(1).to_string());
    reader.drain(&mut feed).await;
    assert_eq!(reader.table, daemon.model);
}

// ── The whole stream ─────────────────────────────────────────────────────────

/// Reads one message from the station's end of the connection.
async fn frame(stream: &mut (impl AsyncRead + Unpin)) -> Vec<u8> {
    let mut frame = vec![0; 6];
    stream.read_exact(&mut frame).await.unwrap();
    let length = u32::from_be_bytes(frame[1..5].try_into().unwrap());
    frame.resize(usize::try_from(length).unwrap(), 0);
    stream.read_exact(&mut frame[6..]).await.unwrap();
    frame
}

fn serve(
    daemon: &Daemon,
    stations: &Arc<Stations>,
    views: Vec<BmpView>,
) -> (
    tokio::io::DuplexStream,
    tokio::task::JoinHandle<Option<Ended>>,
) {
    let config = BmpStationConfig {
        address: STATION,
        port: 1790,
        system_name: Some("r1".to_owned()),
        views,
    };
    let timing = Timing {
        connect: Duration::from_secs(10),
        first_retry: Duration::from_secs(30),
        longest_retry: Duration::from_secs(720),
        stall: Duration::from_secs(300),
    };
    let station = Station::new(&config, 0, stations, &daemon.speaker(), timing);
    let (ours, theirs) = tokio::io::duplex(PIPE);
    (
        theirs,
        tokio::spawn(async move { station.serve(ours).await }),
    )
}

/// RFC 7854 §3.3: the Initiation, the Peer Ups, then the routes. A session that
/// comes up while a long dump is being written is reported ahead of the rest of
/// it, and the dump is not disturbed.
#[tokio::test]
async fn a_session_is_reported_ahead_of_the_routes_still_to_be_sent() {
    let daemon = Daemon::new(TABLE_V4, TABLE_V6);
    let stations = Arc::new(Stations::new(1));
    let (mut stream, _task) = serve(&daemon, &stations, vec![BmpView::LocRib]);
    let first = BmpMessage::decode(&frame(&mut stream).await).unwrap();
    assert!(matches!(first, BmpMessage::Initiation(_)), "{first:?}");
    let second = BmpMessage::decode(&frame(&mut stream).await).unwrap();
    let BmpMessage::PeerUp(up) = second else {
        panic!("{second:?}");
    };
    assert_eq!(up.peer.peer_type, BmpPeerType::LocRib);

    let mut reader = Reader::default();
    reader.read(&frame(&mut stream).await);
    let peer = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
    stations.established(peer, &super::tests::session(peer, 1));
    let mut routes_before = 0;
    let mut reported = false;
    while reader.ended != (1, 1) {
        let message = frame(&mut stream).await;
        if let BmpMessage::PeerUp(up) = BmpMessage::decode(&message).unwrap() {
            assert_eq!(up.peer.address(), Some(peer));
            reported = true;
        } else {
            reader.read(&message);
            routes_before += u32::from(!reported);
        }
    }
    assert!(reported);
    // The message being written, and one that the pipe held.
    assert!(routes_before <= 2, "{routes_before} came first");
    assert_eq!(reader.table, daemon.model);
}

/// `ironbgpd_bmp_station_dump_complete` is 1 only once both End-of-RIBs have
/// been written: before that the station's table may lack routes.
#[tokio::test]
async fn the_dump_is_reported_complete_only_after_its_end() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    // The connection's task runs on this thread.
    let _recording = metrics::set_default_local_recorder(&recorder);
    let complete = || {
        let recorded = snapshotter.snapshot().into_vec();
        recorded.into_iter().any(|(key, _, _, value)| {
            key.key().name() == "ironbgpd_bmp_station_dump_complete"
                && value == DebugValue::Gauge(1.0.into())
        })
    };
    let daemon = Daemon::new(TABLE_V4, 3);
    let stations = Arc::new(Stations::new(1));
    let (mut stream, _task) = serve(&daemon, &stations, vec![BmpView::LocRib]);
    for _ in 0..2 {
        frame(&mut stream).await;
    }
    let mut reader = Reader::default();
    let (mut before, mut left) = (0, 0);
    while reader.ended != (1, 1) {
        let reported = complete();
        let message = frame(&mut stream).await;
        *(if reported { &mut left } else { &mut before }) += message.len();
        reader.read(&message);
    }
    // All of it had been written by then: what was left is what the pipe held.
    assert!(left <= PIPE, "{left} octets were still to come");
    assert!(before > 10 * PIPE, "the dump is far longer: {before}");
    let reported = async {
        while !complete() {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), reported)
        .await
        .expect("the dump is reported complete");
}

/// After the dump the connection waits for changes, and is woken by them.
#[tokio::test]
async fn changes_follow_the_dump_on_the_same_connection() {
    let mut daemon = Daemon::new(3, 3);
    let stations = Arc::new(Stations::new(1));
    let (mut stream, _task) = serve(&daemon, &stations, vec![BmpView::LocRib]);
    for _ in 0..2 {
        frame(&mut stream).await;
    }
    let mut reader = Reader::default();
    while reader.ended != (1, 1) {
        reader.read(&frame(&mut stream).await);
    }
    for round in 0..3 {
        daemon.announce(round).await;
        daemon.withdraw(round + 1).await;
        let caught_up = async {
            while reader.table != daemon.model {
                reader.read(&frame(&mut stream).await);
            }
        };
        tokio::time::timeout(Duration::from_secs(10), caught_up)
            .await
            .expect("the station hears of the change");
    }
}

/// ADR-121, decision 15: a station is sent only the views configured for it.
#[tokio::test]
async fn a_station_with_no_view_is_sent_no_route() {
    let mut daemon = Daemon::new(3, 3);
    let stations = Arc::new(Stations::new(1));
    let (mut stream, task) = serve(&daemon, &stations, vec![]);
    let first = BmpMessage::decode(&frame(&mut stream).await).unwrap();
    assert!(matches!(first, BmpMessage::Initiation(_)), "{first:?}");
    daemon.announce(1).await;
    stations.stop(Duration::ZERO).await;
    // Nothing between the Initiation and the end.
    let last = BmpMessage::decode(&frame(&mut stream).await).unwrap();
    assert!(matches!(last, BmpMessage::Termination(_)), "{last:?}");
    assert!(task.await.unwrap().is_none());
}
