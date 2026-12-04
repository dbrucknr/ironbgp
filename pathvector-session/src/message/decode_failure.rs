//! What a message that fails to decode calls for (RFC 4271 §6).
//!
//! A [`CodecError`] says what was wrong with the bytes. The NOTIFICATION also
//! depends on which message they were, so the two are put together here, where
//! the bytes are still at hand. Whether that NOTIFICATION is the one sent then
//! depends on the session's state (§8.2.2), which the FSM decides: see
//! [`FsmInput::DecodeFailed`](crate::fsm::FsmInput::DecodeFailed).

use super::error::CodecError;
use super::header::{HEADER_LEN, MARKER, MessageType};
use super::notification::{
    MsgHeaderError, NotificationError, NotificationMessage, OpenMsgError, UpdateMsgError,
};
use super::open::BGP_VERSION;

/// RFC 4271 §6.2: "If one of the Optional Parameters in the OPEN message is
/// recognized, but is malformed, then the Error Subcode MUST be set to 0
/// (Unspecific)."
const OPEN_UNSPECIFIC: OpenMsgError = OpenMsgError::Unknown(0);

/// A received message that could not be decoded.
///
/// Obtainable only from [`Self::classify`], so the [`DecodeFailureClass`] it
/// carries always follows from the bytes received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeFailure {
    error: CodecError,
    class: DecodeFailureClass,
}

/// Which RFC 4271 §6 case a [`DecodeFailure`] is, with its NOTIFICATION.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeFailureClass {
    /// §6.1, the message header (Event 21, `BGPHeaderErr`).
    Header(NotificationMessage),
    /// §6.2, an OPEN body (Event 22, `BGPOpenMsgErr`).
    Open(NotificationMessage),
    /// §6.3, an UPDATE too broken for RFC 7606 recovery (Event 28,
    /// `UpdateMsgErr`).
    Update(NotificationMessage),
    /// A malformed NOTIFICATION. Nothing is sent back. §6.4: "the receiver
    /// cannot use a NOTIFICATION message to report this error back to the
    /// peer."
    ///
    /// Holds what could be read of it: the Error Code if its octet arrived,
    /// else 0, with subcode 0 and no data. It is not what was sent.
    Notification(NotificationMessage),
}

impl DecodeFailure {
    /// Classify `error`, raised while decoding the message that starts with
    /// `received`.
    ///
    /// `received` is the whole message, or as much of it as had arrived when
    /// its header was refused; at least the 19-octet header.
    #[must_use]
    pub fn classify(received: &[u8], error: CodecError) -> Self {
        let class = class_of(received, &error);
        Self { error, class }
    }

    /// What was wrong with the bytes.
    #[must_use]
    pub fn error(&self) -> &CodecError {
        &self.error
    }

    /// The §6 case, and the NOTIFICATION that goes with it.
    #[must_use]
    pub fn class(&self) -> &DecodeFailureClass {
        &self.class
    }

    /// What to send on a connection that has our OPEN and is waiting for the
    /// peer's (`OpenSent`). `None` sends nothing.
    ///
    /// RFC 4271 §8.2.2 `OpenSent` answers a header or OPEN error with its own
    /// NOTIFICATION, and Event 28 with "the Error Code Finite State Machine
    /// Error"; RFC 6608 §4: subcode 1, data the message type.
    pub(crate) fn reply_in_open_sent(&self) -> Option<NotificationMessage> {
        match &self.class {
            DecodeFailureClass::Header(n) | DecodeFailureClass::Open(n) => Some(n.clone()),
            DecodeFailureClass::Update(_) => Some(NotificationMessage {
                error: NotificationError::FsmErrorOpenSent,
                data: vec![MessageType::Update.as_u8()],
            }),
            DecodeFailureClass::Notification(_) => None,
        }
    }
}

impl std::fmt::Display for DecodeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for DecodeFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

fn class_of(received: &[u8], error: &CodecError) -> DecodeFailureClass {
    let message_type = received.get(HEADER_LEN - 1).copied();
    // Without the Marker the type octet means nothing.
    let marked = received.get(..MARKER.len()) == Some(&MARKER[..]);
    if marked && message_type == Some(MessageType::Notification.as_u8()) {
        let code = received.get(HEADER_LEN).copied().unwrap_or(0);
        return DecodeFailureClass::Notification(NotificationMessage {
            error: NotificationError::from_codes(code, 0),
            data: Vec::new(),
        });
    }

    let header = |error, data| {
        DecodeFailureClass::Header(NotificationMessage {
            error: NotificationError::MessageHeader(error),
            data,
        })
    };
    match error {
        CodecError::InvalidMarker => header(MsgHeaderError::ConnectionNotSynchronized, vec![]),
        // §6.1: "The Data field MUST contain the erroneous Length field."
        CodecError::InvalidLength(length) => header(
            MsgHeaderError::BadMessageLength,
            length.to_be_bytes().to_vec(),
        ),
        // §6.1: "The Data field MUST contain the erroneous Type field."
        CodecError::UnknownMessageType(t) => header(MsgHeaderError::BadMessageType, vec![*t]),
        _ if message_type == Some(MessageType::Update.as_u8()) => {
            DecodeFailureClass::Update(NotificationMessage {
                error: NotificationError::UpdateMessage(update_subcode(
                    received.get(HEADER_LEN..).unwrap_or_default(),
                )),
                data: Vec::new(),
            })
        }
        // Everything left is the body of an OPEN: a KEEPALIVE has none, and a
        // ROUTE-REFRESH of the wrong size is `InvalidLength`.
        _ => DecodeFailureClass::Open(open_error(error)),
    }
}

