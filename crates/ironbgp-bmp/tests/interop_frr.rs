//! Replays a BMP session recorded from FRR 10.7.1 and compares the station's
//! views with FRR's own tables (see `tests/fixtures/README.md`).
//!
//! The recording went through seven steps. After each, FRR's tables were read
//! with `vtysh ... json`, together with how many BMP bytes FRR had sent by
//! then. Those tables are the expected values here; nothing in them comes from
//! the BMP stream or from this crate.
//!
//! Where FRR leaves something out of the stream, the difference is listed in
//! [`NEVER_REPORTED`] with the clause it breaks: the station cannot know it.

use std::collections::{BTreeMap, HashSet};
use std::net::{IpAddr, Ipv4Addr};

use bytes::BytesMut;
use ironbgp_bmp::message::{MirrorTlv, PeerDownReason, PeerType, StatValue, stat_type};
use ironbgp_bmp::monitor::{Event, PeerKey, RibKind, RouterMonitor};
use ironbgp_bmp::{Action, BmpCodec};
use ironbgp_rib::RouteRef;
use ironbgp_session::message::{
    BgpMessage, Capability, CeaseError, NotificationError, PathAttribute, Prefix,
};
use ironbgp_types::{AfiSafi, IpAddress, NextHop};
use serde_json::Value;
use tokio_util::codec::Decoder;

/// Neighbor A: AS 64497, IPv4 and IPv6 unicast.
const A: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2));
/// Neighbor B: AS 65550, IPv6 unicast only.
const B: &str = "2001:db8::3";
const ROUTER_ID: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

/// Routes FRR 10.7.1 no longer has but never withdrew: (step, table, prefix).
///
/// - A route import policy had rejected. RFC 7854 §5: "When a route is
///   withdrawn by a peer, a corresponding withdraw is sent to the monitoring
///   station." FRR withdraws only a route that reached its main table.
/// - The Loc-RIB routes of a neighbor whose session ended. Its Peer Down
///   covers routes "associated with the peer in question" (RFC 7854 §4.9), and
///   the Loc-RIB is another peer (RFC 9069 §4.1), whose changes Route
///   Monitoring conveys (RFC 9069 §5.4). Fixed after 10.7.1:
///   <https://github.com/FRRouting/frr/pull/23532>.
const NEVER_REPORTED: [(&str, &str, &str); 9] = [
    ("withdraw", "pre 192.0.2.2", "198.51.100.128/25"),
    ("statistics", "pre 192.0.2.2", "198.51.100.128/25"),
    ("B closes the session", "loc-rib", "2001:db8:5::/48"),
    ("B closes the session", "loc-rib", "2001:db8:b::/48"),
    ("B closes the session", "pre 192.0.2.2", "198.51.100.128/25"),
    ("B returns", "pre 192.0.2.2", "198.51.100.128/25"),
    (
        "the router closes A's session",
        "loc-rib",
        "2001:db8:a1::/48",
    ),
    ("the router closes A's session", "loc-rib", "203.0.113.0/24"),
    (
        "the router closes A's session",
        "loc-rib",
        "203.0.113.64/26",
    ),
];

fn peer(address: IpAddr) -> PeerKey {
    PeerKey::Peer {
        peer_type: PeerType::Global,
        distinguisher: 0,
        address,
    }
}

fn b() -> IpAddr {
    B.parse().unwrap()
}

const LOC_RIB: PeerKey = PeerKey::LocRib {
    distinguisher: 0,
    bgp_id: ROUTER_ID,
};

