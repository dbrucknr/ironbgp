//! Splits a BMP TCP stream into messages.
//!
//! Each frame is one whole BMP message, common header included, ready for
//! [`BmpMessage::decode`](crate::message::BmpMessage::decode). Only the
//! common header is checked here, because it is the only thing that tells
//! where the next message starts: a frame whose body is malformed is still a
//! frame, and the stream stays in step.

use std::fmt;
use std::io;

use bytes::{Buf, BytesMut};
use tokio_util::codec::Decoder;

use crate::message::{COMMON_HEADER_LEN, CommonHeader, DecodeError};

/// Default upper bound on one message, in bytes.
///
/// No defined message needs anywhere near this much. The largest are a Peer
/// Up carrying two OPENs and a Route Monitoring or Route Mirroring message
/// carrying a 65,535-byte RFC 8654 UPDATE; 1 MiB leaves room for TLVs while
/// bounding what one bad length field can make the station buffer.
pub const DEFAULT_MAX_MESSAGE_LEN: usize = 1 << 20;

/// A stream-level error: the stream cannot be read further.
#[derive(Debug)]
pub enum FrameError {
    /// Reading the socket failed.
    Io(io::Error),
    /// The common header is invalid, so the next message's start is unknown.
    Header(DecodeError),
    /// A message is longer than the configured maximum.
    TooLong {
        /// The length the header states.
        length: u32,
        /// The configured maximum.
        max: usize,
    },
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "BMP stream read failed: {e}"),
            Self::Header(e) => write!(f, "invalid BMP common header: {e}"),
            Self::TooLong { length, max } => {
                write!(
                    f,
                    "BMP message length {length} exceeds the {max}-byte maximum"
                )
            }
        }
    }
}

impl std::error::Error for FrameError {}

impl From<io::Error> for FrameError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// A [`Decoder`] yielding one BMP message per frame.
#[derive(Debug, Clone)]
pub struct BmpCodec {
    max_message_len: usize,
}

impl BmpCodec {
    /// A codec refusing messages longer than `max_message_len` bytes.
    #[must_use]
    pub fn new(max_message_len: usize) -> Self {
        Self { max_message_len }
    }
}

impl Default for BmpCodec {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_MESSAGE_LEN)
    }
}

impl Decoder for BmpCodec {
    type Item = BytesMut;
    type Error = FrameError;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<BytesMut>, FrameError> {
        if src.len() < COMMON_HEADER_LEN {
            return Ok(None);
        }
        let header = CommonHeader::decode(&src[..COMMON_HEADER_LEN]).map_err(FrameError::Header)?;
        let length = header.length as usize;
        if length > self.max_message_len {
            return Err(FrameError::TooLong {
                length: header.length,
                max: self.max_message_len,
            });
        }
        if src.len() < length {
            src.reserve(length - src.len());
            return Ok(None);
        }
        Ok(Some(src.split_to(length)))
    }

    fn decode_eof(&mut self, src: &mut BytesMut) -> Result<Option<BytesMut>, FrameError> {
        let frame = self.decode(src)?;
        if frame.is_none() {
            // A message cut off by the close is dropped: RFC 7854 §4.5, "a
            // monitoring station must always be prepared for the session to
            // terminate with no message", and a partial one is no message.
            src.advance(src.len());
        }
        Ok(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(version: u8, length: u32, kind: u8) -> Vec<u8> {
        let mut v = vec![version];
        v.extend_from_slice(&length.to_be_bytes());
        v.push(kind);
        v
    }

    #[test]
    fn waits_for_the_whole_message_then_splits_exactly_one() {
        // RFC 7854 §4.1: Message Length is the "Length of the message in
        // bytes (including headers, data, and encapsulated messages, if
        // any)", so a 10-byte message is the header plus four bytes.
        let mut codec = BmpCodec::default();
        let mut buf = BytesMut::from(&header(3, 10, 4)[..]);
        buf.extend_from_slice(&[0, 1]);
        assert_eq!(codec.decode(&mut buf).unwrap(), None);
        buf.extend_from_slice(&[0, 0, 0xAA, 0xBB]);
        let frame = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(frame.len(), 10);
        assert_eq!(&buf[..], &[0xAA, 0xBB]);
    }

    #[test]
    fn a_version_other_than_3_ends_the_stream() {
        // RFC 7854 §4.1: version 3 for this specification; '1' and '2' were
        // drafts whose header differs, so the length cannot be trusted.
        let mut codec = BmpCodec::default();
        let mut buf = BytesMut::from(&header(2, 6, 4)[..]);
        assert!(matches!(
            codec.decode(&mut buf),
            Err(FrameError::Header(DecodeError::UnsupportedVersion(2)))
        ));
    }

    #[test]
    fn a_length_shorter_than_the_header_ends_the_stream() {
        let mut codec = BmpCodec::default();
        let mut buf = BytesMut::from(&header(3, 5, 4)[..]);
        assert!(matches!(
            codec.decode(&mut buf),
            Err(FrameError::Header(DecodeError::InvalidLength(5)))
        ));
    }

    #[test]
    fn a_message_over_the_maximum_is_refused_before_it_is_buffered() {
        let mut codec = BmpCodec::new(64);
        let mut buf = BytesMut::from(&header(3, 65, 0)[..]);
        assert!(matches!(
            codec.decode(&mut buf),
            Err(FrameError::TooLong {
                length: 65,
                max: 64
            })
        ));
    }

    #[test]
    fn an_unknown_message_type_is_still_framed() {
        // RFC 7854 §4.1: unrecognized types MUST be ignored, which needs
        // the stream to stay in step past them.
        let mut codec = BmpCodec::default();
        let mut buf = BytesMut::from(&header(3, 7, 200)[..]);
        buf.extend_from_slice(&[0xFF]);
        assert_eq!(codec.decode(&mut buf).unwrap().unwrap().len(), 7);
    }

    #[test]
    fn a_message_cut_off_by_the_close_is_dropped() {
        let mut codec = BmpCodec::default();
        let mut buf = BytesMut::from(&header(3, 50, 0)[..]);
        assert_eq!(codec.decode_eof(&mut buf).unwrap(), None);
        assert!(buf.is_empty());
    }
}
