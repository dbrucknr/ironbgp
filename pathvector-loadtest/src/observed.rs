//! What a peer has been told: the routes it currently holds from the daemon,
//! rebuilt from the UPDATEs it received.
//!
//! Each prefix maps to the exact path-attribute bytes of the UPDATE that last
//! announced it, so two daemons compared through this agree only if they
//! advertised byte-identical routes. IPv4 unicast only, as carried in the
//! UPDATE's own Withdrawn Routes and NLRI fields (RFC 4271 §4.3).

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    net::Ipv4Addr,
};

/// `(prefix, length) → path attributes` as last announced.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ObservedRib {
    routes: BTreeMap<(Ipv4Addr, u8), Vec<u8>>,
}

impl ObservedRib {
    /// Applies one UPDATE message body (everything after the 19-byte
    /// header): withdrawals first, then announcements, as RFC 4271 §4.3
    /// orders the fields. An End-of-RIB marker changes nothing.
    ///
    /// # Errors
    ///
    /// A body whose lengths do not add up.
    pub fn apply(&mut self, body: &[u8]) -> Result<(), String> {
        let withdrawn_len = usize::from(read_u16(body, 0)?);
        let withdrawn = body
            .get(2..2 + withdrawn_len)
            .ok_or("withdrawn routes overrun the UPDATE")?;
        let attr_at = 2 + withdrawn_len;
        let attr_len = usize::from(read_u16(body, attr_at)?);
        let attrs = body
            .get(attr_at + 2..attr_at + 2 + attr_len)
            .ok_or("path attributes overrun the UPDATE")?;
        let nlri = &body[attr_at + 2 + attr_len..];

        for p in prefixes(withdrawn)? {
            self.routes.remove(&p);
        }
        for p in prefixes(nlri)? {
            self.routes.insert(p, attrs.to_vec());
        }
        Ok(())
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.routes.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }

    /// One line per prefix, sorted: `prefix/len <hex attributes>`.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        self.routes
            .iter()
            .map(|((addr, len), attrs)| {
                let mut line = format!("{addr}/{len} ");
                for b in attrs {
                    let _ = write!(line, "{b:02x}");
                }
                line
            })
            .collect()
    }

    /// The prefixes held, as `addr/len` strings.
    pub fn prefixes(&self) -> impl Iterator<Item = String> + '_ {
        self.routes.keys().map(|(a, l)| format!("{a}/{l}"))
    }
}

/// RFC 1997 well-known communities that forbid advertising a route to an
/// external peer: `NO_EXPORT` ("MUST NOT be advertised outside a BGP
/// confederation boundary"), `NO_ADVERTISE` ("MUST NOT be advertised to other
/// BGP peers") and `NO_EXPORT_SUBCONFED` ("MUST NOT be advertised to external
/// BGP peers").
pub const SUPPRESS_TO_EXTERNAL: [u32; 3] = [0xFFFF_FF01, 0xFFFF_FF02, 0xFFFF_FF03];

/// Of the Loc-RIB's best routes, given as `(prefix, communities)`, the
/// prefixes an external peer with an accepting export policy, which is the
/// source of none of them, should hold: every one not carrying an
/// [`SUPPRESS_TO_EXTERNAL`] community. Other export rules (RFC 9234 roles,
/// routes too long for one UPDATE) are not modelled; the observer has no
/// role, and a route that cannot be sent shows up as missing.
#[must_use]
pub fn exportable_to_external<'a>(
    loc_rib: impl IntoIterator<Item = (&'a str, &'a [u32])>,
) -> BTreeSet<String> {
    loc_rib
        .into_iter()
        .filter(|(_, communities)| !communities.iter().any(|c| SUPPRESS_TO_EXTERNAL.contains(c)))
        .map(|(prefix, _)| prefix.to_string())
        .collect()
}

/// How what a peer holds differs from what it should.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ExportCheck {
    /// Expected but not held.
    pub missing: Vec<String>,
    /// Held but not expected, e.g. a suppressed route that leaked.
    pub unexpected: Vec<String>,
}

impl ExportCheck {
    #[must_use]
    pub fn compare(expected: &BTreeSet<String>, held: &BTreeSet<String>) -> Self {
        Self {
            missing: expected.difference(held).cloned().collect(),
            unexpected: held.difference(expected).cloned().collect(),
        }
    }

    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.missing.is_empty() && self.unexpected.is_empty()
    }
}

fn read_u16(b: &[u8], at: usize) -> Result<u16, String> {
    match b.get(at..at + 2) {
        Some(&[hi, lo]) => Ok(u16::from_be_bytes([hi, lo])),
        _ => Err(format!("UPDATE too short for a length at offset {at}")),
    }
}

