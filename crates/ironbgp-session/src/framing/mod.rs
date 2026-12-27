//! BGP framing layer.
//!
//! [`BgpCodec`] implements [`tokio_util::codec::Decoder`] and
//! [`tokio_util::codec::Encoder`], splitting a TCP byte stream into complete
//! BGP messages using the 2-byte length field in the BGP header.

use std::io;

use bytes::{BufMut, Bytes, BytesMut};
use ironbgp_types::PeerType;
use tokio_util::codec::{Decoder, Encoder};

use crate::message::{AsnWidth, BgpMessage, CodecError, DecodeFailure, MARKER, MessageSizeLimit};

/// Total size of the BGP message header in bytes (marker + length + type).
const HEADER_LEN: usize = 19;
/// Offset of the 2-byte length field within the header.
const LEN_OFFSET: usize = 16;

// ── Error ─────────────────────────────────────────────────────────────────────

/// Error returned by [`BgpCodec`].
#[derive(Debug)]
pub enum FramingError {
    /// Underlying I/O error from the transport.
    Io(io::Error),
    /// A message failed BGP-level decoding, either its header or its body.
    Codec(DecodeFailure),
}

impl std::fmt::Display for FramingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O: {e}"),
            Self::Codec(e) => write!(f, "BGP codec: {e}"),
        }
    }
}

impl std::error::Error for FramingError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Codec(e) => Some(e),
        }
    }
}

impl From<io::Error> for FramingError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<DecodeFailure> for FramingError {
    fn from(e: DecodeFailure) -> Self {
        Self::Codec(e)
    }
}

// ── Codec ─────────────────────────────────────────────────────────────────────

/// BGP framing codec for use with [`tokio_util::codec::FramedRead`] /
/// [`tokio_util::codec::FramedWrite`].
///
/// The BGP header carries a 2-byte total-length field at offset 16, after the
/// 16-octet marker. The codec checks the marker, then the length, accumulates
/// bytes until that many are available, and calls [`BgpMessage::decode`] on
/// the complete frame.
///
/// By default the codec enforces the RFC 4271 4096-byte maximum in both
/// directions. RFC 8654 raises it for each direction separately: call
/// [`BgpCodec::set_receive_limit`] with what this side advertised and
/// [`BgpCodec::set_send_limit`] with what the peer advertised.
///
/// Wrap a [`tokio::net::TcpStream`] to get an async stream of decoded messages:
///
/// ```rust,no_run
/// use tokio_util::codec::FramedRead;
/// use ironbgp_session::framing::BgpCodec;
/// use futures::StreamExt as _;
///
/// async fn example(tcp_stream: tokio::net::TcpStream) -> Result<(), Box<dyn std::error::Error>> {
///     let (reader, _writer) = tcp_stream.into_split();
///     let mut framed = FramedRead::new(reader, BgpCodec::new());
///     while let Some(msg) = framed.next().await.transpose()? {
///         let _ = msg; // msg: BgpMessage
///     }
///     Ok(())
/// }
/// ```
pub struct BgpCodec {
    receive_limit: MessageSizeLimit,
    send_limit: MessageSizeLimit,
    asn_width: AsnWidth,
    peer_type: PeerType,
    received_open: Option<Bytes>,
    sent_open: Option<Bytes>,
}

impl BgpCodec {
    /// Create a codec with the default RFC 4271 4096-byte limit.
    ///
    /// Starts at [`AsnWidth::Four`] — what this implementation advertises —
    /// for both decoding and encoding. Call [`Self::set_asn_width`] once
    /// capability negotiation completes to reflect the peer's actual
    /// capabilities in both directions (RFC 6793 §4).
    #[must_use]
    pub fn new() -> Self {
        Self {
            receive_limit: MessageSizeLimit::Standard,
            send_limit: MessageSizeLimit::Standard,
            asn_width: AsnWidth::Four,
            // Replaced once Established, before any UPDATE is acted on: the
            // FSM answers an UPDATE in any earlier state with an FSM Error.
            peer_type: PeerType::Internal,
            received_open: None,
            sent_open: None,
        }
    }

    /// The first OPEN decoded, as it was on the wire, header included. BMP
    /// carries it (RFC 7854 §4.10: "The full OPEN message received by the
    /// monitored router from its peer"), and encoding the decoded message
    /// again could order or group its capabilities differently.
    #[must_use]
    pub fn received_open(&self) -> Option<Bytes> {
        self.received_open.clone()
    }

    /// The first OPEN encoded, as it was put on the wire (RFC 7854 §4.10).
    #[must_use]
    pub fn sent_open(&self) -> Option<Bytes> {
        self.sent_open.clone()
    }

    /// Set how long a received message may be: the limit this side
    /// advertised (RFC 8654 §3).
    pub fn set_receive_limit(&mut self, limit: MessageSizeLimit) {
        self.receive_limit = limit;
    }