/// RFC 4271 §6.2.
fn open_error(error: &CodecError) -> NotificationMessage {
    let (subcode, data) = match error {
        // "The Data field is a 2-octet unsigned integer, which indicates the
        // largest, locally-supported version number less than the version the
        // remote BGP peer bid ..., or ... the smallest". With one supported
        // version, both are it.
        CodecError::UnsupportedVersion(_) => (
            OpenMsgError::UnsupportedVersionNumber,
            u16::from(BGP_VERSION).to_be_bytes().to_vec(),
        ),
        CodecError::UnsupportedOptionalParameter { .. } => {
            (OpenMsgError::UnsupportedOptionalParameter, Vec::new())
        }
        _ => (OPEN_UNSPECIFIC, Vec::new()),
    };
    NotificationMessage {
        error: NotificationError::OpenMessage(subcode),
        data,
    }
}

/// The subcode for an UPDATE whose `body` could not be taken apart.
///
/// RFC 4271 §6.3, kept by RFC 7606 §3 (b): lengths that exceed the message are
/// a Malformed Attribute List. §6.3 and RFC 7606 §3 (i): a syntactically
/// incorrect NLRI or Withdrawn Routes field is an Invalid Network Field.
/// Nothing else in an UPDATE fails to decode: what is wrong inside the
/// attribute block is judged under RFC 7606. Malformed Attribute List is the
/// answer should that change.
fn update_subcode(body: &[u8]) -> UpdateMsgError {
    let Some((withdrawn, rest)) = split_length_prefixed(body) else {
        return UpdateMsgError::MalformedAttributeList;
    };
    let Some((_attributes, nlri)) = split_length_prefixed(rest) else {
        return UpdateMsgError::MalformedAttributeList;
    };
    if is_ipv4_nlri_list(withdrawn) && is_ipv4_nlri_list(nlri) {
        UpdateMsgError::MalformedAttributeList
    } else {
        UpdateMsgError::InvalidNetworkField
    }
}

/// A two-octet length, that many octets, and what follows them.
fn split_length_prefixed(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let (length, rest) = bytes.split_first_chunk::<2>()?;
    rest.split_at_checked(usize::from(u16::from_be_bytes(*length)))
}

