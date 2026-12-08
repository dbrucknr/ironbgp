//! [`Prefix`]: a checked CIDR prefix, held in one spelling per destination.

use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    ops::Deref,
    str::FromStr,
};

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

/// An IPv4 or IPv6 prefix in CIDR notation, such as `"10.0.0.0/8"`.
///
/// Holding one means the text was an address, a `/` and a decimal length no
/// longer than the address family allows. Parsing puts it in one spelling per
/// destination (`DECISIONS.md` ADR-070):
///
/// - the bits past the length are cleared, since RFC 4271 §4.3 says "the
///   value of the trailing bits is irrelevant": `10.0.0.1/8` is `10.0.0.0/8`;
/// - an IPv6 address is written as RFC 5952 §4 recommends (lowercase, no
///   leading zeros, the longest run of zero fields as `::`), so `2001:DB8::/32`
///   and `2001:0db8:0:0:0:0:0:0/32` are both `2001:db8::/32`.
///
/// Equality and hashing therefore compare destinations, not spellings, and two
/// equal prefixes print the same. The address family is part of the value:
/// `::ffff:10.0.0.0/104` is not `10.0.0.0/8`. Ordering is by the canonical
/// text: total and consistent with equality, but not numeric.
///
/// It reads as a [`str`], the canonical text. Comparing a `Prefix` with a
/// string parses the string, so another spelling of the same prefix is equal
/// and text that is not a prefix is not.
///
/// # Examples
///
/// ```
/// use pathvector_client::types::Prefix;
///
/// let prefix: Prefix = "10.0.0.0/8".parse()?;
/// assert_eq!(prefix, "10.0.0.0/8");
/// assert_eq!(prefix.network(), "10.0.0.0".parse::<std::net::IpAddr>()?);
/// assert_eq!(prefix.length(), 8);
///
/// // Host bits and IPv6 spellings do not make another prefix.
/// assert_eq!("10.0.0.1/8".parse::<Prefix>()?, prefix);
/// assert_eq!("10.0.0.1/8".parse::<Prefix>()?.as_str(), "10.0.0.0/8");
/// assert_eq!(prefix, "10.9.9.9/8");
/// assert_eq!("2001:DB8:0::/32".parse::<Prefix>()?.as_str(), "2001:db8::/32");
///
/// assert!("10.0.0.0".parse::<Prefix>().is_err(), "no length");
/// assert!("10.0.0.0/33".parse::<Prefix>().is_err(), "too long for IPv4");
/// assert!("not-a-prefix".parse::<Prefix>().is_err());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(try_from = "String", into = "String"))]
pub struct Prefix(String);

/// The text is not a CIDR prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidPrefix(pub String);

impl fmt::Display for InvalidPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid CIDR prefix: {:?}", self.0)
    }
}

impl std::error::Error for InvalidPrefix {}

/// The network address and length of `text`, if it is a CIDR prefix. The
/// address has every bit past the length cleared.
fn parts(text: &str) -> Option<(IpAddr, u8)> {
    let (address, length) = text.split_once('/')?;
    let address: IpAddr = address.parse().ok()?;
    // `u8::from_str` also takes a leading `+`.
    if !length.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let length: u8 = length.parse().ok()?;
    let network = match address {
        IpAddr::V4(a) if length <= 32 => {
            // `checked_shl` is `None` for a shift by the full width: length 0.
            let mask = u32::MAX.checked_shl(32 - u32::from(length)).unwrap_or(0);
            IpAddr::V4(Ipv4Addr::from(a.to_bits() & mask))
        }
        IpAddr::V6(a) if length <= 128 => {
            let mask = u128::MAX.checked_shl(128 - u32::from(length)).unwrap_or(0);
            IpAddr::V6(Ipv6Addr::from(a.to_bits() & mask))
        }
        _ => return None,
    };
    Some((network, length))
}

impl Prefix {
    /// The network address: the address with every bit past the length
    /// cleared.
    ///
    /// # Panics
    ///
    /// Never: construction checked the text.
    #[must_use]
    pub fn network(&self) -> IpAddr {
        parts(&self.0).expect("checked on construction").0
    }

