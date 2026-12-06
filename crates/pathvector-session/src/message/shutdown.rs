//! The Shutdown Communication of RFC 9003: why a peer ends a session.

use super::NotificationMessage;

/// Cease (RFC 4486).
const CEASE: u8 = 6;
/// The Cease subcodes RFC 9003 §2 gives a communication: "The Error Subcode
/// value MUST be one of the following values: 2 ("Administrative Shutdown") or
/// 4 ("Administrative Reset")."
const ADMINISTRATIVE_SHUTDOWN: u8 = 2;
const ADMINISTRATIVE_RESET: u8 = 4;
/// Cease / Hard Reset (RFC 8538 §3.1).
const HARD_RESET: u8 = 9;

/// What the data of an Administrative Shutdown or Administrative Reset holds:
/// a Length octet and that many octets of UTF-8 (RFC 9003 §2).
///
/// Only [`Text`](Self::Text) is text. §2: "A receiving BGP speaker MUST NOT
/// interpret invalid UTF-8 sequences."
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownCommunication<'a> {
    /// None: no data, or a Length of zero.
    Absent,
    /// The communication. Chosen by the peer, so it may hold line breaks and
    /// other control characters (RFC 9003 §6): escape it where it is shown.
    Text(&'a str),
    /// The Length is more than the octets that follow it.
    Truncated {
        /// The Length octet.
        declared: u8,
        /// What followed it.
        available: &'a [u8],
    },
    /// The octets the Length covers are not valid UTF-8.
    InvalidUtf8(&'a [u8]),
}

impl<'a> ShutdownCommunication<'a> {
    /// Reads the data field. Octets after those the Length covers are ignored;
    /// RFC 9003 gives them no meaning.
    #[must_use]
    pub fn parse(data: &'a [u8]) -> Self {
        let Some((&declared, rest)) = data.split_first() else {
            return Self::Absent;
        };
        let Some(octets) = rest.get(..usize::from(declared)) else {
            return Self::Truncated {
                declared,
                available: rest,
            };
        };
        match std::str::from_utf8(octets) {
            Ok("") => Self::Absent,
            Ok(text) => Self::Text(text),
            Err(_) => Self::InvalidUtf8(octets),
        }
    }
}

impl NotificationMessage {
    /// The Shutdown Communication, if this NOTIFICATION is one that carries it:
    /// a Cease / Administrative Shutdown or Administrative Reset, as itself or
    /// inside a Hard Reset (RFC 8538 §5.2: "The encapsulated message MUST
    /// subsequently be processed according to" the shutdown communication
    /// specification, now RFC 9003).
    #[must_use]
    pub fn shutdown_communication(&self) -> Option<ShutdownCommunication<'_>> {
        let (code, subcode) = self.error.as_codes();
        // RFC 8538 §3.1: a Hard Reset's data is ErrCode, Subcode, Data.
        let (code, subcode, data) = match (code, subcode, self.data.as_slice()) {
            (CEASE, HARD_RESET, [code, subcode, data @ ..]) => (*code, *subcode, data),
            (code, subcode, data) => (code, subcode, data),
        };
        (code == CEASE && matches!(subcode, ADMINISTRATIVE_SHUTDOWN | ADMINISTRATIVE_RESET))
            .then(|| ShutdownCommunication::parse(data))
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::message::{NotificationError, decode_shutdown_message, encode_shutdown_message};

    /// A NOTIFICATION built from the codes on the wire.
    fn notification(code: u8, subcode: u8, data: &[u8]) -> NotificationMessage {
        NotificationMessage {
            error: NotificationError::from_codes(code, subcode),
            data: data.to_vec(),
        }
    }

    #[test]
    fn rfc9003_2_shutdown_and_reset_carry_a_communication() {
        for subcode in [2, 4] {
            let n = notification(6, subcode, b"\x03bye");
            assert_eq!(
                n.shutdown_communication(),
                Some(ShutdownCommunication::Text("bye")),
                "{subcode}"
            );
        }
        // Every other Cease subcode, and the same subcodes of another code.
        for (code, subcode) in [
            (6, 1),
            (6, 3),
            (6, 5),
            (6, 6),
            (6, 8),
            (6, 10),
            (3, 2),
            (2, 4),
        ] {
            let n = notification(code, subcode, b"\x03bye");
            assert_eq!(n.shutdown_communication(), None, "{code}/{subcode}");
        }
    }

    #[test]
    fn rfc9003_2_no_data_and_a_zero_length_mean_no_communication() {
        assert_eq!(
            ShutdownCommunication::parse(&[]),
            ShutdownCommunication::Absent
        );
        assert_eq!(
            ShutdownCommunication::parse(&[0]),
            ShutdownCommunication::Absent
        );
    }

    #[test]
    fn rfc9003_2_a_length_past_the_data_is_not_a_communication() {
        assert_eq!(
            ShutdownCommunication::parse(b"\x0ahi!"),
            ShutdownCommunication::Truncated {
                declared: 10,
                available: b"hi!"
            }
        );
        assert_eq!(
            ShutdownCommunication::parse(&[1]),
            ShutdownCommunication::Truncated {
                declared: 1,
                available: b""
            }
        );
        assert_eq!(decode_shutdown_message(b"\x0ahi!"), None);
        assert_eq!(decode_shutdown_message(&[1]), None);
    }

    #[test]
    fn rfc9003_2_the_length_covers_exactly_that_many_octets() {
        // 255 octets, the most the field can state.
        let longest = [&[255][..], &[b'a'; 255]].concat();
        assert_eq!(
            ShutdownCommunication::parse(&longest),
            ShutdownCommunication::Text(&"a".repeat(255))
        );
        assert_eq!(
            ShutdownCommunication::parse(&longest[..255]),
            ShutdownCommunication::Truncated {
                declared: 255,
                available: &[b'a'; 254]
            }
        );
        // What follows the Length's octets is not part of it.
        assert_eq!(
            ShutdownCommunication::parse(b"\x02hi!"),
            ShutdownCommunication::Text("hi")
        );
    }

    #[test]
    fn rfc9003_2_multibyte_text_is_counted_in_octets() {
        // U+00E9 is two octets, U+20AC three, U+1F600 four.
        for text in ["\u{e9}", "\u{20ac}", "\u{1f600}"] {
            let octets = text.as_bytes();
            let length = u8::try_from(octets.len()).unwrap();
            let whole = [&[length][..], octets].concat();
            assert_eq!(
                ShutdownCommunication::parse(&whole),
                ShutdownCommunication::Text(text)
            );
            // A Length that stops inside the character.
            let cut = [&[length - 1][..], octets].concat();
            assert_eq!(
                ShutdownCommunication::parse(&cut),
                ShutdownCommunication::InvalidUtf8(&octets[..octets.len() - 1])
            );
        }
    }

    #[test]
    fn rfc9003_2_invalid_and_overlong_utf8_is_not_interpreted() {
        // A lone continuation octet, an overlong '/', a UTF-16 surrogate.
        for octets in [&[0x80][..], &[0xc0, 0xaf], &[0xed, 0xa0, 0x80]] {
            let data = [&[u8::try_from(octets.len()).unwrap()][..], octets].concat();
            assert_eq!(
                ShutdownCommunication::parse(&data),
                ShutdownCommunication::InvalidUtf8(octets)
            );
            assert_eq!(decode_shutdown_message(&data), None);
        }
    }

    #[test]
    fn rfc8538_5_2_a_hard_reset_carries_the_encapsulated_communication() {
        // Cease / Hard Reset { Cease / Administrative Reset, Length 3, "bye" }.
        let n = notification(6, 9, b"\x06\x04\x03bye");
        assert_eq!(
            n.shutdown_communication(),
            Some(ShutdownCommunication::Text("bye"))
        );
        // Encapsulating something else, or too little to name anything.
        for data in [&b"\x06\x03"[..], b"\x04\x00", b"\x06", b""] {
            assert_eq!(notification(6, 9, data).shutdown_communication(), None);
        }
        // An encapsulated Administrative Shutdown with no message.
        assert_eq!(
            notification(6, 9, b"\x06\x02").shutdown_communication(),
            Some(ShutdownCommunication::Absent)
        );
    }

    proptest! {
        /// Whatever the octets, text comes only from a Length the data covers.
        #[test]
        fn prop_text_is_exactly_the_declared_valid_octets(
            data in prop::collection::vec(any::<u8>(), 0..300),
        ) {
            if let ShutdownCommunication::Text(text) = ShutdownCommunication::parse(&data) {
                prop_assert_eq!(text.len(), usize::from(data[0]));
                prop_assert_eq!(text.as_bytes(), &data[1..=text.len()]);
            }
        }

        /// What this side encodes, it reads back as the same text.
        #[test]
        fn prop_encoded_communications_are_read_back(text in "\\PC{1,40}") {
            let data = encode_shutdown_message(&text);
            let ShutdownCommunication::Text(read) = ShutdownCommunication::parse(&data) else {
                return Err(TestCaseError::fail("not read as text"));
            };
            prop_assert!(text.starts_with(read));
        }
    }
}
