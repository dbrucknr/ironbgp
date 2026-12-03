// daemon/origination_interning_tests.rs — originated routes with equal
// attributes share one `RareAttrs` allocation (ADR-025), and that sharing
// changes nothing a peer is sent.
//
// The wire test's expected bytes are a golden file recorded from the code
// before interning existed (`testdata/origination_wire.golden`): it proves the
// UPDATEs are byte-identical to the old code path, not that they are correct
// BGP. Their correctness is covered by the origination, next-hop and export
// tests, which this change leaves untouched.

use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pathvector_rib::oracle::NextHopOracle;
use pathvector_session::message::{AsnWidth, BgpMessage, Capability, UpdateMessage};
use pathvector_types::{AfiSafi, NextHop, PeerType};
use tokio::sync::{RwLock, mpsc};
use tonic::Request;

use super::tests::make_state_configured;
use super::{DaemonState, HashMap, MRAI};
use crate::config::OriginatedNextHop::Preserve;
use crate::grpc::origination_service;
use crate::proto::{
    self, NextHopRequirement, OriginateRouteRequest, OriginateRoutesRequest,
    WithdrawOriginatedRoutesRequest, origination_service_server::OriginationService,
};

type Receivers = HashMap<IpAddr, mpsc::Receiver<UpdateMessage>>;

const LOCAL_AS: u32 = 65001;

/// eBGP, four-octet AS numbers negotiated (RFC 6793).
const EBGP_4: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));
/// eBGP, two-octet AS numbers only.
const EBGP_2: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5));
const IBGP: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 3));

const PEERS: [(IpAddr, PeerType, u32); 3] = [
    (EBGP_4, PeerType::External, 65002),
    (EBGP_2, PeerType::External, 65005),
    (IBGP, PeerType::Internal, LOCAL_AS),
];

const SESSION_LOCAL_V4: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 9);
const LOCAL_V6: Ipv6Addr = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0xff);

struct AllReachable;

impl NextHopOracle for AllReachable {
    fn is_reachable(&self, _: &NextHop) -> bool {
        true
    }
    fn igp_metric(&self, _: &NextHop) -> Option<u32> {
        None
    }
}

/// Every peer preserves the originated next hop, so routes that require it
/// exactly (`next_hop_required`, a `RareAttrs` field never sent) are accepted.
fn daemon() -> (Arc<RwLock<DaemonState>>, Receivers) {
    let (mut state, mut receivers) =
        make_state_configured(LOCAL_AS, &PEERS.map(|(ip, _, asn)| (ip, asn)), |peer| {
            peer.originated_next_hop_v4 = Preserve;
            peer.originated_next_hop_v6 = Preserve;
        });
    state.set_oracles(AllReachable, AllReachable);
    Arc::make_mut(&mut state.rib).local_ipv6 = Some(LOCAL_V6);
    for (peer, peer_type, asn) in PEERS {
        let mut caps = vec![
            Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
            Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
        ];
        if peer != EBGP_2 {
            caps.push(Capability::FourByteAsn(asn));
        }
        let IpAddr::V4(bgp_id) = peer else {
            unreachable!("an IPv4 session")
        };
        state.on_established(
            peer,
            bgp_id,
            peer_type,
            asn,
            90,
            &caps,
            Some(IpAddr::V4(SESSION_LOCAL_V4)),
        );
    }
    state.flush_pending();
    for receiver in receivers.values_mut() {
        while receiver.try_recv().is_ok() {}
    }
    (Arc::new(RwLock::new(state)), receivers)
}

#[derive(Clone, Default)]
struct Req {
    prefix: &'static str,
    next_hop: &'static str,
    communities: Vec<u32>,
    large: Vec<(u32, u32, u32)>,
    extended: Vec<[u8; 8]>,
    local_pref: Option<u32>,
    med: Option<u32>,
    egp: bool,
    exact: bool,
}

impl Req {
    fn v4(prefix: &'static str) -> Self {
        Self {
            prefix,
            next_hop: "192.0.2.1",
            communities: vec![65001 << 16 | 100],
            ..Self::default()
        }
    }

    fn v6(prefix: &'static str) -> Self {
        Self {
            next_hop: "2001:db8::1",
            ..Self::v4(prefix)
        }
    }

    fn into_proto(self) -> OriginateRouteRequest {
        OriginateRouteRequest {
            prefix: self.prefix.to_owned(),
            next_hop: self.next_hop.to_owned(),
            origin: if self.egp {
                proto::Origin::Egp
            } else {
                proto::Origin::Igp
            } as i32,
            communities: self.communities,
            large_communities: self
                .large
                .into_iter()
                .map(|(global_admin, local_data1, local_data2)| proto::LargeCommunity {
                    global_admin,
                    local_data1,
                    local_data2,
                })
                .collect(),
            extended_communities: self.extended.into_iter().map(Vec::from).collect(),
            local_pref: self.local_pref,
            med: self.med,
            next_hop_requirement: if self.exact {
                NextHopRequirement::Exact
            } else {
                NextHopRequirement::ExportPolicy
            } as i32,
        }
    }
}