    /// The network address, as [`network`](Self::network).
    ///
    /// Before 0.2.0 this kept any host bits of the text it was parsed from;
    /// parsing now clears them.
    #[deprecated(
        since = "0.2.0",
        note = "use `network()`: parsing now clears the host bits"
    )]
    #[must_use]
    pub fn address(&self) -> IpAddr {
        self.network()
    }

    /// The prefix length.
    ///
    /// # Panics
    ///
    /// Never: construction checked the text.
    #[must_use]
    pub fn length(&self) -> u8 {
        parts(&self.0).expect("checked on construction").1
    }

    /// The prefix as canonical text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Prefix {
    type Error = InvalidPrefix;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        match parts(&text) {
            Some((network, length)) => {
                let canonical = format!("{network}/{length}");
                // Most text is canonical already: keep its allocation.
                Ok(Self(if canonical == text { text } else { canonical }))
            }
            None => Err(InvalidPrefix(text)),
        }
    }
}

impl FromStr for Prefix {
    type Err = InvalidPrefix;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::try_from(text.to_owned())
    }
}

impl From<Prefix> for String {
    fn from(prefix: Prefix) -> Self {
        prefix.0
    }
}

impl Deref for Prefix {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for Prefix {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Prefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `pad`, so that column widths in a format string apply.
        f.pad(&self.0)
    }
}

/// Whether `text` is a spelling of `prefix`.
fn spells(prefix: &Prefix, text: &str) -> bool {
    // The canonical spelling needs no allocation.
    prefix.0 == text || text.parse::<Prefix>().is_ok_and(|other| *prefix == other)
}

impl PartialEq<str> for Prefix {
    fn eq(&self, other: &str) -> bool {
        spells(self, other)
    }
}

impl PartialEq<&str> for Prefix {
    fn eq(&self, other: &&str) -> bool {
        spells(self, other)
    }
}

