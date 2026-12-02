//! Replays a BMP session recorded from `GoBGP` 4.12.0 (see
//! `tests/fixtures/README.md`): a real implementation's bytes, not ones built
//! from this crate's reading of the RFCs.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use bytes::BytesMut;
use pathvector_bmp::message::PeerType;
use pathvector_bmp::monitor::{Anomaly, Event, PeerKey, RibKind, RouterMonitor};
use pathvector_bmp::{Action, BmpCodec};
use pathvector_types::{Community, Nlri};
use tokio_util::codec::Decoder;

fn replay() -> (RouterMonitor, Vec<Event>) {
    let mut buf = BytesMut::from(&include_bytes!("fixtures/gobgp-4.12.0.bmp")[..]);
    let mut codec = BmpCodec::default();
    let mut monitor = RouterMonitor::new();
    let mut events = Vec::new();
    while let Some(frame) = codec.decode(&mut buf).expect("valid framing") {
        assert_eq!(monitor.handle_frame(&frame, &mut events), Action::Continue);
    }
    assert!(buf.is_empty(), "capture ends on a message boundary");
    (monitor, events)
}

#[test]
fn gobgp_session_builds_pre_and_post_policy_adj_rib_in() {
    let (m, _) = replay();
    let init = m.initiation().expect("Initiation");
    assert_eq!(init.sys_name().as_deref(), Some("GoBGP"));
    assert_eq!(init.sys_descr().as_deref(), Some("4.12.0"));

    let peer = PeerKey::Peer {
        peer_type: PeerType::Global,
        distinguisher: 0,
        address: IpAddr::V4(Ipv4Addr::LOCALHOST),
    };
    let state = m.peer(&peer).expect("peer up");
    for rib in [RibKind::AdjRibInPre, RibKind::AdjRibInPost] {
        let view = state.view(rib).expect("view");
        assert_eq!((view.v4.len(), view.v6.len()), (2, 1), "{rib:?}");
        let r = view
            .v4
            .get(&"203.0.113.0/24".parse::<Nlri<Ipv4Addr>>().unwrap())
            .unwrap();
        assert_eq!(r.as_path.to_string(), "65001");
        assert_eq!(
            r.rare_or_default().communities,
            [Community::from_parts(65001, 7)]
        );
        assert!(
            view.v4
                .get(&"198.18.0.0/15".parse::<Nlri<Ipv4Addr>>().unwrap())
                .is_some()
        );
        assert!(
            view.v6
                .get(&"2001:db8:1::/48".parse::<Nlri<Ipv6Addr>>().unwrap())
                .is_some()
        );
    }
}

#[test]
fn gobgp_loc_rib_with_path_identifiers_is_refused_not_misread() {
    // GoBGP's Loc-RIB Peer Up advertises ADD-PATH, and its Loc-RIB UPDATEs
    // carry Path Identifiers (RFC 9069 §5.2). They must not be decoded as
    // plain NLRI.
    let (m, events) = replay();
    let loc = PeerKey::LocRib {
        distinguisher: 0,
        bgp_id: Ipv4Addr::new(10, 0, 0, 1),
    };
    assert!(m.peer(&loc).unwrap().view(RibKind::LocRib).is_none());
    assert!(events.iter().any(|e| matches!(
        e,
        Event::Anomaly(Anomaly::AddPathUnsupported {
            rib: RibKind::LocRib,
            ..
        })
    )));
    // Nothing else in the session is an anomaly.
    assert!(events.iter().all(|e| match e {
        Event::Anomaly(a) => matches!(a, Anomaly::AddPathUnsupported { .. }),
        _ => true,
    }));
}

#[test]
fn gobgp_statistics_report_adj_rib_in_gauge_matches_the_view() {
    use pathvector_bmp::message::{StatValue, stat_type};
    let (_, events) = replay();
    let gauge = events.iter().find_map(|e| match e {
        Event::Statistics { stats, .. } => stats
            .iter()
            .find_map(|s| (s.stat_type == stat_type::ADJ_RIB_IN_ROUTES).then(|| s.value.clone())),
        _ => None,
    });
    assert_eq!(gauge, Some(StatValue::Gauge(3)));
}
