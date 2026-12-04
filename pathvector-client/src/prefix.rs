//! [`Prefix`]: a checked CIDR prefix.

use std::{fmt, net::IpAddr, ops::Deref, str::FromStr};

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

/// An IPv4 or IPv6 prefix in CIDR notation, such as `"10.0.0.0/8"`.
///
/// Holding one means the text is an address, a `/` and a decimal length no
/// longer than the address family allows. The text is kept as given: host bits
/// are not cleared (RFC 4271 §4.3 makes the bits past the length irrelevant)
/// and an IPv6 address is not respelled. Equality compares that text.
///
/// It reads as a [`str`].
///
/// # Examples
///
/// ```
/// use pathvector_client::types::Prefix;
///
/// let prefix: Prefix = "10.0.0.0/8".parse()?;
/// assert_eq!(prefix, "10.0.0.0/8");
/// assert_eq!(prefix.address(), "10.0.0.0".parse::<std::net::IpAddr>()?);
/// assert_eq!(prefix.length(), 8);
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

/// The two parts of `text`, if it is a CIDR prefix.
fn parts(text: &str) -> Option<(IpAddr, u8)> {
    let (address, length) = text.split_once('/')?;
    let address: IpAddr = address.parse().ok()?;
    // `u8::from_str` also takes a leading `+`.
    if !length.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let length: u8 = length.parse().ok()?;
    let longest = if address.is_ipv4() { 32 } else { 128 };
    (length <= longest).then_some((address, length))
}

impl Prefix {
    /// The address, with any host bits as given.
    ///
    /// # Panics
    ///
    /// Never: construction checked the text.
    #[must_use]
    pub fn address(&self) -> IpAddr {
        parts(&self.0).expect("checked on construction").0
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

    /// The prefix as text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Prefix {
    type Error = InvalidPrefix;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        if parts(&text).is_some() {
            Ok(Self(text))
        } else {
            Err(InvalidPrefix(text))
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

impl PartialEq<str> for Prefix {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for Prefix {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<String> for Prefix {
    fn eq(&self, other: &String) -> bool {
        &self.0 == other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_both_families_at_every_length_bound() {
        for text in [
            "0.0.0.0/0",
            "255.255.255.255/32",
            "10.1.2.3/8",
            "::/0",
            "2001:db8::1/128",
            "2001:DB8::/32",
            "::ffff:192.0.2.0/120",
        ] {
            let prefix: Prefix = text.parse().unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(prefix, text, "kept as given");
        }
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
    fn deserializing_checks_the_text() {
        assert!(serde_json::from_str::<Prefix>(r#""10.0.0.0/8""#).is_ok());
        assert!(serde_json::from_str::<Prefix>(r#""not-a-prefix""#).is_err());
        let prefix: Prefix = "10.0.0.0/8".parse().unwrap();
        assert_eq!(serde_json::to_string(&prefix).unwrap(), r#""10.0.0.0/8""#);
    }
}
