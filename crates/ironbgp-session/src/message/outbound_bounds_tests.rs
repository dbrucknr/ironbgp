//! What may be put on the wire (#97).
//!
//! RFC 4271 §4 bounds a message to 4096 octets; RFC 8654 §4 raises that to
//! 65535 for every message but OPEN and KEEPALIVE, toward a peer that
//! advertised the capability. Expected bytes are written out here rather than
//! produced by the encoder under test.

use std::net::Ipv4Addr;

use super::*;
use ironbgp_types::{Nlri, Origin};

use MessageSizeLimit::{Extended, Standard};

/// An UPDATE of exactly `total` octets: 19 header, two 2-octet length fields,
/// and one unknown attribute with an extended length (4 octets of header).
fn update_of(total: usize) -> BgpMessage {
    let value_len = total - 19 - 2 - 2 - 4;
    BgpMessage::Update(UpdateMessage {
        withdrawn: vec![],
        attributes: vec![PathAttribute::Unknown {
            flags: 0xC0,
            type_code: 200,
            value: vec![0; value_len],
        }],
        announced: vec![],
    })
}

fn notification(data_len: usize) -> BgpMessage {
    BgpMessage::Notification(NotificationMessage {
        error: NotificationError::Cease(CeaseError::AdministrativeShutdown),
        data: vec![0xAB; data_len],
    })
}

fn open_with(capabilities: Vec<Capability>) -> BgpMessage {
    BgpMessage::Open(OpenMessage {
        version: 4,
        my_as: 65001,
        hold_time: 90,
        bgp_id: Ipv4Addr::new(10, 0, 0, 1),
        capabilities,
    })
}

fn unknown(value_len: usize) -> Capability {
    Capability::Unknown {
        code: 200,
        value: vec![0; value_len],
    }
}

fn encode(msg: &BgpMessage, limit: MessageSizeLimit) -> Result<Vec<u8>, EncodeError> {
    msg.encode_within(AsnWidth::Four, limit)
}

#[test]
fn update_may_fill_each_limit_exactly_and_no_more() {
    for (limit, max) in [(Standard, 4096), (Extended, 65535)] {
        let bytes = encode(&update_of(max), limit).unwrap();
        assert_eq!(bytes.len(), max);
        assert_eq!(bytes[16..18], u16::try_from(max).unwrap().to_be_bytes());
        assert_eq!(
            encode(&update_of(max + 1), limit),
            Err(EncodeError::MessageTooLong {
                message_type: MessageType::Update,
                length: max + 1,
                limit: max,
            })
        );
    }
}

/// Above 65535 the header's length field would wrap.
#[test]
fn update_past_the_header_length_field_is_refused() {
    assert!(matches!(
        encode(&update_of(70_000), Extended),
        Err(EncodeError::MessageTooLong { length: 70_000, .. })
    ));
}

/// RFC 8654 §5: "if a NOTIFICATION is to be sent to a BGP speaker that has not
/// advertised the BGP Extended Message Capability, the size of the message MUST
/// NOT exceed 4,096 octets." It is still sent; its diagnostic data is cut.
#[test]
fn notification_data_is_cut_to_the_limit() {
    for (limit, max) in [(Standard, 4096), (Extended, 65535)] {
        let bytes = encode(&notification(70_000), limit).unwrap();
        assert_eq!(bytes.len(), max);
        assert_eq!(bytes[16..18], u16::try_from(max).unwrap().to_be_bytes());
        // Type 3, Cease (6), Administrative Shutdown (2), then the data.
        assert_eq!(bytes[18..21], [3, 6, 2]);
        assert!(bytes[21..].iter().all(|&b| b == 0xAB));
    }
    assert_eq!(encode(&notification(100), Standard).unwrap().len(), 121);
}

/// RFC 8654 §4: the capability applies to all messages "except for OPEN and
/// KEEPALIVE messages".
#[test]
fn open_and_keepalive_never_use_the_extended_limit() {
    assert_eq!(Extended.for_message(MessageType::Open), 4096);
    assert_eq!(Extended.for_message(MessageType::Keepalive), 4096);
    assert_eq!(Extended.for_message(MessageType::Update), 65535);
    assert_eq!(encode(&BgpMessage::Keepalive, Extended).unwrap().len(), 19);
}

/// RFC 4271 §4.2: Optional Parameters Length is one octet. One capabilities
/// parameter costs 2 octets and each capability 2 more, so a 251-octet value
/// is the largest that fits.
#[test]
fn open_optional_parameters_must_fit_one_octet() {
    let bytes = encode(&open_with(vec![unknown(251)]), Standard).unwrap();
    assert_eq!(bytes.len(), 19 + 10 + 255);
    assert_eq!(bytes[28], 255, "Opt Parm Len");
    assert_eq!(bytes[29..33], [2, 253, 200, 251]);

    assert_eq!(
        encode(&open_with(vec![unknown(252)]), Standard),
        Err(EncodeError::OptionalParametersTooLong { length: 256 })
    );
    // Two capabilities that are each valid alone.
    assert_eq!(
        encode(&open_with(vec![unknown(126), unknown(126)]), Extended),
        Err(EncodeError::OptionalParametersTooLong { length: 258 })
    );
}

/// RFC 5492 §4: Capability Length is one octet.
#[test]
fn capability_value_must_fit_one_octet() {
    assert_eq!(
        encode(&open_with(vec![unknown(256)]), Standard),
        Err(EncodeError::CapabilityTooLong {
            code: 200,
            length: 256
        })
    );
}

#[test]
fn a_decode_only_message_is_refused() {
    let msg = BgpMessage::from(MalformedUpdate {
        update: UpdateMessage {
            withdrawn: vec![],
            attributes: vec![],
            announced: vec![],
        },
        errors: vec![],
        treat_as_withdraw: true,
        session_reset: false,
        wire: vec![],
    });
    assert_eq!(encode(&msg, Standard), Err(EncodeError::NotSendable));
}

#[test]
fn a_message_within_the_limit_is_encoded_as_before() {
    let msg = BgpMessage::Update(UpdateMessage {
        withdrawn: vec![],
        attributes: vec![PathAttribute::Origin(Origin::Igp)],
        announced: vec![Nlri::new(Ipv4Addr::new(10, 0, 0, 0), 8).unwrap()],
    });
    assert_eq!(encode(&msg, Standard).unwrap(), msg.encode());
}

/// RFC 8654 §3: advertising the capability states the ability to receive.
#[test]
fn the_limit_follows_one_sides_advertisement() {
    assert_eq!(
        MessageSizeLimit::advertised_by(&[Capability::RouteRefresh, Capability::ExtendedMessage]),
        Extended
    );
    assert_eq!(
        MessageSizeLimit::advertised_by(&[Capability::RouteRefresh]),
        Standard
    );
}

/// RFC 8654 §4 and §6: only the other message types may exceed 4096 octets.
#[test]
fn an_extended_open_is_refused_on_receipt() {
    let mut bytes = vec![0xFF; 16];
    bytes.extend_from_slice(&4097_u16.to_be_bytes());
    bytes.push(1);
    bytes.resize(4097, 0);
    // A well-formed version octet, so only the length can be at fault.
    bytes[19] = 4;
    assert_eq!(
        BgpMessage::decode_with_limit(&bytes, 65535),
        Err(CodecError::InvalidLength(4097))
    );
}
