use super::error::CodecError;
use super::header::{MessageType, encode_header};
use super::shutdown::ShutdownCommunication;
use super::{Cursor, Writer};

/// A BGP NOTIFICATION message (type 3).
///
/// Sent when a BGP speaker detects an error. After sending a NOTIFICATION,
/// the TCP connection is closed immediately. The `data` field carries optional
/// diagnostic bytes — for example, the malformed attribute that caused the
/// error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationMessage {
    pub error: NotificationError,
    /// Optional diagnostic payload (e.g. the offending attribute bytes).
    pub data: Vec<u8>,
}

impl NotificationMessage {
    /// A Cease / Hard Reset carrying this NOTIFICATION (RFC 8538 §3.1).
    ///
    /// The data field is this message's error code, subcode and data. Between
    /// speakers that exchanged the "N" bit, a Hard Reset ends the session
    /// without Graceful Restart; any other NOTIFICATION does not (§4).
    #[must_use]
    pub fn into_hard_reset(self) -> Self {
        let (code, subcode) = self.error.as_codes();
        let mut data = vec![code, subcode];
        data.extend(self.data);
        Self {
            error: NotificationError::Cease(CeaseError::HardReset),
            data,
        }
    }

    pub(super) fn decode(cur: &mut Cursor<'_>) -> Result<Self, CodecError> {
        let code = cur.read_u8()?;
        let subcode = cur.read_u8()?;
        let data = cur.read_remaining().to_vec();
        Ok(Self {
            error: NotificationError::from_codes(code, subcode),
            data,
        })
    }

    pub(super) fn encode(&self) -> Vec<u8> {
        let mut body = Writer::new();
        let (code, subcode) = self.error.as_codes();
        body.put_u8(code);
        body.put_u8(subcode);
        body.put_slice(&self.data);
        let body = body.finish();

        let mut w = Writer::new();
        encode_header(&mut w, MessageType::Notification, body.len());
        w.put_slice(&body);
        w.finish()
    }
}

/// The typed error carried in a NOTIFICATION message.
///
/// Maps the two-byte (code, subcode) wire representation to a structured Rust
/// enum. Codes and subcodes not listed in the RFCs are preserved in the
/// `Unknown` variant so that diagnostic data is never silently discarded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationError {
    /// Error code 1 — problems with the message header.
    MessageHeader(MsgHeaderError),
    /// Error code 2 — problems with an OPEN message.
    OpenMessage(OpenMsgError),
    /// Error code 3 — problems with an UPDATE message.
    UpdateMessage(UpdateMsgError),
    /// Error code 4 — no KEEPALIVE or UPDATE received within the hold time.
    HoldTimerExpired,
    /// Error code 5 subcode 0 — FSM error, unspecified.
    FsmError,
    /// Error code 5 subcode 1 — unexpected message received in `OpenSent`
    /// state (RFC 4271 §6.5).
    FsmErrorOpenSent,
    /// Error code 5 subcode 2 — unexpected message received in `OpenConfirm`
    /// state (RFC 4271 §6.5).
    FsmErrorOpenConfirm,
    /// Error code 5 subcode 3 — unexpected message received in `Established`
    /// state (RFC 4271 §6.5).
    FsmErrorEstablished,
    /// Error code 6 — operator-initiated or policy-driven session teardown
    /// (RFC 4486).
    Cease(CeaseError),
    /// Error code 8 — the local system could not send any BGP message for the
    /// `SendHoldTime` (RFC 9687). The subcode "is set to 0 and is not used",
    /// and no data is appended (§6).
    SendHoldTimerExpired,
    /// Any (code, subcode) pair not recognised above.
    Unknown { code: u8, subcode: u8 },
}

impl NotificationError {
    pub(crate) fn from_codes(code: u8, subcode: u8) -> Self {
        match code {
            1 => Self::MessageHeader(MsgHeaderError::from_u8(subcode)),
            2 => Self::OpenMessage(OpenMsgError::from_u8(subcode)),
            3 => Self::UpdateMessage(UpdateMsgError::from_u8(subcode)),
            4 => Self::HoldTimerExpired,
            5 => match subcode {
                1 => Self::FsmErrorOpenSent,
                2 => Self::FsmErrorOpenConfirm,
                3 => Self::FsmErrorEstablished,
                _ => Self::FsmError,
            },
            6 => Self::Cease(CeaseError::from_u8(subcode)),
            8 => Self::SendHoldTimerExpired,
            _ => Self::Unknown { code, subcode },
        }
    }