/// Decodes a run of `(length, prefix)` NLRI (RFC 4271 §4.3).
fn prefixes(mut b: &[u8]) -> Result<Vec<(Ipv4Addr, u8)>, String> {
    let mut out = Vec::new();
    while let Some((&len, rest)) = b.split_first() {
        if len > 32 {
            return Err(format!("IPv4 prefix length {len}"));
        }
        let n = usize::from(len).div_ceil(8);
        let bytes = rest.get(..n).ok_or("NLRI overruns the UPDATE")?;
        let mut octets = [0u8; 4];
        octets[..n].copy_from_slice(bytes);
        out.push((Ipv4Addr::from(octets), len));
        b = &rest[n..];
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(withdrawn: &[u8], attrs: &[u8], nlri: &[u8]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&u16::try_from(withdrawn.len()).unwrap().to_be_bytes());
        b.extend_from_slice(withdrawn);
        b.extend_from_slice(&u16::try_from(attrs.len()).unwrap().to_be_bytes());
        b.extend_from_slice(attrs);
        b.extend_from_slice(nlri);
        b
    }

    const ATTRS_A: &[u8] = &[0x40, 1, 1, 0];
    const ATTRS_B: &[u8] = &[0x40, 1, 1, 2];

    #[test]
    fn announce_replace_and_withdraw() {
        let mut rib = ObservedRib::default();
        // 10.0.0.0/8 and 192.0.2.0/24 with A.
        rib.apply(&update(&[], ATTRS_A, &[8, 10, 24, 192, 0, 2]))
            .unwrap();
        assert_eq!(rib.len(), 2);
        // 10.0.0.0/8 replaced with B: the later announcement wins.
        rib.apply(&update(&[], ATTRS_B, &[8, 10])).unwrap();
        assert_eq!(
            rib.lines(),
            vec![
                "10.0.0.0/8 40010102".to_string(),
                "192.0.2.0/24 40010100".to_string()
            ]
        );
        // Withdraw 192.0.2.0/24.
        rib.apply(&update(&[24, 192, 0, 2], &[], &[])).unwrap();
        assert_eq!(rib.prefixes().collect::<Vec<_>>(), vec!["10.0.0.0/8"]);
    }

    #[test]
    fn end_of_rib_changes_nothing() {
        let mut rib = ObservedRib::default();
        rib.apply(&update(&[], ATTRS_A, &[8, 10])).unwrap();
        rib.apply(&update(&[], &[], &[])).unwrap();
        assert_eq!(rib.len(), 1);
    }

    #[test]
    fn malformed_bodies_are_errors() {
        let mut rib = ObservedRib::default();
        assert!(rib.apply(&[0]).is_err(), "too short");
        assert!(
            rib.apply(&update(&[], ATTRS_A, &[33, 1, 2, 3, 4, 5]))
                .is_err(),
            "/33"
        );
        assert!(
            rib.apply(&update(&[], ATTRS_A, &[24, 10])).is_err(),
            "truncated NLRI"
        );
    }

    const NO_EXPORT: u32 = 0xFFFF_FF01;

    fn loc_rib() -> Vec<(&'static str, Vec<u32>)> {
        vec![
            ("10.0.0.0/8", vec![0xFDE9_0001]),
            ("192.0.2.0/24", vec![0xFDE9_0001, NO_EXPORT]),
        ]
    }

    fn expected() -> BTreeSet<String> {
        let rib = loc_rib();
        exportable_to_external(rib.iter().map(|(p, c)| (*p, c.as_slice())))
    }

    fn held(prefixes: &[&str]) -> BTreeSet<String> {
        prefixes.iter().map(|p| (*p).to_string()).collect()
    }

    /// RFC 1997: both routes are in the Loc-RIB, only the one without
    /// `NO_EXPORT` belongs at an external peer.
    #[test]
    fn no_export_route_is_not_expected_at_an_external_peer() {
        assert_eq!(expected(), held(&["10.0.0.0/8"]));
        for c in SUPPRESS_TO_EXTERNAL {
            let rib = [("192.0.2.0/24", vec![c])];
            assert!(exportable_to_external(rib.iter().map(|(p, c)| (*p, c.as_slice()))).is_empty());
        }
        assert!(ExportCheck::compare(&expected(), &held(&["10.0.0.0/8"])).is_ok());
    }

    /// Negative control: the suppressed route leaking to the peer is caught.
    #[test]
    fn a_leaked_suppressed_route_is_reported() {
        let check = ExportCheck::compare(&expected(), &held(&["10.0.0.0/8", "192.0.2.0/24"]));
        assert_eq!(check.unexpected, vec!["192.0.2.0/24".to_string()]);
        assert!(check.missing.is_empty());
        assert!(!check.is_ok());
    }

    #[test]
    fn a_missing_route_is_reported() {
        let check = ExportCheck::compare(&expected(), &held(&[]));
        assert_eq!(check.missing, vec!["10.0.0.0/8".to_string()]);
        assert!(!check.is_ok());
    }
}
