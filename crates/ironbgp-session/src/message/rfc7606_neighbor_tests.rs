//! RFC 7606 §7.5, §7.9 and §7.10: the attributes whose error handling depends
//! on the kind of neighbor that sent them (issue #406).
//!
//! > §7.5 LOCAL_PREF: "if the LOCAL_PREF attribute is received from an
//! > external neighbor, it SHALL be discarded using the approach of
//! > 'attribute discard'; or if received from an internal neighbor, it SHALL
//! > be considered malformed if its length is not equal to 4. If malformed,
//! > the UPDATE message SHALL be handled using the approach of
//! > 'treat-as-withdraw'."
//! >
//! > §7.9 ORIGINATOR_ID: "if the ORIGINATOR_ID attribute is received from an
//! > external neighbor, it SHALL be discarded using the approach of
//! > 'attribute discard'; or if received from an internal neighbor, it SHALL
//! > be considered malformed if its length is not equal to 4. If malformed,
//! > the UPDATE message SHALL be handled using the approach of
//! > 'treat-as-withdraw'."
//! >
//! > §7.10 CLUSTER_LIST: "if the CLUSTER_LIST attribute is received from an
//! > external neighbor, it SHALL be discarded using the approach of
//! > 'attribute discard'; or if received from an internal neighbor, it SHALL
//! > be considered malformed if its length is not a non-zero multiple of 4.
//! > If malformed, the UPDATE message SHALL be handled using the approach of
//! > 'treat-as-withdraw'."
//!
//! §2 defines the two outcomes asserted here. Treat-as-withdraw: the UPDATE
//! "MUST be treated as though all contained routes had been withdrawn just as
//! if they had been listed in the WITHDRAWN ROUTES field". Attribute discard:
//! "the malformed attribute MUST be discarded and the UPDATE message continues
//! to be processed".
//!
//! Each case runs the way the transport does: the session is established, the
//! neighbor type the FSM reports in `SessionInfo` is handed to the decoder,
//! and the decoded UPDATE goes back through the Established FSM.
//!
//! A confederation member is not named by RFC 7606. It is internal for
//! LOCAL_PREF and external for ORIGINATOR_ID and CLUSTER_LIST (ADR-059); those
//! cases test that decision, not the RFC text.

#![allow(clippy::doc_markdown)] // quoted RFC prose, not identifiers

use std::net::Ipv4Addr;

use ironbgp_types::{AsPath, Origin, PeerType};

use super::rfc7606_length_tests::{
    NLRI, Response, classic_route_withdrawn, frame, malformed_attribute_list, mandatory,
};
use super::{AsnWidth, BgpMessage, Capability, MAX_LEN_EXTENDED, OpenMessage, PathAttribute};
use crate::fsm::{Fsm, FsmConfig, FsmInput, FsmOutput, SendHoldTime};

/// The local AS, and the peer's when it is external (RFC 5398 documentation
/// ASNs).
const LOCAL_AS: u16 = 64496;
const OTHER_AS: u16 = 64497;

/// Which neighbor the session is with.
#[derive(Debug, Clone, Copy)]
enum Neighbor {
    /// The peer's OPEN carries the local AS.
    Internal,
    /// Another AS.
    External,
    /// Another AS, with `confederation_member` configured.
    ConfedMember,
}

const NEIGHBORS: [Neighbor; 3] = [
    Neighbor::Internal,
    Neighbor::External,
    Neighbor::ConfedMember,
];