/// The station's name for each of FRR's tables in the recording.
fn table_names() -> [(&'static str, PeerKey, RibKind); 5] {
    [
        ("loc-rib", LOC_RIB, RibKind::LocRib),
        ("pre 192.0.2.2", peer(A), RibKind::AdjRibInPre),
        ("post 192.0.2.2", peer(A), RibKind::AdjRibInPost),
        ("pre 2001:db8::3", peer(b()), RibKind::AdjRibInPre),
        ("post 2001:db8::3", peer(b()), RibKind::AdjRibInPost),
    ]
}

// ── Replay ───────────────────────────────────────────────────────────────────

/// One step of the recording: what FRR showed, and what the station made of
/// the bytes FRR had sent by the end of it.
struct Step {
    name: String,
    frr: Value,
    station: RouterMonitor,
    events: Vec<Event>,
}

impl Step {
    fn frr_table(&self, table: &str) -> &serde_json::Map<String, Value> {
        self.frr["tables"][table].as_object().expect("FRR's table")
    }

    fn mirrored(&self) -> Vec<BgpMessage> {
        let tlvs = self.events.iter().flat_map(|e| match e {
            Event::Mirrored { tlvs, .. } => tlvs.clone(),
            _ => Vec::new(),
        });
        tlvs.map(|t| match t {
            MirrorTlv::BgpMessage(pdu) => BgpMessage::decode(&pdu).expect("a BGP message"),
            other => panic!("unexpected {other:?}"),
        })
        .collect()
    }
}

/// The recording's steps: FRR's side of each, and the BMP messages FRR sent in
/// it. `alter` sees each message first, and may change it or, by returning
/// false, lose it: the negative controls use this.
fn recording(mut alter: impl FnMut(&mut BytesMut) -> bool) -> Vec<(Value, Vec<BytesMut>)> {
    let frr: Value = serde_json::from_str(include_str!("fixtures/frr-10.7.1.json")).unwrap();
    let stream = include_bytes!("fixtures/frr-10.7.1.bmp");
    let mut start = 0;
    let mut steps = Vec::new();
    for step in frr.as_array().unwrap() {
        let end = usize::try_from(step["bytes"].as_u64().unwrap()).unwrap();
        let mut buf = BytesMut::from(&stream[start..end]);
        start = end;
        let mut codec = BmpCodec::default();
        let mut frames = Vec::new();
        while let Some(mut frame) = codec.decode(&mut buf).expect("valid framing") {
            if alter(&mut frame) {
                frames.push(frame);
            }
        }
        assert!(buf.is_empty(), "a step ends on a message boundary");
        steps.push((step.clone(), frames));
    }
    assert_eq!(start, stream.len(), "the steps cover the whole capture");
    steps
}

/// Replays the recording, altered: the station as it was after each step.
fn replay_altered(alter: impl FnMut(&mut BytesMut) -> bool) -> Vec<Step> {
    let recording = recording(alter);
    (0..recording.len())
        .map(|last| {
            let mut station = RouterMonitor::new();
            let mut events = Vec::new();
            for (_, frames) in &recording[..=last] {
                events.clear();
                for frame in frames {
                    assert_eq!(station.handle_frame(frame, &mut events), Action::Continue);
                }
            }
            let frr = recording[last].0.clone();
            Step {
                name: frr["step"].as_str().unwrap().to_owned(),
                frr,
                station,
                events,
            }
        })
        .collect()
}

fn replay() -> Vec<Step> {
    replay_altered(|_| true)
}

fn step<'a>(steps: &'a [Step], name: &str) -> &'a Step {
    steps.iter().find(|s| s.name == name).expect("the step")
}

// ── Comparison with FRR's tables ─────────────────────────────────────────────

/// A route in the words of FRR's JSON.
fn describe<A: IpAddress>(route: RouteRef<'_, A>) -> Value {
    let next_hops: Vec<String> = match route.next_hop() {
        None => Vec::new(),
        Some(NextHop::V4(a)) => vec![a.to_string()],
        Some(NextHop::V6(a)) => vec![a.to_string()],
        Some(NextHop::V6WithLinkLocal { global, link_local }) => {
            vec![global.to_string(), link_local.to_string()]
        }
    };
    let communities = &route.rare_or_default().communities;
    serde_json::json!({
        "as_path": route.as_path().to_string(),
        "origin": route.origin().to_string().to_uppercase(),
        "med": route.med().map(ironbgp_types::Med::as_u32),
        "next_hops": next_hops,
        "communities": communities.iter().map(ToString::to_string).collect::<Vec<_>>(),
    })
}

