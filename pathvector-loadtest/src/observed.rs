//! What a peer has been told: the routes it currently holds from the daemon,
//! rebuilt from the UPDATEs it received.
//!
//! Each prefix maps to the exact path-attribute bytes of the UPDATE that last
//! announced it, so two daemons compared through this agree only if they
//! advertised byte-identical routes. IPv4 unicast only, as carried in the
//! UPDATE's own Withdrawn Routes and NLRI fields (RFC 4271 §4.3).

use std::{collections::BTreeMap, fmt::Write as _, net::Ipv4Addr};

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
}