/// An Established session with `neighbor`, and the neighbor type the FSM
/// reported for it when it came up.
fn established(neighbor: Neighbor) -> (Fsm, PeerType) {
    let peer_as = match neighbor {
        Neighbor::Internal => LOCAL_AS,
        Neighbor::External | Neighbor::ConfedMember => OTHER_AS,
    };
    let mut fsm = Fsm::new(FsmConfig {
        local_as: u32::from(LOCAL_AS),
        local_bgp_id: Ipv4Addr::new(192, 0, 2, 1),
        hold_time: 90,
        capabilities: vec![Capability::FourByteAsn(u32::from(LOCAL_AS))],
        required_capabilities: vec![],
        peer_as: Some(u32::from(peer_as)),
        confederation_member: matches!(neighbor, Neighbor::ConfedMember),
        public_as: u32::from(LOCAL_AS),
        send_hold_time: SendHoldTime::default(),
    });
    fsm.process(FsmInput::ManualStart);
    fsm.process(FsmInput::TcpConnected);
    fsm.process(FsmInput::MessageReceived(BgpMessage::Open(OpenMessage {
        version: 4,
        my_as: peer_as,
        hold_time: 90,
        bgp_id: Ipv4Addr::new(192, 0, 2, 2),
        capabilities: vec![Capability::FourByteAsn(u32::from(peer_as))],
    })));
    let peer_type = fsm
        .process(FsmInput::MessageReceived(BgpMessage::Keepalive))
        .into_iter()
        .find_map(|o| match o {
            FsmOutput::SessionEstablished(info) => Some(info.peer_type),
            _ => None,
        })
        .expect("the session is established");
    (fsm, peer_type)
}

/// What a session with `neighbor` does with one received frame.
fn respond(neighbor: Neighbor, bytes: &[u8]) -> Response {
    let (mut fsm, peer_type) = established(neighbor);
    let msg =
        BgpMessage::decode_with_limit_and_caps(bytes, MAX_LEN_EXTENDED, AsnWidth::Four, peer_type)
            .expect("an attribute error is not a framing error");
    fsm.process(FsmInput::MessageReceived(msg))
        .into_iter()
        .find_map(|o| match o {
            FsmOutput::RouteUpdate(u) => Some(Response::Processed(u)),
            FsmOutput::SendMessage(BgpMessage::Notification(n)) => Some(Response::Reset(n)),
            _ => None,
        })
        .expect("a route update or a NOTIFICATION")
}

/// The attributes of `mandatory()`, decoded.
fn mandatory_attributes() -> Vec<PathAttribute> {
    vec![
        PathAttribute::Origin(Origin::Igp),
        PathAttribute::AsPath(AsPath::new()),
        PathAttribute::NextHop(Ipv4Addr::new(192, 0, 2, 1)),
    ]
}

/// Attribute discard: 198.51.100.0/24 is announced, nothing is withdrawn, and
/// the route carries the rest of the UPDATE without the discarded attribute.
fn route_announced_without_it() -> Response {
    Response::Processed(super::UpdateMessage {
        withdrawn: vec![],
        attributes: mandatory_attributes(),
        announced: vec![NLRI_PREFIX.parse().unwrap()],
    })
}

struct Attribute {
    name: &'static str,
    flags: u8,
    type_code: u8,
    /// Lengths the clause calls malformed from an internal neighbor.
    malformed: &'static [u8],
    well_formed: &'static [u8],
    /// The approach for a malformed one from a confederation member
    /// (ADR-059).
    confed_member: Approach,
}

/// The two approaches §7.5, §7.9 and §7.10 choose between.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Approach {
    TreatAsWithdraw,
    AttributeDiscard,
}

const ATTRIBUTES: [Attribute; 3] = [
    // §7.5: "malformed if its length is not equal to 4".
    Attribute {
        name: "LOCAL_PREF",
        flags: 0x40,
        type_code: 5,
        malformed: &[0, 3, 5, 8],
        well_formed: &[4],
        confed_member: Approach::TreatAsWithdraw,
    },
    // §7.9: "malformed if its length is not equal to 4".
    Attribute {
        name: "ORIGINATOR_ID",
        flags: 0x80,
        type_code: 9,
        malformed: &[0, 3, 5, 8],
        well_formed: &[4],
        confed_member: Approach::AttributeDiscard,
    },
    // §7.10: "malformed if its length is not a non-zero multiple of 4".
    Attribute {
        name: "CLUSTER_LIST",
        flags: 0x80,
        type_code: 10,
        malformed: &[0, 3, 5, 6],
        well_formed: &[4, 8],
        confed_member: Approach::AttributeDiscard,
    },
];

fn attribute(flags: u8, type_code: u8, length: u8) -> Vec<u8> {
    let mut a = vec![flags, type_code, length];
    a.extend((0..length).map(|i| i + 1));
    a
}

