// daemon/originated_med_tests.rs — the MED of an originated route over time
// (issue #530): from the OriginateRoute RPC to the UPDATEs each peer is sent,
// as the MED changes and as the best path moves.
//
// RFC 4271 §5.1.4: "The MULTI_EXIT_DISC attribute received from a neighboring
// AS MUST NOT be propagated to other neighboring ASes." A MED given to
// OriginateRoute was not received from one, so an external peer is sent it. A
// route learned from an internal peer may carry one that was ("MAY be
// propagated over IBGP"), so an external peer is never sent that.
//
// RFC 4271 §9.2: "A BGP speaker SHOULD NOT advertise a given feasible BGP
// route from its Adj-RIB-Out if it would produce an UPDATE message containing
// the same BGP route as was previously advertised." So a MED change is sent to
// exactly the peers that can see it.
//
// `outbound_med_tests.rs` covers the rule itself, every source by every kind
// of peer, on the bytes sent.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;

use ironbgp_session::message::{Capability, MpReachNlri, PathAttribute, Prefix, UpdateMessage};
use ironbgp_types::{AfiSafi, AsPath, Asn, NextHop, Origin, PeerType};
use tokio::sync::{RwLock, mpsc};
use tonic::Request;

use super::tests::make_state;
use super::{DaemonState, HashMap, MraiInstant};
use crate::grpc::origination_service;
use crate::proto::{
    self, OriginateRouteRequest, OriginateRoutesRequest, WithdrawOriginatedRouteRequest,
    origination_service_server::OriginationService,
};

type Receivers = HashMap<IpAddr, mpsc::Receiver<UpdateMessage>>;

const LOCAL_AS: u32 = 64500;

/// The external peer whose UPDATEs are checked.
const EBGP: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2));
/// The internal and confederation-member peers, sent every MED.
const IBGP: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 3));
const CONFED: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 4));
/// Peers the competing route is learned from.
const EBGP_SOURCE: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 5));
const IBGP_SOURCE: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 6));
const EBGP_SOURCE_AS: u32 = 64498;

const PEERS: [(IpAddr, PeerType, u32); 5] = [
    (EBGP, PeerType::External, 64496),
    (IBGP, PeerType::Internal, LOCAL_AS),
    (CONFED, PeerType::ConfedMember, 64497),
    (EBGP_SOURCE, PeerType::External, EBGP_SOURCE_AS),
    (IBGP_SOURCE, PeerType::Internal, LOCAL_AS),
];

const SESSION_LOCAL: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
const LOCAL_V6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);

/// One prefix of each family, with the next hop its routes are given.
const PREFIXES: [(&str, &str); 2] = [
    ("198.51.100.0/24", "192.0.2.200"),
    ("2001:db8:1::/48", "2001:db8::200"),
];

fn request((prefix, next_hop): (&str, &str), med: Option<u32>) -> OriginateRouteRequest {
    OriginateRouteRequest {
        prefix: prefix.to_owned(),
        next_hop: next_hop.to_owned(),
        origin: proto::Origin::Igp as i32,
        med,
        ..OriginateRouteRequest::default()
    }
}

struct Daemon {
    state: Arc<RwLock<DaemonState>>,
    receivers: Receivers,
}

impl Daemon {
    /// Every peer established for both families, and nothing owed.
    fn new() -> Self {
        let (mut state, receivers) = make_state(LOCAL_AS, &PEERS.map(|(ip, _, asn)| (ip, asn)));
        Arc::make_mut(&mut state.rib).local_ipv6 = Some(LOCAL_V6);
        let caps = [
            Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
            Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
        ];
        for (peer, peer_type, asn) in PEERS {
            let IpAddr::V4(bgp_id) = peer else {
                unreachable!("every peer here has an IPv4 session")
            };
            state.on_established(peer, bgp_id, peer_type, asn, 90, &caps, Some(SESSION_LOCAL));
        }
        let mut daemon = Self {
            state: Arc::new(RwLock::new(state)),
            receivers,
        };
        for (peer, ..) in PEERS {
            daemon.updates(peer);
        }
        daemon
    }