/// A fixed batch in which some routes have equal attributes and others differ
/// in exactly one field each: every rare attribute, the order of a list, a
/// field that is never sent, and the common attributes stored outside
/// `RareAttrs`.
fn batch() -> Vec<Req> {
    let base = Req::v4;
    vec![
        base("198.51.100.0/24"),
        base("198.51.101.0/24"),
        Req {
            exact: true,
            ..base("198.51.102.0/24")
        },
        Req {
            communities: vec![65001 << 16 | 100, 65001 << 16 | 200],
            ..base("198.51.103.0/24")
        },
        Req {
            communities: vec![65001 << 16 | 200, 65001 << 16 | 100],
            ..base("198.51.104.0/24")
        },
        Req {
            large: vec![(65001, 1, 2)],
            ..base("198.51.105.0/24")
        },
        Req {
            extended: vec![[0x00, 0x02, 0xfd, 0xe9, 0, 0, 0, 7]],
            ..base("198.51.106.0/24")
        },
        Req {
            communities: vec![],
            ..base("198.51.107.0/24")
        },
        Req {
            med: Some(50),
            local_pref: Some(200),
            ..base("198.51.108.0/24")
        },
        Req {
            egp: true,
            ..base("198.51.109.0/24")
        },
        Req {
            next_hop: "192.0.2.2",
            ..base("198.51.110.0/24")
        },
        base("198.51.111.0/24"),
        Req::v6("2001:db8:1::/48"),
        Req::v6("2001:db8:2::/48"),
        Req {
            large: vec![(65001, 1, 2)],
            ..Req::v6("2001:db8:3::/48")
        },
    ]
}

/// Every UPDATE each peer was sent since the last call, encoded at the AS
/// number width its session negotiated, one hex line per message.
async fn wire(state: &Arc<RwLock<DaemonState>>, receivers: &mut Receivers, step: &str) -> String {
    let mut state = state.write().await;
    state.flush_pending();
    // Every peer's MinRouteAdvertisementInterval has run out, so what an
    // eBGP peer is owed is sent now (RFC 4271 §9.2.1.1).
    let past = Instant::now()
        .checked_sub(MRAI + Duration::from_secs(1))
        .expect("monotonic clock far enough from its epoch");
    for (peer, ..) in PEERS {
        state.mrai.backdate_peer(peer, past);
        state.mrai_v6.backdate_peer(peer, past);
    }
    state.flush_mrai_pending();
    let mut out = String::new();
    for (peer, ..) in PEERS {
        let width = if state.four_byte_peers.contains(&peer) {
            AsnWidth::Four
        } else {
            AsnWidth::Two
        };
        let receiver = receivers.get_mut(&peer).unwrap();
        while let Ok(update) = receiver.try_recv() {
            let hex = BgpMessage::Update(update)
                .encode_with(width)
                .iter()
                .fold(String::new(), |mut s, b| {
                    let _ = write!(s, "{b:02x}");
                    s
                });
            let _ = writeln!(out, "{step} {peer} {hex}");
        }
    }
    out
}

/// Originates the fixed batch, replaces one route with new attributes, and
/// withdraws two, recording every UPDATE sent.
async fn run_script() -> (Arc<RwLock<DaemonState>>, String) {
    let (state, mut receivers) = daemon();
    let service = origination_service(Arc::clone(&state));
    let mut out = String::new();

    service
        .originate_routes(Request::new(OriginateRoutesRequest {
            routes: batch().into_iter().map(Req::into_proto).collect(),
        }))
        .await
        .unwrap();
    out += &wire(&state, &mut receivers, "batch").await;

    service
        .originate_route(Request::new(
            Req {
                communities: vec![65001 << 16 | 300],
                ..Req::v4("198.51.101.0/24")
            }
            .into_proto(),
        ))
        .await
        .unwrap();
    out += &wire(&state, &mut receivers, "replace").await;

    service
        .withdraw_originated_routes(Request::new(WithdrawOriginatedRoutesRequest {
            prefixes: vec!["198.51.100.0/24".into(), "2001:db8:1::/48".into()],
        }))
        .await
        .unwrap();
    out += &wire(&state, &mut receivers, "withdraw").await;

    (state, out)
}

/// The UPDATE bytes for a fixed set of originations are those the code sent
/// before originated attributes were interned.
#[tokio::test]
async fn originated_updates_are_byte_identical_to_before_interning() {
    let (_, sent) = run_script().await;
    let golden = include_str!("testdata/origination_wire.golden");
    assert!(
        sent == golden,
        "UPDATE bytes changed. Sent:\n{sent}\nGolden:\n{golden}"
    );
}
