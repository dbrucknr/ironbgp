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
    /// Error code 4 subcode 0 — no KEEPALIVE or UPDATE received within the
    /// hold time. A received code 4 with any other subcode is
    /// [`Self::Unknown`], so the peer's subcode is logged as sent.
    HoldTimerExpired,
    /// Error code 5 subcode 0 — FSM error, unspecified. A received code 5
    /// with a subcode RFC 6608 does not register (4 to 255) is
    /// [`Self::Unknown`].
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
    /// Any (code, subcode) pair not recognised above, including an
    /// unregistered subcode of Hold Timer Expired or Finite State Machine
    /// Error.
    Unknown { code: u8, subcode: u8 },
}

impl NotificationError {
    pub(crate) fn from_codes(code: u8, subcode: u8) -> Self {
        match code {
            1 => Self::MessageHeader(MsgHeaderError::from_u8(subcode)),
            2 => Self::OpenMessage(OpenMsgError::from_u8(subcode)),
            3 => Self::UpdateMessage(UpdateMsgError::from_u8(subcode)),
            // RFC 4271 §4.5 defines no subcode for Hold Timer Expired, so only
            // 0 (Unspecific) is the variant; any other is kept as received.
            4 if subcode == 0 => Self::HoldTimerExpired,
            // RFC 6608 §3 registers 0 to 3; 4 to 255 are kept as received.
            5 => match subcode {
                0 => Self::FsmError,
                1 => Self::FsmErrorOpenSent,
                2 => Self::FsmErrorOpenConfirm,
                3 => Self::FsmErrorEstablished,
                _ => Self::Unknown { code, subcode },
            },
            6 => Self::Cease(CeaseError::from_u8(subcode)),
            8 => Self::SendHoldTimerExpired,
            _ => Self::Unknown { code, subcode },
        }
    }

    /// The (Error Code, Error Subcode) pair this error is sent as.
    #[must_use]
    pub fn codes(&self) -> (u8, u8) {
        self.as_codes()
    }

    /// The registered name of the Error Code (RFC 4271 §4.5, and the IANA "BGP
    /// Error (Notification) Codes" registry for codes added later), or
    /// `"Unknown"`. Written to the log, so that an operator need not decode
    /// the numbers.
    #[must_use]
    pub fn code_name(&self) -> &'static str {
        code_name(self.as_codes().0)
    }

    /// The registered name of the Error Subcode under this Error Code, or
    /// `"Unknown"`. A code with no subcodes of its own (Hold Timer Expired,
    /// Send Hold Timer Expired) names subcode 0 `"Unspecific"`: RFC 4271 §4.5,
    /// "If no appropriate Error Subcode is defined, then a zero (Unspecific)
    /// value is used".
    #[must_use]
    pub fn subcode_name(&self) -> &'static str {
        let (code, subcode) = self.as_codes();
        subcode_name(code, subcode)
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

/// Error Code names: RFC 4271 §4.5 for 1 to 6, RFC 7313 for 7, RFC 9687 for 8.
fn code_name(code: u8) -> &'static str {
    match code {
        1 => "Message Header Error",
        2 => "OPEN Message Error",
        3 => "UPDATE Message Error",
        4 => "Hold Timer Expired",
        5 => "Finite State Machine Error",
        6 => "Cease",
        7 => "ROUTE-REFRESH Message Error",
        8 => "Send Hold Timer Expired",
        _ => "Unknown",
    }
}