/// What FRR's JSON says of a route, made comparable with [`describe`].
fn expected(table: &str, prefix: &str, frr: &Value) -> Value {
    let mut e = frr.clone();
    // Never in the stream: `local_pref_is_not_in_the_stream`.
    e.as_object_mut().unwrap().remove("local_pref");
    if table.starts_with("pre ") {
        // `received-routes json` shows no communities. A's configuration
        // (`record_frr.py`) sets one, on this prefix.
        e["communities"] = match prefix {
            "198.51.100.0/25" => serde_json::json!(["64497:1"]),
            _ => serde_json::json!([]),
        };
        // It shows only the global next hop; both neighbors send their
        // link-local address too, as the main table shows for the same path.
        let link_local = match e["next_hops"][0].as_str().unwrap() {
            "2001:db8::2" => Some("fe80::2"),
            "2001:db8::3" => Some("fe80::3"),
            _ => None,
        };
        if let Some(a) = link_local {
            e["next_hops"].as_array_mut().unwrap().push(a.into());
        }
    }
    e
}

/// Every way the station's views differ from FRR's tables, over all steps:
/// (step, table, prefix, how).
fn differences(steps: &[Step]) -> Vec<(String, &'static str, String, &'static str)> {
    let mut found = Vec::new();
    for s in steps {
        for (table, key, rib) in table_names() {
            let mut station = BTreeMap::new();
            if let Some(view) = s.station.peer(&key).and_then(|p| p.view(rib)) {
                assert_eq!(view.out_of_sync(), None);
                station.extend(view.v4.routes().map(|(n, r)| (n.to_string(), describe(r))));
                station.extend(view.v6.routes().map(|(n, r)| (n.to_string(), describe(r))));
            }
            for (prefix, route) in s.frr_table(table) {
                let how = match station.remove(prefix) {
                    None => "missing",
                    Some(r) if r != expected(table, prefix, route) => "different",
                    Some(_) => continue,
                };
                found.push((s.name.clone(), table, prefix.clone(), how));
            }
            found.extend(
                station
                    .into_keys()
                    .map(|prefix| (s.name.clone(), table, prefix, "extra")),
            );
        }
    }
    found
}

/// [`NEVER_REPORTED`] as [`differences`] lists it.
fn never_reported() -> Vec<(String, &'static str, String, &'static str)> {
    NEVER_REPORTED
        .iter()
        .map(|&(step, table, prefix)| (step.to_owned(), table, prefix.to_owned(), "extra"))
        .collect()
}

#[test]
fn the_views_match_frrs_own_tables_after_every_step() {
    let steps = replay();
    assert_eq!(differences(&steps), never_reported());
    // Nothing went to a view FRR has no table for. It sends each route it
    // originated a second time, as a Loc-RIB peer with the L bit set, which RFC
    // 9069 §4.2 reserves there: "their values MUST be ignored on receipt".
    for (key, state) in steps.iter().flat_map(|s| s.station.peers()) {
        for (rib, _) in state.views() {
            assert!(table_names().iter().any(|(_, k, r)| (k, *r) == (key, rib)));
        }
    }
    // Every table held routes, and pre- and post-policy differed.
    let dump = &steps[0];
    let sizes = table_names().map(|(t, ..)| dump.frr_table(t).len());
    assert_eq!(sizes, [7, 6, 4, 2, 2]);
}

#[test]
fn nothing_frr_sent_is_an_anomaly() {
    for s in replay() {
        assert_eq!(s.station.out_of_sync(), None);
        for e in s.events {
            assert!(!matches!(e, Event::Anomaly(_)), "{}: {e:?}", s.name);
        }
    }
}

/// FRR chose A's path for `2001:db8:5::/48` by a `LOCAL_PREF` its import policy
/// set, and shows it, but the UPDATE it builds for a post-policy or Loc-RIB
/// route leaves the attribute out. The station can only show it absent.
#[test]
fn local_pref_is_not_in_the_stream() {
    let steps = replay();
    let prefix = "2001:db8:5::/48";
    for (table, key, rib) in [table_names()[0], table_names()[2]] {
        assert_eq!(steps[0].frr_table(table)[prefix]["local_pref"], 200);
        let view = steps[0].station.peer(&key).unwrap().view(rib).unwrap();
        let route = view.v6.get(&prefix.parse().unwrap()).unwrap();
        assert_eq!(route.local_pref(), None, "{table}");
    }
}

// ── Session events ───────────────────────────────────────────────────────────