/// The approach the clause (or, for a confederation member, ADR-059) gives a
/// malformed `attr` from `neighbor`.
fn approach(attr: &Attribute, neighbor: Neighbor) -> Approach {
    match neighbor {
        Neighbor::Internal => Approach::TreatAsWithdraw,
        Neighbor::External => Approach::AttributeDiscard,
        Neighbor::ConfedMember => attr.confed_member,
    }
}

/// What the session does with an UPDATE announcing 198.51.100.0/24 under
/// `approach`.
fn outcome(approach: Approach) -> Response {
    match approach {
        Approach::TreatAsWithdraw => classic_route_withdrawn(),
        Approach::AttributeDiscard => route_announced_without_it(),
    }
}

/// §7.5, §7.9, §7.10, second bullet: from an internal neighbor, a malformed
/// length is treat-as-withdraw. The route is withdrawn and nothing announced.
#[test]
fn rfc7606_7_5_7_9_7_10_malformed_from_an_internal_neighbor_is_treat_as_withdraw() {
    for attr in ATTRIBUTES {
        for &length in attr.malformed {
            let attrs = [mandatory(), attribute(attr.flags, attr.type_code, length)].concat();
            assert_eq!(
                respond(Neighbor::Internal, &frame(&[], &attrs, &NLRI)),
                classic_route_withdrawn(),
                "{} of length {length} from an internal neighbor",
                attr.name
            );
        }
    }
}

/// §7.5, §7.9, §7.10, first bullet: from an external neighbor the attribute is
/// discarded. The route is announced, without it.
#[test]
fn rfc7606_7_5_7_9_7_10_malformed_from_an_external_neighbor_is_attribute_discard() {
    for attr in ATTRIBUTES {
        for &length in attr.malformed {
            let attrs = [mandatory(), attribute(attr.flags, attr.type_code, length)].concat();
            assert_eq!(
                respond(Neighbor::External, &frame(&[], &attrs, &NLRI)),
                route_announced_without_it(),
                "{} of length {length} from an external neighbor",
                attr.name
            );
        }
    }
}

/// ADR-059: a confederation member is internal for LOCAL_PREF (RFC 4271
/// §5.1.5, RFC 5065 §5.2) and external for ORIGINATOR_ID and CLUSTER_LIST.
#[test]
fn adr_059_malformed_from_a_confederation_member() {
    for attr in ATTRIBUTES {
        for &length in attr.malformed {
            let attrs = [mandatory(), attribute(attr.flags, attr.type_code, length)].concat();
            assert_eq!(
                respond(Neighbor::ConfedMember, &frame(&[], &attrs, &NLRI)),
                outcome(approach(&attr, Neighbor::ConfedMember)),
                "{} of length {length} from a confederation member",
                attr.name
            );
        }
    }
}

/// The control for the three tests above: a well-formed attribute is not an
/// error from any neighbor. The route is announced and the decoder passes the
/// attribute on. (What the daemon then keeps from an external neighbor is
/// its own rule, RFC 4271 §5.1.5 for LOCAL_PREF and issue #69 for the other
/// two; `ironbgpd` tests it.)
#[test]
fn rfc7606_7_5_7_9_7_10_well_formed_is_accepted_from_every_neighbor() {
    for attr in ATTRIBUTES {
        for &length in attr.well_formed {
            for neighbor in NEIGHBORS {
                let attrs = [mandatory(), attribute(attr.flags, attr.type_code, length)].concat();
                let response = respond(neighbor, &frame(&[], &attrs, &NLRI));
                let Response::Processed(update) = &response else {
                    panic!(
                        "{} of length {length} from {neighbor:?}: {response:?}",
                        attr.name
                    );
                };
                assert!(
                    update.withdrawn.is_empty()
                        && update.announced.len() == 1
                        && update.announced[0].to_string() == NLRI_PREFIX,
                    "{} of length {length} from {neighbor:?}: {update:?}",
                    attr.name
                );
                assert!(
                    update
                        .attributes
                        .iter()
                        .any(|a| a.type_code() == attr.type_code),
                    "{} of length {length} from {neighbor:?}: {:?}",
                    attr.name,
                    update.attributes
                );
            }
        }
    }
}

const NLRI_PREFIX: &str = "198.51.100.0/24";