/// Error Subcode names, by code: RFC 4271 §4.5 (codes 1 to 3, and "zero
/// (Unspecific)"), RFC 5492 (OPEN 7), RFC 9234 (OPEN 11), RFC 6608 (code 5),
/// RFC 4486 §3 with RFC 8538 and RFC 9384 (code 6), RFC 7313 (code 7). Values
/// the IANA registries mark deprecated or reserved are `"Unknown"`.
fn subcode_name(code: u8, subcode: u8) -> &'static str {
    match (code, subcode) {
        (1..=4 | 8, 0) => "Unspecific",
        (1, 1) => "Connection Not Synchronized",
        (1, 2) => "Bad Message Length",
        (1, 3) => "Bad Message Type",
        (2, 1) => "Unsupported Version Number",
        (2, 2) => "Bad Peer AS",
        (2, 3) => "Bad BGP Identifier",
        (2, 4) => "Unsupported Optional Parameter",
        (2, 6) => "Unacceptable Hold Time",
        (2, 7) => "Unsupported Capability",
        (2, 11) => "Role Mismatch",
        (3, 1) => "Malformed Attribute List",
        (3, 2) => "Unrecognized Well-known Attribute",
        (3, 3) => "Missing Well-known Attribute",
        (3, 4) => "Attribute Flags Error",
        (3, 5) => "Attribute Length Error",
        (3, 6) => "Invalid ORIGIN Attribute",
        (3, 8) => "Invalid NEXT_HOP Attribute",
        (3, 9) => "Optional Attribute Error",
        (3, 10) => "Invalid Network Field",
        (3, 11) => "Malformed AS_PATH",
        (5, 0) => "Unspecified Error",
        (5, 1) => "Receive Unexpected Message in OpenSent State",
        (5, 2) => "Receive Unexpected Message in OpenConfirm State",
        (5, 3) => "Receive Unexpected Message in Established State",
        (6, 1) => "Maximum Number of Prefixes Reached",
        (6, 2) => "Administrative Shutdown",
        (6, 3) => "Peer De-configured",
        (6, 4) => "Administrative Reset",
        (6, 5) => "Connection Rejected",
        (6, 6) => "Other Configuration Change",
        (6, 7) => "Connection Collision Resolution",
        (6, 8) => "Out of Resources",
        (6, 9) => "Hard Reset",
        (6, 10) => "BFD Down",
        (7, 1) => "Invalid Message Length",
        _ => "Unknown",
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
/// the field is always the valid UTF-8 that §2 requires. `ironbgpd` never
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

    // ── Names for the log ─────────────────────────────────────────────────────

    /// The IANA "BGP Error (Notification) Codes" registry and its subcode
    /// registries, copied from
    /// <https://www.iana.org/assignments/bgp-parameters/bgp-parameters.txt>
    /// (2026-12-10) and not from the code under test. "Reserved",
    /// "Deprecated" and "Unassigned" values are left out: they are named
    /// "Unknown". Code 9 (Loss of LSDB Synchronization, RFC 9815) is BGP-LS,
    /// which this daemon does not speak, and is left out too.
    const IANA_CODES: &[(u8, &str)] = &[
        (1, "Message Header Error"),
        (2, "OPEN Message Error"),
        (3, "UPDATE Message Error"),
        (4, "Hold Timer Expired"),
        (5, "Finite State Machine Error"),
        (6, "Cease"),
        (7, "ROUTE-REFRESH Message Error"),
        (8, "Send Hold Timer Expired"),
    ];
    const IANA_SUBCODES: &[(u8, u8, &str)] = &[
        // Message Header Error subcodes
        (1, 0, "Unspecific"),
        (1, 1, "Connection Not Synchronized"),
        (1, 2, "Bad Message Length"),
        (1, 3, "Bad Message Type"),
        // OPEN Message Error subcodes (5, 8, 9 and 10 deprecated)
        (2, 0, "Unspecific"),
        (2, 1, "Unsupported Version Number"),
        (2, 2, "Bad Peer AS"),
        (2, 3, "Bad BGP Identifier"),
        (2, 4, "Unsupported Optional Parameter"),
        (2, 6, "Unacceptable Hold Time"),
        (2, 7, "Unsupported Capability"),
        (2, 11, "Role Mismatch"),
        // UPDATE Message Error subcodes (7 deprecated)
        (3, 0, "Unspecific"),
        (3, 1, "Malformed Attribute List"),
        (3, 2, "Unrecognized Well-known Attribute"),
        (3, 3, "Missing Well-known Attribute"),
        (3, 4, "Attribute Flags Error"),
        (3, 5, "Attribute Length Error"),
        (3, 6, "Invalid ORIGIN Attribute"),
        (3, 8, "Invalid NEXT_HOP Attribute"),
        (3, 9, "Optional Attribute Error"),
        (3, 10, "Invalid Network Field"),
        (3, 11, "Malformed AS_PATH"),
        // RFC 4271 §4.5: codes without subcodes use "zero (Unspecific)".
        (4, 0, "Unspecific"),
        (8, 0, "Unspecific"),
        // BGP Finite State Machine Error Subcodes
        (5, 0, "Unspecified Error"),
        (5, 1, "Receive Unexpected Message in OpenSent State"),
        (5, 2, "Receive Unexpected Message in OpenConfirm State"),
        (5, 3, "Receive Unexpected Message in Established State"),
        // BGP Cease NOTIFICATION message subcodes (0 reserved)
        (6, 1, "Maximum Number of Prefixes Reached"),
        (6, 2, "Administrative Shutdown"),
        (6, 3, "Peer De-configured"),
        (6, 4, "Administrative Reset"),
        (6, 5, "Connection Rejected"),
        (6, 6, "Other Configuration Change"),
        (6, 7, "Connection Collision Resolution"),
        (6, 8, "Out of Resources"),
        (6, 9, "Hard Reset"),
        (6, 10, "BFD Down"),
        // BGP ROUTE-REFRESH Message Error subcodes (0 reserved)
        (7, 1, "Invalid Message Length"),
    ];

    /// Every (code, subcode) pair, against the registries above: a listed
    /// pair has its registered name and every other pair is "Unknown".
    #[test]
    fn every_code_and_subcode_is_named_as_the_registry_names_it() {
        for code in 0..=u8::MAX {
            let expected = IANA_CODES
                .iter()
                .find(|(c, _)| *c == code)
                .map_or("Unknown", |(_, name)| name);
            assert_eq!(code_name(code), expected, "code {code}");
            for subcode in 0..=u8::MAX {
                let expected = IANA_SUBCODES
                    .iter()
                    .find(|(c, s, _)| (*c, *s) == (code, subcode))
                    .map_or("Unknown", |(_, _, name)| name);
                assert_eq!(
                    subcode_name(code, subcode),
                    expected,
                    "code {code} subcode {subcode}"
                );
            }
        }
    }

    /// The names through the decoded error: what a received NOTIFICATION is
    /// logged as.
    #[test]
    fn a_decoded_notification_is_named_by_its_wire_codes() {
        let cases = [
            ((6, 2), "Cease", "Administrative Shutdown"),
            ((2, 2), "OPEN Message Error", "Bad Peer AS"),
            ((4, 0), "Hold Timer Expired", "Unspecific"),
            ((6, 9), "Cease", "Hard Reset"),
            ((3, 11), "UPDATE Message Error", "Malformed AS_PATH"),
            ((6, 77), "Cease", "Unknown"),
            ((42, 7), "Unknown", "Unknown"),
        ];
        for ((code, subcode), code_name, subcode_name) in cases {
            let error = NotificationError::from_codes(code, subcode);
            assert_eq!(error.codes(), (code, subcode));
            assert_eq!(error.code_name(), code_name, "{code}/{subcode}");
            assert_eq!(error.subcode_name(), subcode_name, "{code}/{subcode}");
        }
    }

    // ── Wire values, from the registries ──────────────────────────────────────
    //
    // The round trips above pass whatever number a variant is given, because
    // decode mirrors encode. These pin each variant to the octets the IANA
    // registries assign, typed in by hand from
    // <https://www.iana.org/assignments/bgp-parameters/bgp-parameters.xhtml>
    // (last updated 2026-12-10), never derived from the enums:
    //
    // - "BGP Error (Notification) Codes": 1 Message Header Error, 2 OPEN
    //   Message Error, 3 UPDATE Message Error, 4 Hold Timer Expired, 5 Finite
    //   State Machine Error, 6 Cease [RFC 4271]; 7 ROUTE-REFRESH Message Error
    //   [RFC 7313]; 8 Send Hold Timer Expired [RFC 9687].
    // - "Message Header Error subcodes", "OPEN Message Error subcodes" and
    //   "UPDATE Message Error subcodes": RFC 4271 §4.5, plus OPEN 7
    //   Unsupported Capability [RFC 5492 §5: "The value of this Subcode is 7"]
    //   and OPEN 11 Role Mismatch [RFC 9234].
    // - "BGP Finite State Machine Error Subcodes": 0 Unspecified Error, 1
    //   Receive Unexpected Message in OpenSent State, 2 ... in OpenConfirm
    //   State, 3 ... in Established State [RFC 6608 §3].
    // - "BGP Cease NOTIFICATION message subcodes": 1 Maximum Number of
    //   Prefixes Reached, 2 Administrative Shutdown, 3 Peer De-configured, 4
    //   Administrative Reset, 5 Connection Rejected, 6 Other Configuration
    //   Change, 7 Connection Collision Resolution, 8 Out of Resources [RFC
    //   4486 §3]; 9 Hard Reset [RFC 8538]; 10 BFD Down [RFC 9384].
    // - RFC 4271 §4.5: "If no appropriate Error Subcode is defined, then a zero
    //   (Unspecific) value is used for the Error Subcode field" (codes 4, 8).

    /// (Error Code, Error Subcode) as the registry assigns them, and the
    /// variant that stands for each.
    fn registered_wire_values() -> Vec<([u8; 2], NotificationError)> {
        use CeaseError as C;
        use MsgHeaderError as H;
        use NotificationError as N;
        use OpenMsgError as O;
        use UpdateMsgError as U;
        vec![
            ([1, 1], N::MessageHeader(H::ConnectionNotSynchronized)),
            ([1, 2], N::MessageHeader(H::BadMessageLength)),
            ([1, 3], N::MessageHeader(H::BadMessageType)),
            ([2, 1], N::OpenMessage(O::UnsupportedVersionNumber)),
            ([2, 2], N::OpenMessage(O::BadPeerAs)),
            ([2, 3], N::OpenMessage(O::BadBgpIdentifier)),
            ([2, 4], N::OpenMessage(O::UnsupportedOptionalParameter)),
            ([2, 6], N::OpenMessage(O::UnacceptableHoldTime)),
            ([2, 7], N::OpenMessage(O::UnsupportedCapability)),
            ([2, 11], N::OpenMessage(O::RoleMismatch)),
            ([3, 1], N::UpdateMessage(U::MalformedAttributeList)),
            ([3, 2], N::UpdateMessage(U::UnrecognizedWellKnownAttribute)),
            ([3, 3], N::UpdateMessage(U::MissingWellKnownAttribute)),
            ([3, 4], N::UpdateMessage(U::AttributeFlagsError)),
            ([3, 5], N::UpdateMessage(U::AttributeLengthError)),
            ([3, 6], N::UpdateMessage(U::InvalidOriginAttribute)),
            ([3, 8], N::UpdateMessage(U::InvalidNextHopAttribute)),
            ([3, 9], N::UpdateMessage(U::OptionalAttributeError)),
            ([3, 10], N::UpdateMessage(U::InvalidNetworkField)),
            ([3, 11], N::UpdateMessage(U::MalformedAsPath)),
            ([4, 0], N::HoldTimerExpired),
            ([5, 0], N::FsmError),
            ([5, 1], N::FsmErrorOpenSent),
            ([5, 2], N::FsmErrorOpenConfirm),
            ([5, 3], N::FsmErrorEstablished),
            ([6, 1], N::Cease(C::MaximumNumberOfPrefixesReached)),
            ([6, 2], N::Cease(C::AdministrativeShutdown)),
            ([6, 3], N::Cease(C::PeerDeconfigured)),
            ([6, 4], N::Cease(C::AdministrativeReset)),
            ([6, 5], N::Cease(C::ConnectionRejected)),
            ([6, 6], N::Cease(C::OtherConfigurationChange)),
            ([6, 7], N::Cease(C::ConnectionCollisionResolution)),
            ([6, 8], N::Cease(C::OutOfResources)),
            ([6, 9], N::Cease(C::HardReset)),
            ([6, 10], N::Cease(C::BfdDown)),
            ([8, 0], N::SendHoldTimerExpired),
        ]
    }

    /// Each variant is sent as exactly the registered octets: the 19-octet
    /// header (RFC 4271 §4.1: Marker all ones, Length 21, Type 3), then Error
    /// Code and Error Subcode (§4.5).
    #[test]
    fn every_variant_is_sent_as_its_registered_code_and_subcode() {
        for (wire, error) in registered_wire_values() {
            let sent = NotificationMessage {
                error: error.clone(),
                data: vec![],
            }
            .encode();
            let mut expected = vec![0xFF; 16];
            expected.extend_from_slice(&[0x00, 0x15, 0x03, wire[0], wire[1]]);
            assert_eq!(sent, expected, "{error:?} must be sent as {wire:?}");
            assert_eq!(error.codes(), (wire[0], wire[1]), "{error:?}");
        }
    }

    /// The registered octets are read as the variant they stand for.
    #[test]
    fn every_registered_code_and_subcode_is_read_as_its_variant() {
        for (wire, error) in registered_wire_values() {
            let mut cur = Cursor::new(&wire);
            let received = NotificationMessage::decode(&mut cur).unwrap();
            assert_eq!(received.error, error, "{wire:?}");
            assert!(received.data.is_empty());
        }
    }

    /// Values with no variant of their own: subcodes the registries leave
    /// unassigned, mark "Deprecated" or reserve, the Unspecific subcode 0 of
    /// codes 1 to 3 (RFC Errata 4493), the assigned codes 7 (RFC 7313) and 9
    /// (RFC 9815, BGP-LS) that have no variant, and unassigned codes. The
    /// `NotificationError` documentation: "Codes and subcodes not listed in
    /// the RFCs are preserved in the `Unknown` variant so that diagnostic data
    /// is never silently discarded." So each is read as an `Unknown` holding
    /// the octet, and sent back as the same two octets.
    #[test]
    fn unassigned_values_are_kept_as_received() {
        use NotificationError as N;
        let mut cases: Vec<([u8; 2], NotificationError)> = vec![
            ([1, 0], N::MessageHeader(MsgHeaderError::Unknown(0))),
            ([2, 0], N::OpenMessage(OpenMsgError::Unknown(0))),
            // OPEN 5 "[Deprecated]" (RFC 4271); 8, 9, 10 "Deprecated" (RFC 9234).
            ([2, 5], N::OpenMessage(OpenMsgError::Unknown(5))),
            ([2, 8], N::OpenMessage(OpenMsgError::Unknown(8))),
            ([2, 9], N::OpenMessage(OpenMsgError::Unknown(9))),
            ([2, 10], N::OpenMessage(OpenMsgError::Unknown(10))),
            ([3, 0], N::UpdateMessage(UpdateMsgError::Unknown(0))),
            // UPDATE 7 "[Deprecated]" (RFC 4271).
            ([3, 7], N::UpdateMessage(UpdateMsgError::Unknown(7))),
            // Cease 0 "Reserved".
            ([6, 0], N::Cease(CeaseError::Unknown(0))),
            // ROUTE-REFRESH Message Error / Invalid Message Length (RFC 7313).
            (
                [7, 1],
                N::Unknown {
                    code: 7,
                    subcode: 1,
                },
            ),
            (
                [9, 0],
                N::Unknown {
                    code: 9,
                    subcode: 0,
                },
            ),
            (
                [0, 0],
                N::Unknown {
                    code: 0,
                    subcode: 0,
                },
            ),
        ];
        // The first unassigned subcode of each registry, and the last octet.
        for sub in [4, 255] {
            cases.push(([1, sub], N::MessageHeader(MsgHeaderError::Unknown(sub))));
        }
        for sub in [12, 255] {
            cases.push(([2, sub], N::OpenMessage(OpenMsgError::Unknown(sub))));
            cases.push(([3, sub], N::UpdateMessage(UpdateMsgError::Unknown(sub))));
        }
        for sub in [11, 255] {
            cases.push(([6, sub], N::Cease(CeaseError::Unknown(sub))));
        }
        for code in [10, 255] {
            cases.push(([code, 3], N::Unknown { code, subcode: 3 }));
        }
        for (wire, error) in cases {
            let mut cur = Cursor::new(&wire);
            let received = NotificationMessage::decode(&mut cur).unwrap();
            assert_eq!(received.error, error, "{wire:?}");
            assert_eq!(&received.encode()[19..], &wire, "{wire:?}");
        }
    }

    /// RFC 9687 §6: the Send Hold Timer Expired subcode "is set to 0 and is
    /// not used", so whatever a peer puts there it is that error, and it is
    /// sent with 0. Pinned for every octet.
    #[test]
    fn send_hold_timer_expired_ignores_any_subcode() {
        for sub in 0..=u8::MAX {
            let wire = [8, sub];
            let mut cur = Cursor::new(&wire);
            assert_eq!(
                NotificationMessage::decode(&mut cur).unwrap().error,
                NotificationError::SendHoldTimerExpired,
                "subcode {sub}"
            );
        }
    }

    /// The same documented promise for Hold Timer Expired, which defines no
    /// subcode (RFC 4271 §4.5), and the FSM Error subcodes RFC 6608 §3 does
    /// not register (4 to 255). Until 2026-12-20 a received (4, 1) was read as
    /// `HoldTimerExpired` and a (5, 4) as `FsmError`, so both were logged and
    /// re-encoded with subcode 0: this test failed with `left: (4, 0)` and
    /// `right: (4, 1)`.
    #[test]
    fn unassigned_hold_timer_and_fsm_subcodes_are_kept_as_received() {
        for wire in [[4, 1], [4, 255], [5, 4], [5, 255]] {
            let mut cur = Cursor::new(&wire);
            let received = NotificationMessage::decode(&mut cur).unwrap();
            assert_eq!(
                received.error,
                NotificationError::Unknown {
                    code: wire[0],
                    subcode: wire[1]
                },
                "{wire:?}"
            );
            assert_eq!(received.error.codes(), (wire[0], wire[1]), "{wire:?}");
            assert_eq!(&received.encode()[19..], &wire, "{wire:?}");
        }
        // The code is still named, so the log line says what kind of error.
        let wire = [4, 1];
        let mut cur = Cursor::new(&wire);
        let n = NotificationMessage::decode(&mut cur).unwrap();
        assert_eq!(n.error.code_name(), "Hold Timer Expired");
        assert_eq!(n.names().to_string(), "Hold Timer Expired/Unknown");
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