    pub(super) fn as_codes(&self) -> (u8, u8) {
        match self {
            Self::MessageHeader(s) => (1, s.as_u8()),
            Self::OpenMessage(s) => (2, s.as_u8()),
            Self::UpdateMessage(s) => (3, s.as_u8()),
            Self::HoldTimerExpired => (4, 0),
            Self::FsmError => (5, 0),
            Self::FsmErrorOpenSent => (5, 1),
            Self::FsmErrorOpenConfirm => (5, 2),
            Self::FsmErrorEstablished => (5, 3),
            Self::Cease(s) => (6, s.as_u8()),
            Self::SendHoldTimerExpired => (8, 0),
            Self::Unknown { code, subcode } => (*code, *subcode),
        }
    }
}

/// Subcodes for Message Header Error (code 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsgHeaderError {
    ConnectionNotSynchronized,
    BadMessageLength,
    BadMessageType,
    Unknown(u8),
}

impl MsgHeaderError {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::ConnectionNotSynchronized,
            2 => Self::BadMessageLength,
            3 => Self::BadMessageType,
            _ => Self::Unknown(v),
        }
    }

    fn as_u8(self) -> u8 {
        match self {
            Self::ConnectionNotSynchronized => 1,
            Self::BadMessageLength => 2,
            Self::BadMessageType => 3,
            Self::Unknown(v) => v,
        }
    }
}

/// Subcodes for OPEN Message Error (code 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenMsgError {
    UnsupportedVersionNumber,
    BadPeerAs,
    BadBgpIdentifier,
    UnsupportedOptionalParameter,
    UnacceptableHoldTime,
    UnsupportedCapability,
    /// RFC 9234 §5.1: the two sides' BGP Role capabilities are not a valid
    /// complementary pair (or one side sent Role but expected a specific
    /// value that didn't match).
    RoleMismatch,
    Unknown(u8),
}

impl OpenMsgError {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::UnsupportedVersionNumber,
            2 => Self::BadPeerAs,
            3 => Self::BadBgpIdentifier,
            4 => Self::UnsupportedOptionalParameter,
            6 => Self::UnacceptableHoldTime,
            7 => Self::UnsupportedCapability,
            11 => Self::RoleMismatch,
            _ => Self::Unknown(v),
        }
    }

    fn as_u8(self) -> u8 {
        match self {
            Self::UnsupportedVersionNumber => 1,
            Self::BadPeerAs => 2,
            Self::BadBgpIdentifier => 3,
            Self::UnsupportedOptionalParameter => 4,
            Self::UnacceptableHoldTime => 6,
            Self::UnsupportedCapability => 7,
            Self::RoleMismatch => 11,
            Self::Unknown(v) => v,
        }
    }
}

/// Subcodes for UPDATE Message Error (code 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateMsgError {
    MalformedAttributeList,
    UnrecognizedWellKnownAttribute,
    MissingWellKnownAttribute,
    AttributeFlagsError,
    AttributeLengthError,
    InvalidOriginAttribute,
    InvalidNextHopAttribute,
    OptionalAttributeError,
    InvalidNetworkField,
    MalformedAsPath,
    Unknown(u8),
}

impl UpdateMsgError {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::MalformedAttributeList,
            2 => Self::UnrecognizedWellKnownAttribute,
            3 => Self::MissingWellKnownAttribute,
            4 => Self::AttributeFlagsError,
            5 => Self::AttributeLengthError,
            6 => Self::InvalidOriginAttribute,
            8 => Self::InvalidNextHopAttribute,
            9 => Self::OptionalAttributeError,
            10 => Self::InvalidNetworkField,
            11 => Self::MalformedAsPath,
            _ => Self::Unknown(v),
        }
    }

    fn as_u8(self) -> u8 {
        match self {
            Self::MalformedAttributeList => 1,
            Self::UnrecognizedWellKnownAttribute => 2,
            Self::MissingWellKnownAttribute => 3,
            Self::AttributeFlagsError => 4,
            Self::AttributeLengthError => 5,
            Self::InvalidOriginAttribute => 6,
            Self::InvalidNextHopAttribute => 8,
            Self::OptionalAttributeError => 9,
            Self::InvalidNetworkField => 10,
            Self::MalformedAsPath => 11,
            Self::Unknown(v) => v,
        }
    }
}