#[test]
fn initiation_and_peer_ups_describe_the_router_and_its_neighbors() {
    let steps = replay();
    let station = &steps[0].station;
    let init = station.initiation().expect("Initiation");
    assert_eq!(init.sys_name().as_deref(), Some("frr"));
    assert_eq!(init.sys_descr().as_deref(), Some("FRRouting 10.7.1_git"));
    assert_eq!(station.peers().count(), 3);

    for (key, asn, local, id) in [
        (peer(A), 64497, "192.0.2.1", "192.0.2.2"),
        (peer(b()), 65550, "2001:db8::1", "192.0.2.3"),
    ] {
        let state = station.peer(&key).expect("peer up");
        let up = state.peer_up();
        assert_eq!(up.peer.peer_as, asn);
        assert_eq!(up.peer.bgp_id.to_string(), id);
        assert_eq!(up.local_address.to_string(), local);
        // Which OPEN is whose: RFC 7854 §4.10 puts the router's first.
        for (open, asn) in [(&up.sent_open, 64496), (&up.received_open, asn)] {
            assert!(open.capabilities.contains(&Capability::FourByteAsn(asn)));
        }
        assert_eq!(up.received_open.bgp_id, up.peer.bgp_id);
        assert_eq!(up.sent_open.bgp_id, ROUTER_ID);
    }

    // RFC 9069 §5.1, §5.2: the router's own AS, zero addresses and ports, one
    // OPEN sent twice, and "global" as the default instance's name.
    let up = station.peer(&LOC_RIB).expect("Loc-RIB up").peer_up();
    assert_eq!(up.peer.peer_as, 64496);
    assert_eq!(up.peer.address_bytes, [0; 16]);
    assert!(up.local_address.is_unspecified());
    assert_eq!((up.local_port, up.remote_port), (0, 0));
    assert_eq!(up.sent_open, up.received_open);
    assert_eq!(up.table_names(), ["global"]);
}

/// The dumps of the first step that have no End-of-RIB, or whose first
/// End-of-RIB came before the station held all of FRR's table: RFC 7854 §3.3,
/// "Once it has sent all the routes for a given peer, it MUST send an
/// End-of-RIB message for that peer".
fn incomplete_dumps(alter: impl FnMut(&mut BytesMut) -> bool) -> Vec<(&'static str, AfiSafi)> {
    let (frr, frames) = recording(alter).remove(0);
    let routes = |table: &str, family| {
        let v4 = family == AfiSafi::IPV4_UNICAST;
        let table = frr["tables"][table].as_object().unwrap();
        table.keys().filter(|p| p.contains(':') != v4).count()
    };
    let mut station = RouterMonitor::new();
    let (mut ended, mut complete) = (HashSet::new(), HashSet::new());
    for frame in frames {
        let mut events = Vec::new();
        station.handle_frame(&frame, &mut events);
        for e in events {
            let Event::EndOfRib {
                peer,
                rib,
                afi_safi,
            } = e
            else {
                continue;
            };
            let (table, ..) = *table_names()
                .iter()
                .find(|(_, k, r)| (*k, *r) == (peer, rib))
                .expect("a monitored table");
            let view = station.peer(&peer).unwrap().view(rib).unwrap();
            assert!(view.end_of_rib_received(afi_safi));
            let held = match afi_safi {
                AfiSafi::IPV4_UNICAST => view.v4.len(),
                _ => view.v6.len(),
            };
            if ended.insert((table, afi_safi)) && held == routes(table, afi_safi) {
                complete.insert((table, afi_safi));
            }
        }
    }
    // B did not negotiate IPv4 unicast, so FRR has no such dump to end.
    table_names()
        .iter()
        .flat_map(|(t, ..)| [(*t, AfiSafi::IPV4_UNICAST), (*t, AfiSafi::IPV6_UNICAST)])
        .filter(|d| !(d.0.ends_with(B) && d.1 == AfiSafi::IPV4_UNICAST))
        .filter(|d| !complete.contains(d))
        .collect()
}

