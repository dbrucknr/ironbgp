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
        let u = Update::parse(body)?;
        for p in u.withdrawn {
            self.routes.remove(&p);
        }
        for p in u.nlri {
            self.routes.insert(p, u.attrs.to_vec());
        }
        Ok(())
    }

    /// Whether the prefixes held are exactly `expected`.
    #[must_use]
    pub fn holds_exactly(&self, expected: &BTreeSet<(Ipv4Addr, u8)>) -> bool {
        self.routes.len() == expected.len() && self.routes.keys().eq(expected.iter())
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

/// The three variable fields of one UPDATE body (RFC 4271 §4.3), decoded.
struct Update<'a> {
    withdrawn: Vec<(Ipv4Addr, u8)>,
    attrs: &'a [u8],
    nlri: Vec<(Ipv4Addr, u8)>,
}

impl<'a> Update<'a> {
    fn parse(body: &'a [u8]) -> Result<Self, String> {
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
        Ok(Self {
            withdrawn: prefixes(withdrawn)?,
            attrs,
            nlri: prefixes(nlri)?,
        })
    }
}

/// One thing a peer was sent about one prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sent {
    /// Announced with the attributes whose [`fnv1a`] hash this is.
    Announce(u64),
    Withdraw,
}

/// Everything a peer was sent, normalised for comparison between two runs of
/// one workload: for each prefix, the ordered list of what it was sent
/// (announced with these exact path-attribute bytes, or withdrawn), each
/// tagged with the step of the workload during which it arrived; the steps at
/// which an End-of-RIB arrived; and the attribute sets, by hash.
///
/// What this leaves out, because it may differ between two correct runs:
/// how prefixes are packed into UPDATE messages (which share one, how many
/// messages there are), the order of prefixes within a message, and the
/// order between different prefixes. Everything about one prefix is kept,
/// including an announcement repeated with the same attributes, which a
/// correct daemon does not send (RFC 4271 §9.2), and a withdrawal of a prefix
/// the peer does not hold. Attribute bytes are compared exactly, so their
/// order within an UPDATE counts: the daemon encodes them in one fixed
/// order, and RFC 4271 §5 says they SHOULD be in ascending type order.
///
/// The step tags are only meaningful if each step ends when the peer has
/// received everything the daemon owes it for that step; the caller decides
/// that ([`holds_exactly`](Self::holds_exactly) is the usual check).
#[derive(Debug, Default)]
pub struct UpdateStream {
    steps: Vec<String>,
    sent: BTreeMap<(Ipv4Addr, u8), Vec<(u16, Sent)>>,
    attrs: BTreeMap<u64, Vec<u8>>,
    end_of_rib: Vec<u16>,
    updates: u64,
    held: ObservedRib,
}

impl UpdateStream {
    /// Starts a new step: UPDATEs applied from now on are tagged `name`.
    ///
    /// # Panics
    ///
    /// More than 65,535 steps.
    pub fn begin_step(&mut self, name: &str) {
        assert!(self.steps.len() < usize::from(u16::MAX), "too many steps");
        self.steps.push(name.to_string());
    }

    /// Applies one UPDATE body (everything after the 19-byte header),
    /// tagged with the current step: withdrawals first, then announcements,
    /// as the fields come.
    ///
    /// # Errors
    ///
    /// A body whose lengths do not add up, or no step begun.
    pub fn apply(&mut self, body: &[u8]) -> Result<(), String> {
        let step = u16::try_from(self.steps.len().checked_sub(1).ok_or("no step begun")?)
            .map_err(|_| "too many steps")?;
        let u = Update::parse(body)?;
        self.updates += 1;
        if u.withdrawn.is_empty() && u.nlri.is_empty() && u.attrs.is_empty() {
            // RFC 4724 §2: the IPv4 unicast End-of-RIB marker.
            self.end_of_rib.push(step);
            return Ok(());
        }
        for p in &u.withdrawn {
            self.sent
                .entry(*p)
                .or_default()
                .push((step, Sent::Withdraw));
        }
        if !u.nlri.is_empty() {
            let h = fnv1a(u.attrs);
            match self.attrs.get(&h) {
                Some(seen) if seen.as_slice() != u.attrs => {
                    return Err(format!("attribute hash collision on {h:016x}"));
                }
                Some(_) => {}
                None => {
                    self.attrs.insert(h, u.attrs.to_vec());
                }
            }
            for p in &u.nlri {
                self.sent
                    .entry(*p)
                    .or_default()
                    .push((step, Sent::Announce(h)));
            }
        }
        self.held.apply(body)
    }

    /// What the peer holds now, rebuilt from everything applied.
    #[must_use]
    pub fn held(&self) -> &ObservedRib {
        &self.held
    }

    /// Whether the peer holds exactly the prefixes `expected`.
    #[must_use]
    pub fn holds_exactly(&self, expected: &BTreeSet<(Ipv4Addr, u8)>) -> bool {
        self.held.holds_exactly(expected)
    }

    /// End-of-RIB markers received so far.
    #[must_use]
    pub fn end_of_rib_count(&self) -> usize {
        self.end_of_rib.len()
    }

    /// UPDATE messages applied so far (packing-dependent: not compared).
    #[must_use]
    pub fn updates(&self) -> u64 {
        self.updates
    }

