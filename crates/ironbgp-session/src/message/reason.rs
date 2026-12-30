//! What a NOTIFICATION says about why the session ended, for the log: its
//! registered names, those of the NOTIFICATION a Hard Reset carries, and the
//! limit a maximum-prefix Cease states.
//!
//! All of it is numbers and this crate's own names. The one text a peer can
//! send, RFC 9003's, is [`ShutdownCommunication`](super::ShutdownCommunication).

use std::fmt;

use ironbgp_types::{Afi, AfiSafi, Safi};

use super::{CeaseError, NotificationError, NotificationMessage};

impl NotificationMessage {
    /// The error and data of the NOTIFICATION a Cease / Hard Reset carries:
    /// "the Hard Reset encapsulates another NOTIFICATION message in its data
    /// portion", as `ErrCode`, Subcode, Data (RFC 8538 §3.1).
    ///
    /// `None` for any other NOTIFICATION, and for a Hard Reset whose data is
    /// too short for the two codes. One level only: a Hard Reset inside a Hard
    /// Reset is returned as it is.
    #[must_use]
    pub fn encapsulated(&self) -> Option<(NotificationError, &[u8])> {
        match (&self.error, self.data.as_slice()) {
            (NotificationError::Cease(CeaseError::HardReset), [code, subcode, data @ ..]) => {
                Some((NotificationError::from_codes(*code, *subcode), data))
            }
            _ => None,
        }
    }

    /// The names of its code and subcode, for a log line:
    /// `Cease/Administrative Shutdown`. A Hard Reset's are followed by what
    /// it carries: `Cease/Hard Reset (Cease/Maximum Number of Prefixes
    /// Reached)`.
    #[must_use]
    pub fn names(&self) -> NotificationNames<'_> {
        NotificationNames(self)
    }

    /// The limit a Cease / Maximum Number of Prefixes Reached states, as itself
    /// or inside a Hard Reset. RFC 4486 §4: "The message MAY optionally include
    /// the Address Family information [BGP-MP] and the upper bound in the
    /// "Data" field": AFI, SAFI and a 4-octet bound. `None` for data of any
    /// other length.
    #[must_use]
    pub fn prefix_limit(&self) -> Option<PrefixLimit> {
        let (error, data) = self
            .encapsulated()
            .unwrap_or_else(|| (self.error.clone(), &self.data));
        if error != NotificationError::Cease(CeaseError::MaximumNumberOfPrefixesReached) {
            return None;
        }
        let &[a0, a1, safi, b0, b1, b2, b3] = data else {
            return None;
        };
        Some(PrefixLimit {
            family: AfiSafi::new(Afi::new(u16::from_be_bytes([a0, a1])), Safi::new(safi)),
            bound: u32::from_be_bytes([b0, b1, b2, b3]),
        })
    }
}

/// [`NotificationMessage::names`].
#[derive(Debug, Clone, Copy)]
pub struct NotificationNames<'a>(&'a NotificationMessage);

impl fmt::Display for NotificationNames<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let outer = &self.0.error;
        write!(f, "{}/{}", outer.code_name(), outer.subcode_name())?;
        if *outer != NotificationError::Cease(CeaseError::HardReset) {
            return Ok(());
        }
        match self.0.encapsulated() {
            Some((inner, _)) => {
                write!(f, " ({}/{}", inner.code_name(), inner.subcode_name())?;
                // The line's own code fields are the Hard Reset's.
                if inner.subcode_name() == "Unknown" {
                    let (code, subcode) = inner.codes();
                    write!(f, ", code {code} subcode {subcode}")?;
                }
                f.write_str(")")
            }
            None => f.write_str(" (no reason given)"),
        }
    }
}

/// The limit a peer says was reached: [`NotificationMessage::prefix_limit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrefixLimit {
    pub family: AfiSafi,
    pub bound: u32,
}

