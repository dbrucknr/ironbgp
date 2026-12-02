//! Which AS numbers can identify a configured speaker or peer.
//!
//! - AS 0 is refused: RFC 7607 §2, "A router MUST NOT initiate a connection
//!   claiming to be AS 0", and an OPEN that names it as the peer AS is aborted.
//! - AS 23456 (`AS_TRANS`) is refused: RFC 6793 §3 reserves it as the
//!   two-octet placeholder that stands for a four-octet number in two-octet
//!   contexts, and §9 has IANA record it so. It is not an identity. (The gRPC
//!   `AddPeer` already refused it for `remote_as`; the TOML file did not.)
//! - 65535 and 4294967295, the "last" AS numbers, are **accepted**: RFC 7300 §5
//!   says implementations "SHOULD NOT treat the use of Last ASNs as any type of
//!   protocol error", and only "MAY generate a warning" when one is the local
//!   AS. Private-use (RFC 6996) and documentation (RFC 5398) numbers are
//!   ordinary speaker identities and are accepted without comment.

use std::fmt;

/// The AS number `RFC 6793` reserves as the placeholder for four-octet numbers.
pub(super) const AS_TRANS: u32 = 23456;
/// The last 16-bit AS number, reserved by RFC 7300.
const LAST_16_BIT: u32 = 65_535;
/// The last 32-bit AS number, reserved by RFC 7300.
const LAST_32_BIT: u32 = u32::MAX;

/// Why an AS number cannot identify a speaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unusable {
    /// RFC 7607.
    Zero,
    /// RFC 6793.
    AsTrans,
}

impl fmt::Display for Unusable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Zero => {
                f.write_str("AS 0 is reserved and cannot identify a BGP speaker (RFC 7607 §2)")
            }
            Self::AsTrans => f.write_str(
                "AS 23456 is AS_TRANS, the reserved placeholder for four-octet AS numbers \
                 (RFC 6793 §3), and cannot identify a BGP speaker",
            ),
        }
    }
}

/// Whether `asn` can be the AS number of a configured speaker or peer.
pub(crate) fn check_speaker(asn: u32) -> Result<(), Unusable> {
    match asn {
        0 => Err(Unusable::Zero),
        AS_TRANS => Err(Unusable::AsTrans),
        _ => Ok(()),
    }
}

/// A "Last ASN" (RFC 7300): usable, but not meant to be configured as one's own.
pub(crate) fn is_last_asn(asn: u32) -> bool {
    asn == LAST_16_BIT || asn == LAST_32_BIT
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 7607 §2 and RFC 6793 §3 are the only reasons to refuse a number.
    #[test]
    fn only_zero_and_as_trans_are_unusable() {
        assert_eq!(check_speaker(0), Err(Unusable::Zero));
        assert_eq!(check_speaker(23456), Err(Unusable::AsTrans));
        // RFC 6996 private use, RFC 5398 documentation, RFC 7300 last ASNs:
        // none is forbidden to a speaker.
        for asn in [
            1,
            64496,
            64511,
            64512,
            65534,
            65535,
            65536,
            65551,
            4_200_000_000,
            4_294_967_294,
            4_294_967_295,
        ] {
            assert_eq!(check_speaker(asn), Ok(()), "AS {asn}");
        }
    }

    /// RFC 7300 §1, §6: IANA reserved exactly these two.
    #[test]
    fn the_last_asns_are_65535_and_4294967295() {
        for asn in [65535, 4_294_967_295] {
            assert!(is_last_asn(asn), "AS {asn}");
        }
        for asn in [0, 65534, 65536, 4_294_967_294] {
            assert!(!is_last_asn(asn), "AS {asn}");
        }
    }
}