#[test]
fn end_of_rib_follows_every_initial_dump() {
    assert_eq!(incomplete_dumps(|_| true), []);

    // FRR sends none for a neighbor that comes up later, though RFC 7854 §5
    // asks for one "when the initial dump is completed for a given peer": the
    // station must not claim that B's second dump is complete.
    let steps = replay();
    for rib in [RibKind::AdjRibInPre, RibKind::AdjRibInPost] {
        let of = |name| {
            let station = &step(&steps, name).station;
            let view = station.peer(&peer(b())).unwrap().view(rib).unwrap();
            view.end_of_rib_received(AfiSafi::IPV6_UNICAST)
        };
        assert!(of("statistics"));
        assert!(!of("B returns"));
    }
}

#[test]
fn peer_down_gives_the_reason_and_removes_only_that_peer() {
    let steps = replay();
    let downs = |name| -> Vec<(PeerKey, PeerDownReason, usize)> {
        let events = &step(&steps, name).events;
        let downs = events.iter().filter_map(|e| match e {
            Event::PeerDown {
                peer,
                reason,
                routes_removed,
            } => Some((*peer, reason.clone(), *routes_removed)),
            _ => None,
        });
        downs.collect()
    };

    // B's operator shut the session down (RFC 4486 §4, subcode 2).
    let [(key, PeerDownReason::RemoteNotification(n), removed)] =
        &downs("B closes the session")[..]
    else {
        panic!("one Peer Down with B's NOTIFICATION");
    };
    assert_eq!((*key, *removed), (peer(b()), 4));
    assert_eq!(
        n.decoded.as_ref().unwrap().error,
        NotificationError::Cease(CeaseError::AdministrativeShutdown)
    );

    // The router shut A down. FRR gives reason 2 with FSM event 0, not
    // reason 1 with the NOTIFICATION it sent. A's views held FRR's 4 and 3
    // routes, and the one never withdrawn.
    assert_eq!(
        downs("the router closes A's session"),
        [(
            peer(A),
            PeerDownReason::LocalNoNotification { fsm_event: 0 },
            8
        )]
    );
    let last = steps.last().unwrap();
    assert!(last.station.peer(&peer(A)).is_none());
    assert!(last.station.peer(&peer(b())).is_some());
}

#[test]
fn statistics_match_frrs_own_counts() {
    let steps = replay();
    let s = step(&steps, "statistics");
    let stat = |key: &PeerKey, kind| {
        let stats = s.station.peer(key).unwrap().last_stats();
        let found = stats.iter().find(|s| s.stat_type == kind);
        found.map(|s| s.value.clone()).expect("the statistic")
    };
    let gauge = |n: usize| StatValue::Gauge(n as u64);
    for (key, address, asn) in [(peer(A), "192.0.2.2", "64497"), (peer(b()), B, "65550")] {
        let received = s.frr_table(&format!("pre {address}")).len();
        assert_eq!(stat(&key, stat_type::ADJ_RIB_IN_ROUTES), gauge(received));
        let best = s.frr_table("loc-rib").values();
        let best = best.filter(|r| r["as_path"] == asn).count();
        assert_eq!(stat(&key, stat_type::LOC_RIB_ROUTES), gauge(best));
        let rejected = u32::try_from(s.frr["rejected"][address].as_u64().unwrap()).unwrap();
        assert_eq!(
            stat(&key, stat_type::REJECTED_PREFIXES),
            StatValue::Counter(rejected)
        );
        // An FRR experimental type is kept but not read (RFC 7854 §4.8).
        assert_eq!(stat(&key, 65531), StatValue::Uninterpreted(vec![0; 4]));
    }
    // For the Loc-RIB itself FRR counts only the routes it originated, not
    // the "Number of routes in Loc-RIB" (RFC 9069 §5.6), which is 7.
    let originated = s.frr_table("loc-rib").values();
    let originated = originated.filter(|r| r["as_path"] == "").count();
    assert_eq!(originated, 2);
    assert_eq!(stat(&LOC_RIB, stat_type::LOC_RIB_ROUTES), gauge(originated));
}