/// RFC 7606 §5.3: the field is syntactically incorrect if "The length of any
/// of the included NLRI is greater than 32", or "the length of the last NLRI
/// found exceeds the amount of unconsumed data remaining in the field."
fn is_ipv4_nlri_list(mut field: &[u8]) -> bool {
    while let Some((&bits, rest)) = field.split_first() {
        if bits > 32 {
            return false;
        }
        let Some(rest) = rest.get(usize::from(bits).div_ceil(8)..) else {
            return false;
        };
        field = rest;
    }
    true
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::message::{BgpMessage, MAX_LEN};

    fn frame(message_type: u8, body: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0xFF; 16];
        bytes.extend(u16::try_from(19 + body.len()).unwrap().to_be_bytes());
        bytes.push(message_type);
        bytes.extend(body);
        bytes
    }

    /// Decode, and classify the refusal.
    fn failure(bytes: &[u8]) -> DecodeFailure {
        let error = BgpMessage::decode_with_limit(bytes, MAX_LEN).expect_err("it decoded");
        DecodeFailure::classify(bytes, error)
    }

    fn header_notification(error: MsgHeaderError, data: &[u8]) -> DecodeFailureClass {
        DecodeFailureClass::Header(NotificationMessage {
            error: NotificationError::MessageHeader(error),
            data: data.to_vec(),
        })
    }

    /// RFC 4271 §6.1, the three header subcodes and their Data.
    #[test]
    fn header_errors_have_their_subcode_and_data() {
        let mut marker = frame(4, &[]);
        marker[3] = 0;
        assert_eq!(
            *failure(&marker).class(),
            header_notification(MsgHeaderError::ConnectionNotSynchronized, &[])
        );
        assert_eq!(
            *failure(&frame(9, &[])).class(),
            header_notification(MsgHeaderError::BadMessageType, &[9])
        );
        // A KEEPALIVE of 20 octets.
        assert_eq!(
            *failure(&frame(4, &[0])).class(),
            header_notification(MsgHeaderError::BadMessageLength, &[0, 20])
        );
    }

    /// §6.1: "if the Length field of an OPEN message is less than the minimum
    /// length ... or ... of an UPDATE message ..." (29 and 23 octets, §4.2 and
    /// §4.3). RFC 2918 §3 makes a ROUTE-REFRESH 23.
    #[test]
    fn each_type_has_its_minimum_length() {
        for (message_type, minimum) in [(1, 29_u16), (2, 23), (5, 23)] {
            let short = frame(message_type, &vec![4; usize::from(minimum) - 20]);
            assert_eq!(
                *failure(&short).class(),
                header_notification(
                    MsgHeaderError::BadMessageLength,
                    &(minimum - 1).to_be_bytes()
                ),
                "type {message_type}"
            );
        }
    }

    /// §6.4: nothing is sent for a NOTIFICATION, whatever was wrong with it:
    /// a missing Subcode, no body, or a length over the session's limit.
    #[test]
    fn a_notification_is_never_answered() {
        let cease_without_subcode = failure(&frame(3, &[6]));
        let empty = failure(&frame(3, &[]));
        let oversized =
            DecodeFailure::classify(&frame(3, &[6, 4]), CodecError::InvalidLength(5000));
        for (failure, code) in [(cease_without_subcode, 6), (empty, 0), (oversized, 6)] {
            assert_eq!(
                *failure.class(),
                DecodeFailureClass::Notification(NotificationMessage {
                    error: NotificationError::from_codes(code, 0),
                    data: vec![],
                })
            );
            assert_eq!(failure.reply_in_open_sent(), None);
        }
    }

    /// With the Marker wrong, the octet in the type position is not a type.
    #[test]
    fn a_bad_marker_is_a_header_error_whatever_follows() {
        let mut bytes = frame(3, &[6, 2]);
        bytes[0] = 0;
        assert_eq!(
            *failure(&bytes).class(),
            header_notification(MsgHeaderError::ConnectionNotSynchronized, &[])
        );
    }

    /// An independent reading of RFC 7606 §5.3 for an IPv4 NLRI field.
    fn model_nlri_ok(field: &[u8]) -> bool {
        let mut at = 0;
        while at < field.len() {
            let bits = usize::from(field[at]);
            at += 1 + bits.div_ceil(8);
            if bits > 32 || at > field.len() {
                return false;
            }
        }
        true
    }

    proptest! {
        /// Whatever the octets, a refused message is classified without a
        /// panic, and into the case its type octet says.
        #[test]
        fn prop_classification_follows_the_message_type(
            message_type in any::<u8>(),
            body in proptest::collection::vec(any::<u8>(), 0..64),
        ) {
            let bytes = frame(message_type, &body);
            let Err(error) = BgpMessage::decode_with_limit(&bytes, MAX_LEN) else {
                return Ok(());
            };
            match DecodeFailure::classify(&bytes, error).class() {
                DecodeFailureClass::Header(n) => {
                    prop_assert!(matches!(n.error, NotificationError::MessageHeader(_)));
                    prop_assert_ne!(message_type, 3);
                }
                DecodeFailureClass::Open(n) => {
                    prop_assert!(matches!(n.error, NotificationError::OpenMessage(_)));
                    prop_assert_eq!(message_type, 1);
                }
                DecodeFailureClass::Update(n) => {
                    prop_assert!(matches!(n.error, NotificationError::UpdateMessage(_)));
                    prop_assert_eq!(message_type, 2);
                }
                DecodeFailureClass::Notification(_) => prop_assert_eq!(message_type, 3),
            }
        }

        /// Invalid Network Field exactly when the lengths fit the message and
        /// one of the two prefix fields is broken (RFC 4271 §6.3).
        #[test]
        fn prop_update_subcode_matches_the_rfc(
            withdrawn in proptest::collection::vec(0u8..40, 0..12),
            nlri in proptest::collection::vec(0u8..40, 0..12),
        ) {
            let mut body = u16::try_from(withdrawn.len()).unwrap().to_be_bytes().to_vec();
            body.extend(&withdrawn);
            body.extend([0, 0]);
            body.extend(&nlri);

            let expected = if model_nlri_ok(&withdrawn) && model_nlri_ok(&nlri) {
                UpdateMsgError::MalformedAttributeList
            } else {
                UpdateMsgError::InvalidNetworkField
            };
            prop_assert_eq!(update_subcode(&body), expected);
        }
    }
}