/// Subcodes for Cease NOTIFICATION (code 6, RFC 4486).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CeaseError {
    MaximumNumberOfPrefixesReached,
    AdministrativeShutdown,
    PeerDeconfigured,
    AdministrativeReset,
    ConnectionRejected,
    OtherConfigurationChange,
    ConnectionCollisionResolution,
    OutOfResources,
    HardReset,
    BfdDown,
    Unknown(u8),
}

impl CeaseError {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::MaximumNumberOfPrefixesReached,
            2 => Self::AdministrativeShutdown,
            3 => Self::PeerDeconfigured,
            4 => Self::AdministrativeReset,
            5 => Self::ConnectionRejected,
            6 => Self::OtherConfigurationChange,
            7 => Self::ConnectionCollisionResolution,
            8 => Self::OutOfResources,
            9 => Self::HardReset,
            10 => Self::BfdDown,
            _ => Self::Unknown(v),
        }
    }

    fn as_u8(self) -> u8 {
        match self {
            Self::MaximumNumberOfPrefixesReached => 1,
            Self::AdministrativeShutdown => 2,
            Self::PeerDeconfigured => 3,
            Self::AdministrativeReset => 4,
            Self::ConnectionRejected => 5,
            Self::OtherConfigurationChange => 6,
            Self::ConnectionCollisionResolution => 7,
            Self::OutOfResources => 8,
            Self::HardReset => 9,
            Self::BfdDown => 10,
            Self::Unknown(v) => v,
        }
    }
}

/// The longest Shutdown Communication to send. RFC 9003 §3 allows 255 octets
/// toward a peer known to support RFC 9003; nothing tells us that a peer does,
/// and otherwise it "SHOULD NOT be longer than 128 octets".
const MAX_SHUTDOWN_COMMUNICATION_LEN: u8 = 128;

/// Encode a UTF-8 reason string into a CEASE NOTIFICATION `data` field per RFC 9003 §2.
///
/// Wire format: one length byte followed by the UTF-8 string bytes.
/// A longer string is cut to the whole characters that fit in 128 bytes, so
/// the field is always the valid UTF-8 that §2 requires. `pathvectord` never
/// relies on the cut: every message it sends is a `ShutdownMessage`, refused
/// when the configuration is read if over 128 bytes (issue #341).
#[must_use]
pub fn encode_shutdown_message(msg: &str) -> Vec<u8> {
    let mut end = msg.len().min(usize::from(MAX_SHUTDOWN_COMMUNICATION_LEN));
    while !msg.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = Vec::with_capacity(1 + end);
    #[allow(clippy::cast_possible_truncation)]
    out.push(end as u8);
    out.extend_from_slice(&msg.as_bytes()[..end]);
    out
}