impl fmt::Display for PrefixLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.family, self.bound)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// A NOTIFICATION from the octets after the header: code, subcode, data.
    fn received(body: &[u8]) -> NotificationMessage {
        NotificationMessage {
            error: NotificationError::from_codes(body[0], body[1]),
            data: body[2..].to_vec(),
        }
    }

    fn names(body: &[u8]) -> String {
        received(body).names().to_string()
    }

    /// RFC 8538 §3.1's encoding, with the subcodes §5.1 suggests it for, and
    /// what FRR 10.7.1 sent at its limit (`06 09 06 01 00 01 01 00 00 00 64`).
    #[test]
    fn a_hard_reset_is_named_with_what_it_carries() {
        assert_eq!(
            names(&[6, 9, 6, 1, 0, 1, 1, 0, 0, 0, 100]),
            "Cease/Hard Reset (Cease/Maximum Number of Prefixes Reached)"
        );
        assert_eq!(
            names(&[6, 9, 6, 2, 3, b'b', b'y', b'e']),
            "Cease/Hard Reset (Cease/Administrative Shutdown)"
        );
        assert_eq!(
            names(&[6, 9, 4, 0]),
            "Cease/Hard Reset (Hold Timer Expired/Unspecific)"
        );
        // Any other is named as before, whatever its data holds.
        assert_eq!(names(&[6, 2]), "Cease/Administrative Shutdown");
        assert_eq!(names(&[6, 4, 6, 1]), "Cease/Administrative Reset");
    }

    #[test]
    fn a_malformed_hard_reset_is_still_named_as_one() {
        // §3.1's two codes missing, or the second.
        for body in [&[6, 9][..], &[6, 9, 6]] {
            assert_eq!(names(body), "Cease/Hard Reset (no reason given)");
            assert_eq!(received(body).encapsulated(), None);
        }
        // Codes nobody registered keep their numbers.
        assert_eq!(
            names(&[6, 9, 200, 7]),
            "Cease/Hard Reset (Unknown/Unknown, code 200 subcode 7)"
        );
        assert_eq!(
            names(&[6, 9, 6, 77]),
            "Cease/Hard Reset (Cease/Unknown, code 6 subcode 77)"
        );
        // One level: what the inner one carries is not looked at.
        let nested = [6, 9, 6, 9, 6, 9, 6, 1, 0, 1, 1, 0, 0, 0, 100];
        assert_eq!(names(&nested), "Cease/Hard Reset (Cease/Hard Reset)");
        assert_eq!(received(&nested).prefix_limit(), None);
    }

    /// RFC 4486 §4, Figure 1: AFI (2 octets), SAFI (1), upper bound (4).
    #[test]
    fn the_limit_a_cease_states_is_read_in_either_form() {
        let shown = |body: &[u8]| received(body).prefix_limit().map(|l| l.to_string());
        let ipv4 = [0, 1, 1, 0, 0, 0, 100];
        assert_eq!(
            shown(&[&[6, 1], &ipv4[..]].concat()).as_deref(),
            Some("IPv4 unicast 100")
        );
        assert_eq!(
            shown(&[6, 9, 6, 1, 0, 2, 1, 0, 1, 0, 0]).as_deref(),
            Some("IPv6 unicast 65536")
        );
        // Optional, so absent; and any other length is not Figure 1's.
        for cut in 0..ipv4.len() {
            assert_eq!(shown(&[&[6, 1], &ipv4[..cut]].concat()), None, "{cut}");
            assert_eq!(shown(&[&[6, 9, 6, 1], &ipv4[..cut]].concat()), None);
        }
        assert_eq!(shown(&[&[6, 1], &ipv4[..], &[0]].concat()), None);
        // The same octets under another subcode mean something else.
        assert_eq!(shown(&[&[6, 8], &ipv4[..]].concat()), None);
    }

    proptest! {
        /// Whatever a peer sends: one printable line, a Hard Reset always
        /// named as one, and a short one.
        #[test]
        fn any_notification_is_named_on_one_short_line(
            body in proptest::collection::vec(any::<u8>(), 2..300),
            hard in any::<bool>(),
        ) {
            let mut body = body;
            if hard {
                body[..2].copy_from_slice(&[6, 9]);
            }
            let n = received(&body);
            let limit = n.prefix_limit().map(|l| l.to_string()).unwrap_or_default();
            let line = format!("{}{limit}", n.names());
            prop_assert!(line.chars().all(|c| !c.is_control()), "{:?}", line);
            prop_assert!(line.len() < 200, "{}", line);
            prop_assert_eq!(line.starts_with("Cease/Hard Reset ("), body[..2] == [6, 9]);
        }
    }
}