    fn state(&self) -> tokio::sync::RwLockWriteGuard<'_, DaemonState> {
        self.state.try_write().expect("nothing else holds the lock")
    }

    async fn originate(&self, route: (&str, &str), med: Option<u32>) {
        origination_service(Arc::clone(&self.state))
            .originate_route(Request::new(request(route, med)))
            .await
            .unwrap();
    }

    async fn withdraw(&self, (prefix, _): (&str, &str)) {
        origination_service(Arc::clone(&self.state))
            .withdraw_originated_route(Request::new(WithdrawOriginatedRouteRequest {
                prefix: prefix.to_owned(),
                expect_daemon_instance_id: None,
            }))
            .await
            .unwrap();
    }

    /// `source` announces `prefix` with `med`: from its own AS if it is
    /// external, and with the empty AS_PATH of a route originated in our AS
    /// if it is internal.
    fn learn(&self, source: IpAddr, (prefix, next_hop): (&str, &str), med: Option<u32>) {
        let as_path = if source == EBGP_SOURCE {
            AsPath::from_sequence(vec![Asn::new(EBGP_SOURCE_AS)])
        } else {
            AsPath::new()
        };
        let mut update = UpdateMessage {
            withdrawn: vec![],
            attributes: vec![
                PathAttribute::Origin(Origin::Igp),
                PathAttribute::AsPath(as_path),
            ],
            announced: vec![],
        };
        if source == IBGP_SOURCE {
            update.attributes.push(PathAttribute::LocalPref(100));
        }
        update.attributes.extend(med.map(PathAttribute::Med));
        match next_hop.parse().unwrap() {
            IpAddr::V4(next_hop) => {
                update.attributes.push(PathAttribute::NextHop(next_hop));
                update.announced.push(prefix.parse().unwrap());
            }
            IpAddr::V6(next_hop) => {
                update
                    .attributes
                    .push(PathAttribute::MpReachNlri(MpReachNlri {
                        afi_safi: AfiSafi::IPV6_UNICAST,
                        next_hop: NextHop::V6(next_hop),
                        prefixes: vec![Prefix::V6(prefix.parse().unwrap())],
                    }));
            }
        }
        assert!(self.state().on_route_update(source, update).is_none());
    }

    /// The UPDATEs `peer` has been sent since the last call.
    fn updates(&mut self, peer: IpAddr) -> Vec<UpdateMessage> {
        self.state().flush_pending();
        let receiver = self.receivers.get_mut(&peer).unwrap();
        std::iter::from_fn(|| receiver.try_recv().ok()).collect()
    }

    /// The MED, or lack of one, in each announcement of `prefix` that `peer`
    /// has been sent since the last call. UPDATEs for other prefixes are
    /// dropped.
    fn announced(&mut self, peer: IpAddr, (prefix, _): (&str, &str)) -> Vec<Option<u32>> {
        self.announcements(peer)
            .into_iter()
            .filter(|(announced, _)| announced == prefix)
            .map(|(_, med)| med)
            .collect()
    }

    /// Every prefix `peer` has been announced since the last call, with the
    /// MED it was announced with, in order. A withdrawal is a failure: every
    /// change here replaces a route (RFC 4271 §3.1 (b)).
    fn announcements(&mut self, peer: IpAddr) -> Vec<(String, Option<u32>)> {
        let mut announcements = Vec::new();
        for update in self.updates(peer) {
            assert!(update.withdrawn.is_empty(), "{update:?}");
            let mut prefixes: Vec<String> =
                update.announced.iter().map(ToString::to_string).collect();
            let mut med = None;
            for attribute in &update.attributes {
                match attribute {
                    PathAttribute::Med(value) => med = Some(*value),
                    PathAttribute::MpReachNlri(mp) => {
                        prefixes.extend(mp.prefixes.iter().map(|prefix| match prefix {
                            Prefix::V4(nlri) => nlri.to_string(),
                            Prefix::V6(nlri) => nlri.to_string(),
                        }));
                    }
                    PathAttribute::MpUnreachNlri(_) => panic!("withdrawn: {update:?}"),
                    _ => {}
                }
            }
            announcements.extend(prefixes.into_iter().map(|prefix| (prefix, med)));
        }
        announcements
    }
}

/// The #530 regression, through the RPC: a MED given to `OriginateRoute` is
/// sent to the external peer, and still to the internal and member ones.
#[tokio::test]
async fn an_originated_med_reaches_every_kind_of_peer() {
    for route in PREFIXES {
        let mut daemon = Daemon::new();
        daemon.originate(route, Some(50)).await;
        for peer in [EBGP, IBGP, CONFED] {
            assert_eq!(
                daemon.announced(peer, route),
                [Some(50)],
                "{route:?} to {peer}"
            );
        }
    }
}

/// One `OriginateRoutes` batch of routes that differ only in prefix and MED,
/// beside internal routes with the same MEDs: the shared Adj-RIB-Out
/// attributes and the packer's groups keep every prefix's own MED.
#[tokio::test]
async fn routes_that_differ_only_in_med_are_each_sent_their_own() {
    const MEDS: [Option<u32>; 8] = [
        Some(50),
        Some(50),
        Some(60),
        None,
        Some(0),
        Some(50),
        None,
        Some(60),
    ];
    for (v6, next_hop) in [(false, "192.0.2.200"), (true, "2001:db8::200")] {
        let prefixes = |from: usize| -> Vec<String> {
            (from..from + MEDS.len())
                .map(|i| {
                    if v6 {
                        format!("2001:db8:{i}::/48")
                    } else {
                        format!("198.51.100.{i}/32")
                    }
                })
                .collect()
        };
        let learned = prefixes(1);
        let originated = prefixes(101);
        let mut daemon = Daemon::new();
        for (prefix, med) in learned.iter().zip(MEDS) {
            daemon.learn(IBGP_SOURCE, (prefix, next_hop), med);
        }
        origination_service(Arc::clone(&daemon.state))
            .originate_routes(Request::new(OriginateRoutesRequest {
                routes: originated
                    .iter()
                    .zip(MEDS)
                    .map(|(prefix, med)| request((prefix, next_hop), med))
                    .collect(),
                expect_daemon_instance_id: None,
            }))
            .await
            .unwrap();

        for (peer, learned_meds) in [(EBGP, [None; MEDS.len()]), (CONFED, MEDS)] {
            let mut want: Vec<_> = learned
                .iter()
                .cloned()
                .zip(learned_meds)
                .chain(originated.iter().cloned().zip(MEDS))
                .collect();
            want.sort();
            let mut got = daemon.announcements(peer);
            got.sort();
            assert_eq!(got, want, "to {peer}");
        }
    }
}