/// Decode a RFC 9003 shutdown reason from the `data` field of a CEASE NOTIFICATION.
///
/// Returns `None` if the data is empty, the Length is more than the octets that
/// follow it, or those it covers are not valid UTF-8. A Length of zero is the
/// empty string. [`ShutdownCommunication`] tells these apart.
#[must_use]
pub fn decode_shutdown_message(data: &[u8]) -> Option<String> {
    match ShutdownCommunication::parse(data) {
        ShutdownCommunication::Text(text) => Some(text.to_owned()),
        ShutdownCommunication::Absent => (!data.is_empty()).then(String::new),
        ShutdownCommunication::Truncated { .. } | ShutdownCommunication::InvalidUtf8(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn roundtrip(msg: &NotificationMessage) -> NotificationMessage {
        let encoded = msg.encode();
        // Strip the 19-byte header before passing to decode.
        let mut cur = Cursor::new(&encoded[19..]);
        NotificationMessage::decode(&mut cur).unwrap()
    }

    #[test]
    fn test_hold_timer_expired_roundtrip() {
        let msg = NotificationMessage {
            error: NotificationError::HoldTimerExpired,
            data: vec![],
        };
        assert_eq!(roundtrip(&msg), msg);
    }

    #[test]
    fn test_cease_admin_shutdown_roundtrip() {
        let msg = NotificationMessage {
            error: NotificationError::Cease(CeaseError::AdministrativeShutdown),
            data: b"going down for maintenance".to_vec(),
        };
        assert_eq!(roundtrip(&msg), msg);
    }

    #[test]
    fn test_update_error_roundtrip() {
        let msg = NotificationMessage {
            error: NotificationError::UpdateMessage(UpdateMsgError::MalformedAsPath),
            data: vec![0xDE, 0xAD],
        };
        assert_eq!(roundtrip(&msg), msg);
    }

    #[test]
    fn test_role_mismatch_encodes_as_code_2_subcode_11() {
        // RFC 9234 §5.1 mandates NOTIFICATION code 2 (OPEN Message Error),
        // subcode 11 (Role Mismatch) — assert the exact wire bytes, not just
        // encode/decode symmetry.
        let msg = NotificationMessage {
            error: NotificationError::OpenMessage(OpenMsgError::RoleMismatch),
            data: vec![],
        };
        let encoded = msg.encode();
        // 19-byte header, then 1 byte code, 1 byte subcode.
        assert_eq!(encoded[19], 2, "error code must be 2 (OPEN Message Error)");
        assert_eq!(encoded[20], 11, "subcode must be 11 (Role Mismatch)");
    }

    /// RFC 9687 §9: error code 8, "Send Hold Timer Expired". §6: "The
    /// subcode ... is set to 0 and is not used; no additional data is to be
    /// appended".
    #[test]
    fn test_send_hold_timer_expired_is_code_8_subcode_0_without_data() {
        let msg = NotificationMessage {
            error: NotificationError::SendHoldTimerExpired,
            data: vec![],
        };
        let encoded = msg.encode();
        assert_eq!(encoded.len(), 21);
        assert_eq!(&encoded[19..], &[8, 0]);
        assert_eq!(roundtrip(&msg), msg);
        // "not used": a peer's non-zero subcode does not change the meaning.
        let mut cur = Cursor::new(&[8, 3]);
        assert_eq!(
            NotificationMessage::decode(&mut cur).unwrap().error,
            NotificationError::SendHoldTimerExpired
        );
    }

    #[test]
    fn test_unknown_code_preserved() {
        let msg = NotificationMessage {
            error: NotificationError::Unknown {
                code: 42,
                subcode: 7,
            },
            data: vec![],
        };
        assert_eq!(roundtrip(&msg), msg);
    }

    #[test]
    fn test_encoded_length() {
        // NOTIFICATION header(19) + code(1) + subcode(1) + no data = 21 bytes.
        let msg = NotificationMessage {
            error: NotificationError::HoldTimerExpired,
            data: vec![],
        };
        assert_eq!(msg.encode().len(), 21);
    }

    #[test]
    fn test_header_marker_is_correct() {
        let msg = NotificationMessage {
            error: NotificationError::FsmError,
            data: vec![],
        };
        let encoded = msg.encode();
        assert!(encoded[..16].iter().all(|&b| b == 0xFF));
    }

    // ── MessageHeader subcodes ────────────────────────────────────────────────

    #[test]
    fn test_msg_header_error_roundtrips() {
        let cases = [
            NotificationError::MessageHeader(MsgHeaderError::ConnectionNotSynchronized),
            NotificationError::MessageHeader(MsgHeaderError::BadMessageLength),
            NotificationError::MessageHeader(MsgHeaderError::BadMessageType),
            NotificationError::MessageHeader(MsgHeaderError::Unknown(9)),
        ];
        for error in cases {
            let msg = NotificationMessage {
                error,
                data: vec![],
            };
            assert_eq!(roundtrip(&msg), msg);
        }
    }

    // ── OpenMessage subcodes ──────────────────────────────────────────────────

    #[test]
    fn test_open_msg_error_roundtrips() {
        let cases = [
            NotificationError::OpenMessage(OpenMsgError::UnsupportedVersionNumber),
            NotificationError::OpenMessage(OpenMsgError::BadPeerAs),
            NotificationError::OpenMessage(OpenMsgError::BadBgpIdentifier),
            NotificationError::OpenMessage(OpenMsgError::UnsupportedOptionalParameter),
            NotificationError::OpenMessage(OpenMsgError::UnacceptableHoldTime),
            NotificationError::OpenMessage(OpenMsgError::UnsupportedCapability),
            NotificationError::OpenMessage(OpenMsgError::RoleMismatch),
            NotificationError::OpenMessage(OpenMsgError::Unknown(9)),
        ];
        for error in cases {
            let msg = NotificationMessage {
                error,
                data: vec![],
            };
            assert_eq!(roundtrip(&msg), msg);
        }
    }

    // ── FsmError ──────────────────────────────────────────────────────────────

    #[test]
    fn test_fsm_error_roundtrip() {
        let msg = NotificationMessage {
            error: NotificationError::FsmError,
            data: vec![],
        };
        assert_eq!(roundtrip(&msg), msg);
    }

    #[test]
    fn test_fsm_error_subcodes_roundtrip() {
        let cases = [
            NotificationError::FsmError,
            NotificationError::FsmErrorOpenSent,
            NotificationError::FsmErrorOpenConfirm,
            NotificationError::FsmErrorEstablished,
        ];
        for error in cases {
            let msg = NotificationMessage {
                error,
                data: vec![],
            };
            assert_eq!(roundtrip(&msg), msg);
        }
    }

    // ── UpdateMessage subcodes ────────────────────────────────────────────────

    #[test]
    fn test_update_msg_error_all_variants_roundtrip() {
        let cases = [
            NotificationError::UpdateMessage(UpdateMsgError::MalformedAttributeList),
            NotificationError::UpdateMessage(UpdateMsgError::UnrecognizedWellKnownAttribute),
            NotificationError::UpdateMessage(UpdateMsgError::MissingWellKnownAttribute),
            NotificationError::UpdateMessage(UpdateMsgError::AttributeFlagsError),
            NotificationError::UpdateMessage(UpdateMsgError::AttributeLengthError),
            NotificationError::UpdateMessage(UpdateMsgError::InvalidOriginAttribute),
            NotificationError::UpdateMessage(UpdateMsgError::InvalidNextHopAttribute),
            NotificationError::UpdateMessage(UpdateMsgError::OptionalAttributeError),
            NotificationError::UpdateMessage(UpdateMsgError::InvalidNetworkField),
            NotificationError::UpdateMessage(UpdateMsgError::MalformedAsPath),
            NotificationError::UpdateMessage(UpdateMsgError::Unknown(99)),
        ];
        for error in cases {
            let msg = NotificationMessage {
                error,
                data: vec![],
            };
            assert_eq!(roundtrip(&msg), msg);
        }
    }

    // ── Cease subcodes ────────────────────────────────────────────────────────

    #[test]
    fn test_cease_all_variants_roundtrip() {
        let cases = [
            NotificationError::Cease(CeaseError::MaximumNumberOfPrefixesReached),
            NotificationError::Cease(CeaseError::AdministrativeShutdown),
            NotificationError::Cease(CeaseError::PeerDeconfigured),
            NotificationError::Cease(CeaseError::AdministrativeReset),
            NotificationError::Cease(CeaseError::ConnectionRejected),
            NotificationError::Cease(CeaseError::OtherConfigurationChange),
            NotificationError::Cease(CeaseError::ConnectionCollisionResolution),
            NotificationError::Cease(CeaseError::OutOfResources),
            NotificationError::Cease(CeaseError::HardReset),
            NotificationError::Cease(CeaseError::BfdDown),
            NotificationError::Cease(CeaseError::Unknown(42)),
        ];
        for error in cases {
            let msg = NotificationMessage {
                error,
                data: vec![],
            };
            assert_eq!(roundtrip(&msg), msg);
        }
    }

    // ── RFC 9003 shutdown message helpers ─────────────────────────────────────

    #[test]
    fn test_rfc9003_encode_decode_roundtrip() {
        let reason = "going down for maintenance";
        let data = encode_shutdown_message(reason);
        assert_eq!(data[0] as usize, reason.len());
        assert_eq!(decode_shutdown_message(&data).unwrap(), reason);
    }

    #[test]
    fn test_rfc9003_message_truncated_to_128_bytes() {
        let long_msg = "x".repeat(200);
        let data = encode_shutdown_message(&long_msg);
        assert_eq!(data[0], 128);
        assert_eq!(data.len(), 129);
        let decoded = decode_shutdown_message(&data).unwrap();
        assert_eq!(decoded.len(), 128);
    }

    /// RFC 9003 §2: "the Shutdown Communication field MUST be encoded using
    /// UTF-8", and Length is its size "in octets". The input is 129 octets, so
    /// the 128th octet falls inside the last two-octet character, which has to
    /// be left out whole.
    #[test]
    fn test_rfc9003_truncation_does_not_split_a_character() {
        let reason = format!("a{}", "é".repeat(64));
        assert_eq!(reason.len(), 129);

        let data = encode_shutdown_message(&reason);

        let expected = format!("a{}", "é".repeat(63));
        assert_eq!(data[0], 127);
        assert_eq!(&data[1..], expected.as_bytes());
        assert_eq!(decode_shutdown_message(&data), Some(expected));
    }

    /// RFC 9003 §2 (UTF-8) and §3 (at most 128 octets to a peer not known to
    /// support RFC 9003): for each multi-octet width, and each number of that
    /// character's octets that would still fit below the limit.
    #[test]
    fn test_rfc9003_truncation_at_every_offset_into_a_character() {
        for ch in ['é', '€', '🦀'] {
            for fits in 0..=ch.len_utf8() {
                let head = "a".repeat(128 - fits);
                let data = encode_shutdown_message(&format!("{head}{ch}tail"));

                let expected = if fits == ch.len_utf8() {
                    format!("{head}{ch}")
                } else {
                    head
                };
                assert_eq!(usize::from(data[0]), expected.len(), "{ch} {fits}");
                assert_eq!(&data[1..], expected.as_bytes(), "{ch} {fits}");
            }
        }
    }

    #[test]
    fn test_rfc9003_empty_data_returns_none() {
        assert!(decode_shutdown_message(&[]).is_none());
    }

    #[test]
    fn test_rfc9003_shutdown_notification_roundtrips() {
        let reason = "planned maintenance";
        let msg = NotificationMessage {
            error: NotificationError::Cease(CeaseError::AdministrativeShutdown),
            data: encode_shutdown_message(reason),
        };
        let decoded = roundtrip(&msg);
        assert_eq!(decoded, msg);
        assert_eq!(decode_shutdown_message(&decoded.data).unwrap(), reason);
    }

    #[test]
    fn test_rfc9003_admin_reset_roundtrips() {
        let reason = "config reload";
        let msg = NotificationMessage {
            error: NotificationError::Cease(CeaseError::AdministrativeReset),
            data: encode_shutdown_message(reason),
        };
        let decoded = roundtrip(&msg);
        assert_eq!(decode_shutdown_message(&decoded.data).unwrap(), reason);
    }

    /// RFC 8538 §3.1: "the data portion of the NOTIFICATION message is encoded
    /// as follows: | `ErrCode` | Subcode | Data", under Cease (6) / Hard Reset (9).
    #[test]
    fn hard_reset_encapsulates_the_notification_it_replaces() {
        let reset = NotificationMessage {
            error: NotificationError::Cease(CeaseError::AdministrativeShutdown),
            data: encode_shutdown_message("bye"),
        }
        .into_hard_reset();

        let wire = reset.encode();
        // After the 19-octet header: 6, 9, then 6, 2 and the original data.
        assert_eq!(wire[19..], [6, 9, 6, 2, 3, b'b', b'y', b'e']);
        assert_eq!(roundtrip(&reset), reset);
    }

    proptest! {
        /// Any string: the result is a Length octet followed by that many
        /// octets (RFC 9003 §2) of valid UTF-8, at most 128 (§3), holding the
        /// longest run of whole leading characters that fits.
        #[test]
        fn prop_rfc9003_encode_keeps_longest_whole_character_prefix(
            chars in proptest::collection::vec(any::<char>(), 0..200),
        ) {
            let reason: String = chars.into_iter().collect();

            let data = encode_shutdown_message(&reason);

            prop_assert_eq!(usize::from(data[0]), data.len() - 1);
            prop_assert!(data.len() - 1 <= 128);
            let sent = std::str::from_utf8(&data[1..]);
            prop_assert!(sent.is_ok(), "invalid UTF-8: {:?}", &data[1..]);
            let sent = sent.unwrap();
            prop_assert!(reason.starts_with(sent));
            if let Some(next) = reason[sent.len()..].chars().next() {
                prop_assert!(sent.len() + next.len_utf8() > 128);
            }
        }
    }
}