/// §3(c) makes an attribute with conflicting Optional or Transitive bits
/// treat-as-withdraw "unless the specification for the attribute mandates
/// different handling". From an external neighbor §7.5, §7.9 and §7.10 do:
/// the attribute "SHALL be discarded", whatever it holds.
#[test]
fn rfc7606_3_c_conflicting_flags_follow_the_neighbor_rule() {
    for attr in ATTRIBUTES {
        // Flip the Optional and Transitive bits.
        let flags = attr.flags ^ 0xC0;
        let attrs = [mandatory(), attribute(flags, attr.type_code, 4)].concat();
        for neighbor in NEIGHBORS {
            assert_eq!(
                respond(neighbor, &frame(&[], &attrs, &NLRI)),
                outcome(approach(&attr, neighbor)),
                "{} with flags {flags:#04x} from {neighbor:?}",
                attr.name
            );
        }
    }
}

/// §5.2: in an UPDATE with attributes but no reachable NLRI, an error whose
/// approach is not attribute discard resets the session. The neighbor decides
/// which approach these errors get, so it decides whether the session is
/// reset.
#[test]
fn rfc7606_5_2_without_nlri_the_neighbor_decides_the_reset() {
    for attr in ATTRIBUTES {
        let attrs = [mandatory(), attribute(attr.flags, attr.type_code, 3)].concat();
        for neighbor in NEIGHBORS {
            let expected = match approach(&attr, neighbor) {
                Approach::TreatAsWithdraw => malformed_attribute_list(),
                Approach::AttributeDiscard => Response::Processed(super::UpdateMessage {
                    withdrawn: vec![],
                    attributes: mandatory_attributes(),
                    announced: vec![],
                }),
            };
            assert_eq!(
                respond(neighbor, &frame(&[], &attrs, &[])),
                expected,
                "{} of length 3, no NLRI, from {neighbor:?}",
                attr.name
            );
        }
    }
}

/// The same clauses through the codec the transport reads with
/// (`BgpCodec`), told the neighbor type with `set_peer_type` as the session
/// does once Established. A malformed LOCAL_PREF (length 3) is attribute
/// discard from an external neighbor and treat-as-withdraw from an internal
/// one (§7.5). A codec never told keeps its documented default, internal.
#[test]
fn rfc7606_7_5_the_codec_applies_the_neighbor_type_it_is_given() {
    use bytes::BytesMut;
    use tokio_util::codec::Decoder;

    use crate::framing::BgpCodec;

    let local_pref = &ATTRIBUTES[0];
    let attrs = [
        mandatory(),
        attribute(local_pref.flags, local_pref.type_code, 3),
    ]
    .concat();
    let bytes = frame(&[], &attrs, &NLRI);
    let through_codec = |neighbor: Neighbor, tell: bool| {
        let (mut fsm, peer_type) = established(neighbor);
        let mut codec = BgpCodec::new();
        codec.set_receive_limit(super::MessageSizeLimit::Extended);
        codec.set_asn_width(AsnWidth::Four);
        if tell {
            codec.set_peer_type(peer_type);
        }
        let msg = codec
            .decode(&mut BytesMut::from(&bytes[..]))
            .expect("an attribute error is not a framing error")
            .expect("a whole message");
        fsm.process(FsmInput::MessageReceived(msg))
            .into_iter()
            .find_map(|o| match o {
                FsmOutput::RouteUpdate(u) => Some(Response::Processed(u)),
                FsmOutput::SendMessage(BgpMessage::Notification(n)) => Some(Response::Reset(n)),
                _ => None,
            })
            .expect("a route update or a NOTIFICATION")
    };
    for neighbor in [Neighbor::Internal, Neighbor::External] {
        assert_eq!(
            through_codec(neighbor, true),
            outcome(approach(local_pref, neighbor)),
            "{neighbor:?}"
        );
    }
    assert_eq!(
        through_codec(Neighbor::External, false),
        outcome(Approach::TreatAsWithdraw),
        "a codec not told the neighbor type assumes internal"
    );
}

/// The neighbor types these tests rely on are the ones the FSM reports.
#[test]
fn the_fsm_reports_each_neighbor_type() {
    assert_eq!(established(Neighbor::Internal).1, PeerType::Internal);
    assert_eq!(established(Neighbor::External).1, PeerType::External);
    assert_eq!(
        established(Neighbor::ConfedMember).1,
        PeerType::ConfedMember
    );
}