    /// Set how long an encoded message may be: the limit the peer advertised
    /// (RFC 8654 §4).
    pub fn set_send_limit(&mut self, limit: MessageSizeLimit) {
        self.send_limit = limit;
    }

    /// Set the width of AS numbers on this session (RFC 6793 §4), derived
    /// once from the OPEN exchange via [`AsnWidth::negotiate`]. Governs how
    /// `AS_PATH` / `AGGREGATOR` are decoded (and `AS4_*` consumed) and how
    /// they are encoded. Call after capability negotiation completes (i.e.
    /// once Established).
    pub fn set_asn_width(&mut self, asn_width: AsnWidth) {
        self.asn_width = asn_width;
    }

    /// The width currently in effect.
    #[must_use]
    pub fn asn_width(&self) -> AsnWidth {
        self.asn_width
    }

    /// Set what kind of neighbor the peer is, decided from the OPEN exchange
    /// ([`SessionInfo::peer_type`](crate::fsm::SessionInfo::peer_type)).
    /// It selects how a malformed `LOCAL_PREF`, `ORIGINATOR_ID` or
    /// `CLUSTER_LIST` is handled (RFC 7606 §7.5, §7.9, §7.10). Call once
    /// Established. Until then the codec assumes `Internal`.
    pub fn set_peer_type(&mut self, peer_type: PeerType) {
        self.peer_type = peer_type;
    }
}

impl Default for BgpCodec {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder for BgpCodec {
    type Item = BgpMessage;
    type Error = FramingError;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        // Wait until we have enough bytes to read the length field.
        if src.len() < HEADER_LEN {
            src.reserve(HEADER_LEN - src.len());
            return Ok(None);
        }

        // RFC 4271 §6.1: a Marker that is not all ones is "a synchronization
        // error". The octets after it are then not a Length, so this comes
        // first, and nothing waits for a body they may announce.
        if src[..LEN_OFFSET] != MARKER {
            return Err(DecodeFailure::classify(src, CodecError::InvalidMarker).into());
        }

        let raw_len = u16::from_be_bytes([src[LEN_OFFSET], src[LEN_OFFSET + 1]]);
        let msg_len = usize::from(raw_len);

        // Validate before waiting for the rest of the body — a bad length
        // means the framing is broken and the connection must be closed.
        let max_msg_len = self.receive_limit.octets();
        if !(HEADER_LEN..=max_msg_len).contains(&msg_len) {
            let error = CodecError::InvalidLength(raw_len);
            return Err(DecodeFailure::classify(src, error).into());
        }

        if src.len() < msg_len {
            src.reserve(msg_len - src.len());
            return Ok(None);
        }

        let frame = src.split_to(msg_len);
        let decoded = BgpMessage::decode_with_limit_and_caps(
            &frame,
            max_msg_len,
            self.asn_width,
            self.peer_type,
        )
        .map_err(|error| DecodeFailure::classify(&frame, error))?;
        if matches!(decoded, BgpMessage::Open(_)) && self.received_open.is_none() {
            // Copied: a slice would keep the whole read buffer alive.
            self.received_open = Some(Bytes::copy_from_slice(&frame));
        }
        Ok(Some(decoded))
    }
}

impl Encoder<BgpMessage> for BgpCodec {
    // `io::Error` is what `FramedWrite` needs. A message that cannot be sent
    // is `InvalidInput` wrapping the `EncodeError`, and leaves `dst` untouched.
    type Error = io::Error;

