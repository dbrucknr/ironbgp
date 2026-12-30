//! Issue #310: every UPDATE the daemon sends that carries `MP_REACH_NLRI`
//! or `MP_UNREACH_NLRI` has it as the first path attribute on the wire.
//!
//! RFC 7606 §5.1: "The MP_REACH_NLRI or MP_UNREACH_NLRI attribute (if
//! present) SHALL be encoded as the very first path attribute in an UPDATE
//! message."
//!
//! Each test drives a daemon send path, takes the `UpdateMessage`s it hands to
//! the session, and encodes them with the codec the session writes to the
//! socket with (`BgpMessage::encode_with`, which `BgpCodec` calls). The
//! attribute order is then read from the bytes by hand.

use ironbgp_session::message::{AsnWidth, BgpMessage};

use super::*;

/// RFC 4760 §3.
const MP_REACH_NLRI: u8 = 14;
/// RFC 4760 §4.
const MP_UNREACH_NLRI: u8 = 15;

/// The path attribute type codes of an encoded UPDATE, in wire order
/// (RFC 4271 §4.3; flag `0x10` is Extended Length).
fn wire_type_codes(message: &[u8]) -> Vec<u8> {
    let body = &message[19..];
    let withdrawn_len = usize::from(u16::from_be_bytes([body[0], body[1]]));
    let at = 2 + withdrawn_len;
    let attrs_len = usize::from(u16::from_be_bytes([body[at], body[at + 1]]));
    let attrs = &body[at + 2..at + 2 + attrs_len];
    let mut codes = Vec::new();
    let mut i = 0;
    while i < attrs.len() {
        codes.push(attrs[i + 1]);
        let (len, header) = if attrs[i] & 0x10 == 0 {
            (usize::from(attrs[i + 2]), 3)
        } else {
            (
                usize::from(u16::from_be_bytes([attrs[i + 2], attrs[i + 3]])),
                4,
            )
        };
        i += header + len;
    }
    codes
}

/// Every UPDATE queued for `peer`, each paired with its wire attribute order
/// at `width`.
pub(super) fn drain_on_wire(
    rxs: &mut HashMap<IpAddr, mpsc::Receiver<UpdateMessage>>,
    peer: Ipv4Addr,
    width: AsnWidth,
) -> Vec<(UpdateMessage, Vec<u8>)> {
    let rx = rxs.get_mut(&IpAddr::V4(peer)).unwrap();
    std::iter::from_fn(|| rx.try_recv().ok())
        .map(|u| {
            let codes = wire_type_codes(&BgpMessage::Update(u.clone()).encode_with(width));
            (u, codes)
        })
        .collect()
}

/// RFC 7606 §5.1 for every UPDATE in `sent` that carries an MP attribute:
/// on the wire and in the message the daemon built. Returns how many did.
fn assert_mp_first(sent: &[(UpdateMessage, Vec<u8>)]) -> usize {
    let mut carrying = 0;
    for (update, codes) in sent {
        let has_mp = codes
            .iter()
            .any(|c| *c == MP_REACH_NLRI || *c == MP_UNREACH_NLRI);
        if !has_mp {
            continue;
        }
        carrying += 1;
        assert!(
            codes[0] == MP_REACH_NLRI || codes[0] == MP_UNREACH_NLRI,
            "RFC 7606 §5.1: MP_(UN)REACH_NLRI must be the first attribute; wire order {codes:?}"
        );
        assert!(
            matches!(
                update.attributes.first(),
                Some(PathAttribute::MpReachNlri(_) | PathAttribute::MpUnreachNlri(_))
            ),
            "the daemon should build the UPDATE in wire order: {:?}",
            update.attributes
        );
    }
    carrying
}

fn v6_update_from_peer(peer_as: u32, prefix: &str) -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        // MP_REACH_NLRI deliberately last, as an older speaker may send it
        // (RFC 7606 §5.1: receivers "MUST still be prepared to receive these
        // fields in any position").
        attributes: vec![
            PathAttribute::Origin(Origin::Igp),
            PathAttribute::AsPath(if peer_as == 65001 {
                AsPath::new()
            } else {
                AsPath::from_sequence(vec![Asn::new(peer_as)])
            }),
            PathAttribute::LocalPref(100),
            PathAttribute::MpReachNlri(MpReachNlri {
                afi_safi: AfiSafi::IPV6_UNICAST,
                next_hop: NextHop::V6("2001:db8::2".parse().unwrap()),
                prefixes: vec![Prefix::V6(nlri_v6(prefix))],
            }),
        ],
        announced: vec![],
    }
}

fn v6_withdraw(prefix: &str) -> UpdateMessage {
    UpdateMessage {
        withdrawn: vec![],
        attributes: vec![PathAttribute::MpUnreachNlri(MpUnreachNlri {
            afi_safi: AfiSafi::IPV6_UNICAST,
            prefixes: vec![Prefix::V6(nlri_v6(prefix))],
        })],
        announced: vec![],
    }
}

