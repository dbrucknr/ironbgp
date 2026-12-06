//! RFC 7606 §7 and RFC 8092 §6: the attributes whose error handling does not
//! depend on the type of the neighbor (issue #406).
//!
//! > §7.4 MULTI_EXIT_DISC: "The attribute is considered malformed if its
//! > length is not 4" — "treat-as-withdraw".
//! >
//! > §7.8 Community: "malformed if its length is not a non-zero multiple of 4"
//! > — "treat-as-withdraw".
//! >
//! > §7.14 Extended Community: "malformed if its length is not a non-zero
//! > multiple of 8" — "treat-as-withdraw".
//! >
//! > RFC 8092 §6: a Large Communities attribute is malformed if its length "is
//! > not a non-zero multiple of 12" — "treat-as-withdraw".
//!
//! LOCAL_PREF, ORIGINATOR_ID and CLUSTER_LIST (§7.5, §7.9, §7.10) are handled
//! differently from internal and external neighbors: see
//! `rfc7606_neighbor_tests`.

#![allow(clippy::doc_markdown)] // quoted RFC prose, not identifiers

use super::rfc7606_length_tests::{
    NLRI, Response, classic_route_withdrawn, frame, malformed_attribute_list, mandatory, respond,
};
use super::{BgpMessage, PathAttribute, UpdateMessage};
use pathvector_types::Origin;

struct Attribute {
    name: &'static str,
    flags: u8,
    type_code: u8,
    malformed: &'static [u8],
    well_formed: &'static [u8],
}

const ATTRIBUTES: [Attribute; 4] = [
    Attribute {
        name: "MULTI_EXIT_DISC",
        flags: 0x80,
        type_code: 4,
        malformed: &[0, 3, 5, 8],
        well_formed: &[4],
    },
    Attribute {
        name: "Community",
        flags: 0xC0,
        type_code: 8,
        malformed: &[0, 3, 5],
        well_formed: &[4, 8],
    },
    Attribute {
        name: "Extended Community",
        flags: 0xC0,
        type_code: 16,
        malformed: &[0, 4, 7, 9],
        well_formed: &[8, 16],
    },
    Attribute {
        name: "Large Community",
        flags: 0xC0,
        type_code: 32,
        malformed: &[0, 8, 11, 13],
        well_formed: &[12, 24],
    },
];

fn attribute(flags: u8, type_code: u8, length: u8) -> Vec<u8> {
    let mut a = vec![flags, type_code, length];
    a.extend((0..length).map(|i| i + 1));
    a
}

#[test]
fn rfc7606_7_a_malformed_length_is_treat_as_withdraw() {
    for Attribute {
        name,
        flags,
        type_code,
        malformed,
        ..
    } in ATTRIBUTES
    {
        for &length in malformed {
            let attrs = [mandatory(), attribute(flags, type_code, length)].concat();
            assert_eq!(
                respond(&frame(&[], &attrs, &NLRI)),
                classic_route_withdrawn(),
                "{name} of length {length}"
            );
        }
    }
}

/// The control for the test above: the neighbouring lengths are accepted, and
/// the attribute is delivered with the route.
#[test]
fn rfc7606_7_a_well_formed_length_is_accepted() {
    for Attribute {
        name,
        flags,
        type_code,
        well_formed,
        ..
    } in ATTRIBUTES
    {
        for &length in well_formed {
            let attrs = [mandatory(), attribute(flags, type_code, length)].concat();
            let Ok(BgpMessage::Update(update)) = BgpMessage::decode(&frame(&[], &attrs, &NLRI))
            else {
                panic!("{name} of length {length} must decode cleanly");
            };
            assert!(
                update.attributes.iter().any(|a| a.type_code() == type_code),
                "{name} of length {length}: {:?}",
                update.attributes
            );
        }
    }
}

/// §5.2: treat-as-withdraw is stronger than attribute discard, so with no
/// reachable NLRI the session is reset.
#[test]
fn rfc7606_5_2_a_malformed_community_without_nlri_resets_the_session() {
    let attrs = attribute(0xC0, 8, 3);
    assert_eq!(
        respond(&frame(&[], &attrs, &[])),
        malformed_attribute_list()
    );
}

/// §3(h): beside an attribute that is only discarded (§7.7 AGGREGATOR), the
/// stronger approach wins.
#[test]
fn rfc7606_3_h_treat_as_withdraw_beats_a_discarded_aggregator() {
    let attrs = [mandatory(), attribute(0xC0, 7, 3), attribute(0xC0, 16, 7)].concat();
    assert_eq!(
        respond(&frame(&[], &attrs, &NLRI)),
        classic_route_withdrawn()
    );
}

/// A community attribute with no entries is malformed to its receiver, so the
/// encoder never writes one.
#[test]
fn rfc7606_7_an_empty_community_list_is_not_sent() {
    let update = |attributes| UpdateMessage {
        withdrawn: vec![],
        attributes,
        announced: vec!["198.51.100.0/24".parse().unwrap()],
    };
    let sent = update(vec![
        PathAttribute::Origin(Origin::Igp),
        PathAttribute::Communities(Vec::new()),
        PathAttribute::ExtendedCommunities(Vec::new()),
        PathAttribute::LargeCommunities(std::iter::empty().collect()),
    ]);
    assert_eq!(
        BgpMessage::decode(&BgpMessage::Update(sent).encode()).unwrap(),
        BgpMessage::Update(update(vec![PathAttribute::Origin(Origin::Igp)]))
    );
}

/// An UPDATE that is well formed apart from the attribute under test is
/// processed as sent, so the cases above withdraw for the attribute alone.
#[test]
fn rfc7606_7_the_surrounding_update_is_well_formed() {
    assert!(matches!(
        respond(&frame(&[], &mandatory(), &NLRI)),
        Response::Processed(u) if u.withdrawn.is_empty() && !u.announced.is_empty()
    ));
}