    fn encode(&mut self, msg: BgpMessage, dst: &mut BytesMut) -> Result<(), Self::Error> {
        let bytes = msg
            .encode_within(self.asn_width, self.send_limit)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        dst.put_slice(&bytes);
        if matches!(msg, BgpMessage::Open(_)) && self.sent_open.is_none() {
            self.sent_open = Some(Bytes::from(bytes));
        }
        Ok(())
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod prop_tests;

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use bytes::BytesMut;
    use tokio_util::codec::{Decoder, Encoder};

    use super::*;
    use crate::message::{Capability, CodecError, DecodeFailure, OpenMessage};

    fn keepalive_bytes() -> BytesMut {
        BytesMut::from(BgpMessage::Keepalive.encode().as_slice())
    }

    fn open_bytes() -> BytesMut {
        let msg = BgpMessage::Open(OpenMessage {
            version: 4,
            my_as: 65001,
            hold_time: 90,
            bgp_id: Ipv4Addr::new(10, 0, 0, 1),
            capabilities: vec![Capability::FourByteAsn(65001)],
        });
        BytesMut::from(msg.encode().as_slice())
    }

    /// RFC 7854 §4.10 reports "the full OPEN message" each way. That is the one
    /// the session was opened with: not another message, nor a later OPEN,
    /// which RFC 4271 §6.6 makes an error of the FSM.
    #[test]
    fn the_first_open_each_way_is_kept_and_nothing_else() {
        let first = open_bytes();
        // Another Hold Time (RFC 4271 §4.2: after the header, version and AS).
        let mut later = first.clone();
        later[22..24].copy_from_slice(&30_u16.to_be_bytes());

        let mut codec = BgpCodec::new();
        codec.decode(&mut keepalive_bytes()).unwrap().unwrap();
        assert_eq!(codec.received_open(), None);
        for mut open in [first.clone(), later.clone()] {
            codec.decode(&mut open).unwrap().unwrap();
            assert_eq!(codec.received_open().unwrap(), first);
        }
        assert_eq!(codec.sent_open(), None);

        let mut codec = BgpCodec::new();
        let mut out = BytesMut::new();
        codec.encode(BgpMessage::Keepalive, &mut out).unwrap();
        assert_eq!(codec.sent_open(), None);
        for open in [&first, &later] {
            let open = BgpMessage::decode(open).unwrap();
            codec.encode(open, &mut out).unwrap();
            assert_eq!(codec.sent_open().unwrap(), first);
        }
        assert_eq!(codec.received_open(), None);
    }

    // ── Decoder ───────────────────────────────────────────────────────────────

    /// What the codec found wrong with the next message.
    fn refused(codec: &mut BgpCodec, buf: &mut BytesMut) -> CodecError {
        match codec.decode(buf) {
            Err(FramingError::Codec(failure)) => failure.error().clone(),
            other => panic!("expected a codec error, got {other:?}"),
        }
    }

    fn bad_marker() -> FramingError {
        DecodeFailure::classify(&[0; HEADER_LEN], CodecError::InvalidMarker).into()
    }

    #[test]
    fn test_partial_header_returns_none() {
        let mut codec = BgpCodec::new();
        let mut buf = BytesMut::from(&[0xFF_u8; 10][..]);
        assert!(matches!(codec.decode(&mut buf), Ok(None)));
    }

    #[test]
    fn test_complete_header_but_incomplete_body_returns_none() {
        let mut codec = BgpCodec::new();
        // OPEN is longer than 19 bytes; truncate to exactly 19.
        let mut buf = open_bytes();
        let full_len = buf.len();
        assert!(full_len > HEADER_LEN);
        buf.truncate(full_len - 1); // one byte short of the full message
        assert!(matches!(codec.decode(&mut buf), Ok(None)));
    }

    #[test]
    fn test_decode_keepalive() {
        let mut codec = BgpCodec::new();
        let mut buf = keepalive_bytes();
        let msg = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(msg, BgpMessage::Keepalive);
        assert_eq!(buf.len(), 0, "buffer should be fully consumed");
    }

    #[test]
    fn test_decode_open() {
        let mut codec = BgpCodec::new();
        let mut buf = open_bytes();
        let msg = codec.decode(&mut buf).unwrap().unwrap();
        assert!(matches!(msg, BgpMessage::Open(_)));
        assert_eq!(buf.len(), 0);
    }

    #[test]
    fn test_decode_two_messages_in_one_buffer() {
        let mut codec = BgpCodec::new();
        let mut buf = keepalive_bytes();
        buf.extend_from_slice(&BgpMessage::Keepalive.encode());

        let first = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(first, BgpMessage::Keepalive);
        assert_eq!(buf.len(), HEADER_LEN, "second message still in buffer");

        let second = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(second, BgpMessage::Keepalive);
        assert_eq!(buf.len(), 0);
    }

    #[test]
    fn test_decode_message_followed_by_partial() {
        let mut codec = BgpCodec::new();
        let mut buf = keepalive_bytes();
        buf.extend_from_slice(&[0xFF_u8; 5]); // partial of a second message

        let first = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(first, BgpMessage::Keepalive);

        // Partial second frame should return None, not error.
        assert!(matches!(codec.decode(&mut buf), Ok(None)));
    }

    #[test]
    fn test_decode_length_too_small_is_error() {
        let mut codec = BgpCodec::new();
        // Build a header with length=10 (below the 19-byte minimum).
        let mut buf = BytesMut::from([0xFF_u8; 16].as_slice());
        buf.extend_from_slice(&10_u16.to_be_bytes()); // length = 10
        buf.extend_from_slice(&[4_u8]); // type = Keepalive
        assert_eq!(refused(&mut codec, &mut buf), CodecError::InvalidLength(10));
    }

    #[test]
    fn test_decode_length_too_large_is_error() {
        let mut codec = BgpCodec::new();
        let mut buf = BytesMut::from([0xFF_u8; 16].as_slice());
        buf.extend_from_slice(&4097_u16.to_be_bytes()); // length = 4097
        buf.extend_from_slice(&[4_u8]);
        assert_eq!(
            refused(&mut codec, &mut buf),
            CodecError::InvalidLength(4097)
        );
    }

    #[test]
    fn test_decode_corrupt_marker_is_error() {
        let mut codec = BgpCodec::new();
        let mut bytes = BgpMessage::Keepalive.encode();
        bytes[0] = 0x00; // corrupt the first marker byte
        let mut buf = BytesMut::from(bytes.as_slice());
        assert_eq!(refused(&mut codec, &mut buf), CodecError::InvalidMarker);
    }

    /// RFC 4271 §6.1: with any one Marker octet wrong the connection is not
    /// synchronized, whatever the Length octets hold and whichever limit
    /// (RFC 8654 §4) is in effect, and that is known from the header alone.
    #[test]
    fn a_bad_marker_is_reported_before_any_length() {
        for limit in [MessageSizeLimit::Standard, MessageSizeLimit::Extended] {
            for at in 0..16 {
                for length in [0_u16, 18, 19, 4096, 4097, u16::MAX] {
                    let mut codec = BgpCodec::new();
                    codec.set_receive_limit(limit);
                    let mut buf = BytesMut::from([0xFF_u8; 16].as_slice());
                    buf[at] = 0xFE;
                    buf.extend_from_slice(&length.to_be_bytes());
                    buf.extend_from_slice(&[2]);
                    assert_eq!(
                        refused(&mut codec, &mut buf),
                        CodecError::InvalidMarker,
                        "octet {at}, length {length}, {limit:?}"
                    );
                }
            }
        }
    }

    // ── Encoder ───────────────────────────────────────────────────────────────

    #[test]
    fn test_encode_keepalive_produces_19_bytes() {
        let mut codec = BgpCodec::new();
        let mut buf = BytesMut::new();
        codec.encode(BgpMessage::Keepalive, &mut buf).unwrap();
        assert_eq!(buf.len(), HEADER_LEN);
    }

    #[test]
    fn test_encode_sets_all_ff_marker() {
        let mut codec = BgpCodec::new();
        let mut buf = BytesMut::new();
        codec.encode(BgpMessage::Keepalive, &mut buf).unwrap();
        assert!(buf[..16].iter().all(|&b| b == 0xFF));
    }

    // ── FramingError trait impls ──────────────────────────────────────────────

    #[test]
    fn test_framing_error_io_display() {
        let e = FramingError::Io(io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"));
        assert!(e.to_string().starts_with("I/O:"));
    }

    #[test]
    fn test_framing_error_codec_display() {
        let e = bad_marker();
        assert_eq!(e.to_string(), "BGP codec: BGP marker is not all 0xFF");
    }

    #[test]
    fn test_framing_error_io_source() {
        use std::error::Error;
        let e = FramingError::Io(io::Error::new(io::ErrorKind::BrokenPipe, "test"));
        assert!(e.source().is_some());
    }

    #[test]
    fn test_framing_error_codec_source() {
        use std::error::Error;
        let e = bad_marker();
        assert!(e.source().is_some());
    }

    #[test]
    fn test_framing_error_from_io_error() {
        let io_err = io::Error::new(io::ErrorKind::ConnectionReset, "reset");
        let framing_err = FramingError::from(io_err);
        assert!(matches!(framing_err, FramingError::Io(_)));
    }

    #[test]
    fn test_framing_error_from_decode_failure() {
        assert!(matches!(bad_marker(), FramingError::Codec(_)));
    }

    #[test]
    fn test_encode_decode_roundtrip() {
        let mut codec = BgpCodec::new();
        let original = BgpMessage::Open(OpenMessage {
            version: 4,
            my_as: 65001,
            hold_time: 90,
            bgp_id: Ipv4Addr::new(10, 0, 0, 1),
            capabilities: vec![Capability::RouteRefresh],
        });

        let mut buf = BytesMut::new();
        codec.encode(original.clone(), &mut buf).unwrap();
        let decoded = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn test_bgpcodec_default_same_as_new() {
        let mut codec = BgpCodec::default();
        let mut buf = BytesMut::from(BgpMessage::Keepalive.encode().as_slice());
        let msg = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(msg, BgpMessage::Keepalive);
    }

    /// The width in effect is the one last set: four octets before
    /// negotiation (what this side advertises, RFC 6793 §4), two toward an
    /// OLD speaker, and four again if set back.
    #[test]
    fn test_asn_width_reports_the_width_set() {
        let mut codec = BgpCodec::new();
        assert_eq!(codec.asn_width(), AsnWidth::Four);
        codec.set_asn_width(AsnWidth::Two);
        assert_eq!(codec.asn_width(), AsnWidth::Two);
        codec.set_asn_width(AsnWidth::Four);
        assert_eq!(codec.asn_width(), AsnWidth::Four);
    }
}
