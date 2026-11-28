//! How large a message may be, and why one cannot be written.

use super::header::{MAX_LEN, MAX_LEN_EXTENDED, MessageType};
use super::open::Capability;

/// The message size limit of one direction of one session.
///
/// RFC 8654 §3: advertising the Extended Message capability states that the
/// advertiser can *receive* extended messages. The two directions are
/// therefore independent: what we may receive follows from what we advertised,
/// and what we may send from what the peer advertised (§4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MessageSizeLimit {
    /// 4096 octets (RFC 4271 §4).
    #[default]
    Standard,
    /// 65535 octets (RFC 8654 §2).
    Extended,
}

impl MessageSizeLimit {
    /// The limit toward whoever advertised `capabilities`: give it the peer's
    /// to bound what is sent, and our own to bound what is accepted.
    #[must_use]
    pub fn advertised_by(capabilities: &[Capability]) -> Self {
        if capabilities.contains(&Capability::ExtendedMessage) {
            Self::Extended
        } else {
            Self::Standard
        }
    }

    /// The limit in octets, header included.
    #[must_use]
    pub fn octets(self) -> usize {
        match self {
            Self::Standard => MAX_LEN,
            Self::Extended => MAX_LEN_EXTENDED,
        }
    }

    /// The limit for one type of message. RFC 8654 §4: the capability applies
    /// to all messages "except for OPEN and KEEPALIVE messages".
    #[must_use]
    pub fn for_message(self, message_type: MessageType) -> usize {
        match message_type {
            MessageType::Open | MessageType::Keepalive => MAX_LEN,
            MessageType::Update | MessageType::Notification | MessageType::RouteRefresh => {
                self.octets()
            }
        }
    }
}

/// Why a message cannot be put on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncodeError {
    /// The message is longer than may be sent.
    MessageTooLong {
        message_type: MessageType,
        length: usize,
        limit: usize,
    },
    /// A capability value is longer than its one-octet length can state
    /// (RFC 5492 §4).
    CapabilityTooLong { code: u8, length: usize },
    /// The OPEN optional parameters are longer than their one-octet length can
    /// state (RFC 4271 §4.2). The RFC 9072 extended encoding, which lifts this,
    /// is not implemented.
    OptionalParametersTooLong { length: usize },
    /// A [`BgpMessage::MalformedUpdate`](super::BgpMessage::MalformedUpdate),
    /// which only the decoder produces.
    NotSendable,
}

impl std::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MessageTooLong {
                message_type,
                length,
                limit,
            } => write!(
                f,
                "{message_type:?} message of {length} octets exceeds the limit of {limit}"
            ),
            Self::CapabilityTooLong { code, length } => write!(
                f,
                "capability {code} has a {length}-octet value; at most 255 can be encoded"
            ),
            Self::OptionalParametersTooLong { length } => write!(
                f,
                "OPEN optional parameters take {length} octets; at most 255 can be \
                 encoded without RFC 9072, which is not supported"
            ),
            Self::NotSendable => write!(f, "a decoded malformed UPDATE cannot be sent"),
        }
    }
}

impl std::error::Error for EncodeError {}