/// Originating the same route with only its MED changed: each change is one
/// UPDATE with the new value, "no MED" and 0 being different routes on the
/// wire, and a repeat of the same value is none (§9.2).
#[tokio::test]
async fn a_med_only_change_is_sent_once_to_every_kind_of_peer() {
    for route in PREFIXES {
        let mut daemon = Daemon::new();
        let steps = [
            (None, true),
            (Some(0), true),
            (Some(0), false),
            (Some(50), true),
            (Some(60), true),
            (Some(60), false),
            (Some(0), true),
            (None, true),
            (None, false),
        ];
        for (i, (med, changes)) in steps.into_iter().enumerate() {
            daemon.originate(route, med).await;
            let want = if changes { vec![med] } else { vec![] };
            for peer in [EBGP, IBGP, CONFED] {
                assert_eq!(
                    daemon.announced(peer, route),
                    want,
                    "step {i} ({med:?}), {route:?} to {peer}"
                );
            }
        }
    }
}

/// With an `advertisement_interval`, a MED-only change inside it is held, and
/// "the last route selected SHALL be advertised at the end of
/// MinRouteAdvertisementIntervalTimer" (RFC 4271 §9.2.1.1). A change back to
/// the MED the peer already has is nothing to send.
#[tokio::test]
async fn a_med_only_change_waits_for_the_interval_and_then_is_sent() {
    const INTERVAL: u16 = 30;
    for route in PREFIXES {
        for (last, want) in [(60, vec![Some(60)]), (50, vec![])] {
            let mut daemon = Daemon::new();
            daemon.state().set_advertisement_interval(EBGP, INTERVAL);
            daemon.originate(route, Some(50)).await;
            assert_eq!(daemon.announced(EBGP, route), [Some(50)]);

            daemon.originate(route, Some(55)).await;
            daemon.originate(route, Some(last)).await;
            assert_eq!(daemon.announced(EBGP, route), [], "inside the interval");

            let past = MraiInstant::now()
                .checked_sub(Duration::from_secs(u64::from(INTERVAL) + 1))
                .expect("monotonic clock far enough from its epoch");
            {
                let mut state = daemon.state();
                state.mrai.backdate_peer(EBGP, past);
                state.mrai_v6.backdate_peer(EBGP, past);
                state.flush_mrai_pending();
            }
            assert_eq!(
                daemon.announced(EBGP, route),
                want,
                "{route:?}, last MED {last}"
            );
        }
    }
}

/// The best path moves from a learned route to an originated one and back.
/// Both have the same MED, and the route from the internal peer is equal to
/// the originated one in every other attribute an external peer is sent. The
/// external peer sees the MED come and go, and never the learned one.
#[tokio::test]
async fn the_med_follows_the_best_path_between_learned_and_originated() {
    for route in PREFIXES {
        for source in [IBGP_SOURCE, EBGP_SOURCE] {
            let mut daemon = Daemon::new();
            let context = format!("{route:?}, learned from {source}");

            daemon.learn(source, route, Some(50));
            assert_eq!(daemon.announced(EBGP, route), [None], "learned: {context}");
            // A confederation member is sent either route's MED.
            assert_eq!(daemon.announced(CONFED, route), [Some(50)], "{context}");

            daemon.originate(route, Some(50)).await;
            assert_eq!(
                daemon.announced(EBGP, route),
                [Some(50)],
                "originated: {context}"
            );

            daemon.withdraw(route).await;
            assert_eq!(
                daemon.announced(EBGP, route),
                [None],
                "learned again: {context}"
            );
        }
    }
}

/// A learned route's MED changes and nothing else does. The external peer is
/// not sent the MED, so it is sent no UPDATE (§9.2); the confederation member
/// is sent the new MED.
#[tokio::test]
async fn a_learned_med_change_is_not_sent_to_an_external_peer() {
    for route in PREFIXES {
        for source in [IBGP_SOURCE, EBGP_SOURCE] {
            let mut daemon = Daemon::new();
            daemon.learn(source, route, Some(10));
            assert_eq!(daemon.announced(EBGP, route), [None]);
            assert_eq!(daemon.announced(CONFED, route), [Some(10)]);

            daemon.learn(source, route, Some(20));
            assert_eq!(daemon.announced(CONFED, route), [Some(20)]);
            assert_eq!(
                daemon.announced(EBGP, route),
                [],
                "{route:?} learned from {source}"
            );
        }
    }
}