/// The issue's reproduction: an IPv6 route reflected from one RR client to
/// another carries ORIGIN, AS_PATH, LOCAL_PREF, ORIGINATOR_ID and CLUSTER_LIST
/// (RFC 4456 §8) as well as MP_REACH_NLRI. MP_REACH_NLRI goes first.
#[test]
fn reflected_ipv6_announcement_puts_mp_reach_first() {
    let client_a: Ipv4Addr = "10.0.0.2".parse().unwrap();
    let client_b: Ipv4Addr = "10.0.0.3".parse().unwrap();
    let (mut state, mut rxs) = make_rr_state(65001, 1, &[client_a, client_b], &[]);
    let caps = [
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
        Capability::FourByteAsn(65001),
    ];
    for c in [client_a, client_b] {
        state.on_established(IpAddr::V4(c), c, PeerType::Internal, 65001, 90, &caps, None);
    }
    drain_all(&mut rxs);

    state.on_route_update(
        IpAddr::V4(client_a),
        v6_update_from_peer(65001, "2001:db8::/32"),
    );
    state.flush_pending();

    let sent = drain_on_wire(&mut rxs, client_b, AsnWidth::Four);
    let announcement = sent
        .iter()
        .find(|(_, codes)| codes.contains(&MP_REACH_NLRI))
        .expect("client B should receive the reflected IPv6 route");
    // ORIGINATOR_ID (9) and CLUSTER_LIST (10) show this is the reflected form.
    assert!(announcement.1.contains(&9) && announcement.1.contains(&10));
    assert_eq!(assert_mp_first(&sent), 1);

    // The withdrawal that follows is reflected too, as MP_UNREACH_NLRI.
    state.on_route_update(IpAddr::V4(client_a), v6_withdraw("2001:db8::/32"));
    state.flush_pending();
    let sent = drain_on_wire(&mut rxs, client_b, AsnWidth::Four);
    assert!(sent.iter().any(|(_, codes)| codes == &[MP_UNREACH_NLRI]));
    assert_eq!(assert_mp_first(&sent), 1);
}

/// eBGP propagation toward a two-octet peer: the session encoder adds
/// AS4_PATH (RFC 6793 §4.2.2) after the daemon has built the UPDATE, and
/// MP_REACH_NLRI must still lead.
#[test]
fn ebgp_ipv6_announcement_to_a_two_octet_peer_puts_mp_reach_first() {
    let peer_a: Ipv4Addr = "10.0.0.2".parse().unwrap();
    let peer_b: Ipv4Addr = "10.0.0.3".parse().unwrap();
    let (mut state, mut rxs) = make_state(
        65001,
        &[(IpAddr::V4(peer_a), 131_072), (IpAddr::V4(peer_b), 65003)],
    );
    Arc::make_mut(&mut state.rib).local_ipv6 = Some("2001:db8::1".parse().unwrap());
    state.on_established(
        IpAddr::V4(peer_a),
        peer_a,
        PeerType::External,
        131_072,
        90,
        &[
            Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
            Capability::FourByteAsn(131_072),
        ],
        None,
    );
    // No Four-Octet AS capability: a two-octet session (RFC 6793 §4).
    state.on_established(
        IpAddr::V4(peer_b),
        peer_b,
        PeerType::External,
        65003,
        90,
        &[Capability::MultiProtocol(AfiSafi::IPV6_UNICAST)],
        None,
    );
    drain_all(&mut rxs);

    let mut update = v6_update_from_peer(131_072, "2001:db8::/32");
    update
        .attributes
        .retain(|a| !matches!(a, PathAttribute::LocalPref(_)));
    state.on_route_update(IpAddr::V4(peer_a), update);
    state.flush_pending();

    let sent = drain_on_wire(&mut rxs, peer_b, AsnWidth::Two);
    let (_, codes) = sent
        .iter()
        .find(|(_, codes)| codes.contains(&MP_REACH_NLRI))
        .expect("peer B should receive the IPv6 route");
    assert!(
        codes.contains(&17),
        "AS4_PATH expected toward a two-octet peer: {codes:?}"
    );
    assert_eq!(assert_mp_first(&sent), 1);
}

/// The full-table dump on session establishment and the IPv6 End-of-RIB
/// marker (RFC 4724 §2: an UPDATE with an empty MP_UNREACH_NLRI) that ends it.
#[test]
fn established_ipv6_dump_and_end_of_rib_put_mp_attributes_first() {
    let peer_ip: Ipv4Addr = "10.0.0.2".parse().unwrap();
    let (mut state, mut rxs) = make_state(65001, &[(IpAddr::V4(peer_ip), 65002)]);
    let src = PeerId::new(IpAddr::V4("10.0.0.9".parse().unwrap()));
    for prefix in ["2001:db8::/32", "2001:db8:1::/48"] {
        let route = RouteBuilder::new(
            nlri_v6(prefix),
            Origin::Igp,
            AsPath::from_sequence(vec![Asn::new(65009)]),
        )
        .next_hop(NextHop::V6("2001:db8::9".parse().unwrap()))
        .peer_type(PeerType::External)
        .build();
        state.rib_insert_v6(src, route);
    }
    Arc::make_mut(&mut state.rib).local_ipv6 = Some("2001:db8::1".parse().unwrap());

    state.on_established(
        IpAddr::V4(peer_ip),
        peer_ip,
        PeerType::External,
        65002,
        90,
        &[
            Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
            Capability::FourByteAsn(65002),
        ],
        None,
    );

    let sent = drain_on_wire(&mut rxs, peer_ip, AsnWidth::Four);
    assert!(
        sent.iter()
            .any(|(_, codes)| codes.first() == Some(&MP_REACH_NLRI) && codes.len() > 1),
        "the dump should carry the IPv6 routes with other attributes: {sent:?}"
    );
    let end_of_rib = sent.iter().any(|(u, _)| {
        matches!(&u.attributes[..], [PathAttribute::MpUnreachNlri(m)]
            if m.afi_safi == AfiSafi::IPV6_UNICAST && m.prefixes.is_empty())
    });
    assert!(
        end_of_rib,
        "the IPv6 End-of-RIB marker should follow the dump"
    );
    assert!(assert_mp_first(&sent) >= 2);
}