impl PartialEq<String> for Prefix {
    fn eq(&self, other: &String) -> bool {
        spells(self, other)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    fn prefix(text: &str) -> Prefix {
        text.parse().unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn accepts_both_families_at_every_length_bound() {
        for text in [
            "0.0.0.0/0",
            "255.255.255.255/32",
            "10.0.0.0/8",
            "::/0",
            "2001:db8::1/128",
            "2001:db8::/32",
            "::ffff:192.0.2.0/120",
        ] {
            assert_eq!(prefix(text).as_str(), text, "already canonical");
        }
    }

    /// RFC 4271 §4.3: "the value of the trailing bits is irrelevant". The
    /// expected networks are worked out by hand from each length, not by the
    /// masking code under test.
    #[test]
    fn ipv4_host_bits_are_cleared() {
        for (text, canonical) in [
            ("10.0.0.1/8", "10.0.0.0/8"),
            ("10.255.255.255/8", "10.0.0.0/8"),
            ("192.0.2.130/25", "192.0.2.128/25"),
            ("192.0.2.129/31", "192.0.2.128/31"),
            ("192.0.2.129/32", "192.0.2.129/32"),
            ("255.255.255.255/0", "0.0.0.0/0"),
            ("172.31.255.255/12", "172.16.0.0/12"),
        ] {
            let p = prefix(text);
            assert_eq!(p.as_str(), canonical, "{text}");
            assert_eq!(p.to_string(), canonical, "{text}");
            assert_eq!(p, prefix(canonical), "{text}");
            assert_eq!(
                p.network(),
                canonical
                    .split('/')
                    .next()
                    .unwrap()
                    .parse::<IpAddr>()
                    .unwrap()
            );
        }
    }

    /// RFC 5952 §4: lowercase (§4.3), no leading zeros (§4.1), `::` as long
    /// as possible (§4.2.1), and not for one zero field (§4.2.2).
    #[test]
    fn ipv6_spellings_are_one_prefix() {
        for (text, canonical) in [
            ("2001:DB8::/32", "2001:db8::/32"),
            (
                "2001:0db8:0000:0000:0000:0000:0000:0000/32",
                "2001:db8::/32",
            ),
            ("2001:Db8:0:0::/32", "2001:db8::/32"),
            ("2001:db8::ffff/32", "2001:db8::/32"),
            (
                "2001:0DB8:0000:0001:0001:0001:0001:0001/128",
                "2001:db8:0:1:1:1:1:1/128",
            ),
            ("2001:db8:0:0:1:0:0:1/128", "2001:db8::1:0:0:1/128"),
            ("FE80:0:0:0:0:0:0:1/10", "fe80::/10"),
            ("::FFFF:192.0.2.1/120", "::ffff:192.0.2.0/120"),
        ] {
            let p = prefix(text);
            assert_eq!(p.as_str(), canonical, "{text}");
            assert_eq!(p, prefix(canonical), "{text}");
            assert_eq!(p, canonical, "{text}");
            assert_eq!(prefix(canonical), text, "a string is compared by value");
        }
    }

    #[test]
    fn equal_prefixes_hash_alike() {
        let set: HashSet<Prefix> = ["10.0.0.1/8", "10.0.0.0/8", "10.1.2.3/8"]
            .into_iter()
            .map(prefix)
            .collect();
        assert_eq!(set.len(), 1);
        assert!(set.contains(&prefix("10.200.0.0/8")));

        let set: HashSet<Prefix> = ["2001:DB8::/32", "2001:db8:0::1/32"]
            .into_iter()
            .map(prefix)
            .collect();
        assert_eq!(set.len(), 1);
    }

    #[test]
    fn different_destinations_differ() {
        for (a, b) in [
            ("10.0.0.0/8", "10.0.0.0/9"),
            ("10.0.0.0/8", "11.0.0.0/8"),
            ("10.128.0.0/9", "10.0.0.0/9"),
            // Same bits, other family (RFC 4291 §2.5.5.2 mapped address).
            ("10.0.0.0/8", "::ffff:10.0.0.0/104"),
            ("::/0", "0.0.0.0/0"),
            ("2001:db8::/32", "2001:db9::/32"),
        ] {
            assert_ne!(prefix(a), prefix(b), "{a} vs {b}");
            assert_ne!(prefix(a), b, "{a} vs {b}");
        }
    }

    #[test]
    fn comparing_with_text_that_is_not_a_prefix_is_unequal() {
        let p = prefix("10.0.0.0/8");
        assert_ne!(p, "10.0.0.0");
        assert_ne!(p, "not-a-prefix");
        assert_ne!(p, String::new());
    }

    #[test]
    fn rejects_what_is_not_cidr() {
        for text in [
            "",
            "/",
            "not-a-prefix",
            "10.0.0.0",
            "10.0.0.0/",
            "/8",
            "10.0.0/8",
            "10.0.0.0/33",
            "2001:db8::/129",
            "10.0.0.0/+8",
            "10.0.0.0/-1",
            "10.0.0.0/8 ",
            " 10.0.0.0/8",
            "10.0.0.0/8/8",
            "10.0.0.0/256",
            "fe80::1%eth0/64",
        ] {
            assert_eq!(
                text.parse::<Prefix>(),
                Err(InvalidPrefix(text.to_owned())),
                "{text:?}"
            );
        }
    }

    #[test]
    fn column_widths_apply() {
        let prefix: Prefix = "10.0.0.0/8".parse().unwrap();
        assert_eq!(format!("{prefix:<12}|"), "10.0.0.0/8  |");
    }

    #[cfg(feature = "serde")]
    #[test]
    fn deserializing_checks_and_canonicalises_the_text() {
        assert!(serde_json::from_str::<Prefix>(r#""10.0.0.0/8""#).is_ok());
        assert!(serde_json::from_str::<Prefix>(r#""not-a-prefix""#).is_err());
        let prefix: Prefix = serde_json::from_str(r#""10.0.0.1/8""#).unwrap();
        assert_eq!(serde_json::to_string(&prefix).unwrap(), r#""10.0.0.0/8""#);
    }
}