#[test]
fn route_mirroring_carries_the_neighbors_messages_and_changes_no_view() {
    let steps = replay();
    // What A was told to withdraw, in A's own UPDATEs.
    let mut withdrawn: Vec<String> = Vec::new();
    for m in step(&steps, "withdraw").mirrored() {
        let BgpMessage::Update(u) = m else {
            panic!("not an UPDATE: {m:?}");
        };
        withdrawn.extend(u.withdrawn.iter().map(ToString::to_string));
        for a in &u.attributes {
            if let PathAttribute::MpUnreachNlri(mp) = a {
                withdrawn.extend(mp.prefixes.iter().map(|p| match p {
                    Prefix::V6(n) => n.to_string(),
                    other @ Prefix::V4(_) => panic!("not IPv6: {other:?}"),
                }));
            }
        }
    }
    withdrawn.sort();
    assert_eq!(
        withdrawn,
        [
            "198.51.100.0/25",
            "198.51.100.128/25",
            "2001:db8:5::/48",
            "2001:db8:a::/48"
        ]
    );
    // B sent its Administrative Shutdown inside a Hard Reset (RFC 8538 §3).
    // Mirroring shows it verbatim, after the Peer Down; the Peer Down holds the
    // inner one, though RFC 7854 §4.9 wants the NOTIFICATION "as received".
    let mirrored = step(&steps, "B closes the session").mirrored();
    let [BgpMessage::Notification(n)] = &mirrored[..] else {
        panic!("one NOTIFICATION: {mirrored:?}");
    };
    assert_eq!(n.error, NotificationError::Cease(CeaseError::HardReset));
    assert_eq!(n.data, [6, 2]);

    // Without the mirrored messages the views are the same.
    let without = replay_altered(|frame| frame[5] != 6);
    assert!(without.iter().all(|s| s.mirrored().is_empty()));
    assert_eq!(differences(&without), never_reported());
}

// ── Negative controls ────────────────────────────────────────────────────────

/// Whether `frame` is Route Monitoring from A with these peer flags whose
/// UPDATE ends with `tail`.
fn from_a(frame: &[u8], flags: u8, tail: &[u8]) -> bool {
    frame[5..8] == [0, 0, flags] && frame[28..32] == [192, 0, 2, 2] && frame.ends_with(tail)
}

/// The differences that are not FRR's own.
fn caught(steps: &[Step]) -> Vec<(String, &'static str, String, &'static str)> {
    let known = never_reported();
    let mut found = differences(steps);
    found.retain(|d| !known.contains(d));
    found
}

#[test]
fn negative_control_a_lost_withdraw_is_caught() {
    // Withdrawn Routes 198.51.100.0/25, and no attributes.
    let withdraw = [0, 5, 25, 198, 51, 100, 0, 0, 0];
    let mut lost = 0;
    let steps = replay_altered(|f| {
        let hit = from_a(f, 0, &withdraw);
        lost += usize::from(hit);
        !hit
    });
    assert_eq!(lost, 1);
    let caught = caught(&steps);
    assert_eq!(caught.len(), 4, "from the withdraw to A's Peer Down");
    assert_eq!(
        caught[0],
        (
            "withdraw".into(),
            "pre 192.0.2.2",
            "198.51.100.0/25".into(),
            "extra"
        )
    );
}

#[test]
fn negative_control_a_wrong_policy_flag_is_caught() {
    // The pre-policy announcement of 198.51.100.128/25, marked post-policy.
    let mut changed = 0;
    let steps = replay_altered(|f| {
        if from_a(f, 0, &[25, 198, 51, 100, 128]) {
            f[7] |= 0x40;
            changed += 1;
        }
        true
    });
    assert_eq!(changed, 1);
    let caught = caught(&steps);
    let prefix = || "198.51.100.128/25".to_owned();
    let dump = || "initial dump".to_owned();
    assert_eq!(caught[0], (dump(), "pre 192.0.2.2", prefix(), "missing"));
    assert_eq!(caught[1], (dump(), "post 192.0.2.2", prefix(), "extra"));
}

#[test]
fn negative_control_a_lost_end_of_rib_is_caught() {
    // The pre-policy End-of-RIB for IPv4 unicast: a minimum-length UPDATE.
    let mut lost = 0;
    let incomplete = incomplete_dumps(|f| {
        let hit = f.len() == 48 + 23 && from_a(f, 0, &[0, 23, 2, 0, 0, 0, 0]);
        lost += usize::from(hit);
        !hit
    });
    assert_eq!(lost, 1);
    assert_eq!(incomplete, [("pre 192.0.2.2", AfiSafi::IPV4_UNICAST)]);
}