    /// The normalised stream, one line each, in a fixed order: an
    /// `end-of-rib <step>` line per marker, then per prefix in address order
    /// `<prefix> <step>:A:<hash> <step>:W …`, in the order they arrived.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .end_of_rib
            .iter()
            .map(|s| format!("end-of-rib {}", self.steps[usize::from(*s)]))
            .collect();
        for ((addr, len), sent) in &self.sent {
            let mut line = format!("{addr}/{len}");
            for (step, what) in sent {
                let step = &self.steps[usize::from(*step)];
                match what {
                    Sent::Announce(h) => {
                        let _ = write!(line, " {step}:A:{h:016x}");
                    }
                    Sent::Withdraw => {
                        let _ = write!(line, " {step}:W");
                    }
                }
            }
            out.push(line);
        }
        out
    }

    /// Every attribute set announced, one line each in hash order:
    /// `attrs <hash> <hex bytes>`.
    #[must_use]
    pub fn attribute_lines(&self) -> Vec<String> {
        self.attrs
            .iter()
            .map(|(h, bytes)| {
                let mut line = format!("attrs {h:016x} ");
                for b in bytes {
                    let _ = write!(line, "{b:02x}");
                }
                line
            })
            .collect()
    }
}

/// 64-bit FNV-1a: a fixed function, so two processes name the same
/// attributes alike (`std`'s hasher is seeded per process).
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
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

    fn stream(steps: &[(&str, Vec<Vec<u8>>)]) -> UpdateStream {
        let mut s = UpdateStream::default();
        for (name, bodies) in steps {
            s.begin_step(name);
            for b in bodies {
                s.apply(b).unwrap();
            }
        }
        s
    }

    /// Packing and the order of prefixes, within a message and between
    /// messages, are normalised away.
    #[test]
    fn packing_and_prefix_order_do_not_count() {
        let packed = stream(&[(
            "1",
            vec![
                update(&[], ATTRS_A, &[8, 10, 24, 192, 0, 2]),
                update(&[], &[], &[]),
            ],
        )]);
        let split = stream(&[(
            "1",
            vec![
                update(&[], ATTRS_A, &[24, 192, 0, 2]),
                update(&[], ATTRS_A, &[8, 10]),
                update(&[], &[], &[]),
            ],
        )]);
        assert_eq!(packed.lines(), split.lines());
        assert_eq!(packed.attribute_lines(), split.attribute_lines());
        assert_ne!(packed.updates(), split.updates(), "counted, not compared");
        assert_eq!(packed.end_of_rib_count(), 1);
        assert_eq!(packed.lines()[0], "end-of-rib 1");
    }

    /// Negative controls: each thing that is compared, changed alone, changes
    /// the lines.
    #[test]
    fn what_one_prefix_was_sent_counts() {
        let base = stream(&[
            ("1", vec![update(&[], ATTRS_A, &[8, 10])]),
            ("2", vec![update(&[8, 10], &[], &[])]),
        ]);
        // Other attributes.
        let attrs = stream(&[
            ("1", vec![update(&[], ATTRS_B, &[8, 10])]),
            ("2", vec![update(&[8, 10], &[], &[])]),
        ]);
        assert_ne!(base.lines(), attrs.lines());
        assert_ne!(base.attribute_lines(), attrs.attribute_lines());
        // The same events in another step.
        let late = stream(&[
            ("1", vec![]),
            (
                "2",
                vec![update(&[], ATTRS_A, &[8, 10]), update(&[8, 10], &[], &[])],
            ),
        ]);
        assert_ne!(base.lines(), late.lines());
        // An announcement repeated.
        let repeated = stream(&[
            (
                "1",
                vec![
                    update(&[], ATTRS_A, &[8, 10]),
                    update(&[], ATTRS_A, &[8, 10]),
                ],
            ),
            ("2", vec![update(&[8, 10], &[], &[])]),
        ]);
        assert_ne!(base.lines(), repeated.lines());
        // The order of one prefix's events (withdraw, then announce).
        let reversed = stream(&[(
            "1",
            vec![update(&[8, 10], &[], &[]), update(&[], ATTRS_A, &[8, 10])],
        )]);
        let forward = stream(&[(
            "1",
            vec![update(&[], ATTRS_A, &[8, 10]), update(&[8, 10], &[], &[])],
        )]);
        assert_ne!(reversed.lines(), forward.lines());
        assert_eq!(
            base.lines()[0],
            "10.0.0.0/8 1:A:".to_string() + &format!("{:016x}", fnv1a(ATTRS_A)) + " 2:W"
        );
    }

    #[test]
    fn the_held_view_follows_the_stream() {
        let s = stream(&[(
            "1",
            vec![
                update(&[], ATTRS_A, &[8, 10, 24, 192, 0, 2]),
                update(&[24, 192, 0, 2], &[], &[]),
            ],
        )]);
        let want: BTreeSet<_> = [(Ipv4Addr::new(10, 0, 0, 0), 8)].into();
        assert!(s.holds_exactly(&want));
        assert!(!s.holds_exactly(&BTreeSet::new()));
        assert_eq!(s.held().len(), 1);
    }

    #[test]
    fn an_update_before_any_step_is_an_error() {
        let mut s = UpdateStream::default();
        assert!(s.apply(&update(&[], ATTRS_A, &[8, 10])).is_err());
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
