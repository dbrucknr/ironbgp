//! Which replayed routes a conforming receiver must keep out of its Loc-RIB.
//!
//! The replay sends real routes from a dump, and a real table always carries
//! a few the receiver may not use. Classifying them up front turns "N routes
//! were not accepted" into "N were expected, M were not", so a benchmark run
//! also checks the receiver's ingress rules against the RFCs.
//!
//! Each rule is derived from the RFC text cited on its [`ExpectedDrop`]
//! variant, not from any implementation. The replayer is an eBGP peer that is
//! not a confederation member and that negotiated four-octet AS numbers, so
//! the `AS_PATH` bytes it sends (taken verbatim from a `TABLE_DUMP_V2` dump,
//! where RFC 6396 §4.3.4 says "the `AS_PATH` attribute MUST be encoded as
//! 4-byte AS numbers") are four-octet paths on the wire too.
//!
//! The receiver is assumed to have no BLACKHOLE agreement with the replayer
//! (RFC 7999 §3.3), as in the MRT fixture.
//!
//! Not covered: the optional RFC 4271 §6.3 first-AS check (a MAY); the §6.3
//! (b) one-hop `NEXT_HOP` subnet rule, which turns on topology the dump does
//! not carry; and next-hop resolvability (RFC 4271 §9.1.2), which turns on the
//! receiver's routing table. The MRT fixture sets `fib_install = false`, under
//! which pathvectord excludes no route as self-recursive (DECISIONS.md
//! ADR-008).

use std::net::Ipv4Addr;

use crate::mrt::RibEntry;

// Attribute type codes (RFC 4271 §4.3).
const ATTR_ORIGIN: u8 = 1;
const ATTR_AS_PATH: u8 = 2;
const ATTR_NEXT_HOP: u8 = 3;
// COMMUNITIES (RFC 1997).
const ATTR_COMMUNITIES: u8 = 8;
// RFC 7999 §5: BLACKHOLE (= 0xFFFF029A), i.e. 65535:666.
const COMMUNITY_BLACKHOLE: u32 = 0xFFFF_029A;
// Path attribute flags (RFC 4271 §4.3): the Extended Length bit.
const FLAG_EXTENDED_LENGTH: u8 = 0x10;

// AS_PATH segment types: RFC 4271 §4.3 and RFC 5065 §3.
const SEG_AS_SET: u8 = 1;
const SEG_AS_SEQUENCE: u8 = 2;
const SEG_AS_CONFED_SEQUENCE: u8 = 3;
const SEG_AS_CONFED_SET: u8 = 4;

/// Why a conforming receiver keeps a route out of its Loc-RIB. A route with
/// several problems is reported under the first in declaration order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ExpectedDrop {
    /// A well-known mandatory attribute (ORIGIN, `AS_PATH`, `NEXT_HOP`) is
    /// absent. RFC 7606 §3(d): "treat-as-withdraw" MUST be used.
    MissingMandatory,
    /// An ORIGIN whose length is not 1 or whose value is undefined (RFC 7606
    /// §7.1), or an `AS_PATH` that cannot be parsed. RFC 7606 §7.2: an unrecognized
    /// segment type, a segment overrun, a single trailing octet, or a zero
    /// Path Segment Length makes it malformed, and the UPDATE "SHALL be
    /// handled using the approach of treat-as-withdraw". A `NEXT_HOP` whose
    /// length is not 4 is the same (RFC 7606 §7.3), as is a COMMUNITIES
    /// attribute whose length "is not a non-zero multiple of 4" (§7.8).
    MalformedAttribute,
    /// An `AS_CONFED_SEQUENCE` or `AS_CONFED_SET` segment from a peer outside
    /// the receiver's confederation. RFC 5065 §5 says the receiver "SHALL
    /// treat the message as having a malformed `AS_PATH`", which RFC 7606 §7.2
    /// handles as treat-as-withdraw.
    ConfedSegment,
    /// AS number 0 in `AS_PATH`. RFC 7607 §2: "MUST be considered as
    /// malformed" and handled per RFC 7606, i.e. §7.2 treat-as-withdraw.
    AsZero,
    /// An `AS_SET` segment. RFC 9774 §3: speakers "MUST use the
    /// treat-as-withdraw error handling behavior" for it.
    AsSet,
    /// The receiver's own AS in `AS_PATH`. RFC 4271 §9.1.2: "If the `AS_PATH`
    /// attribute of a BGP route contains an AS loop, the BGP route should be
    /// excluded from the Phase 2 decision function."
    AsLoop,
    /// `NEXT_HOP` that is not "a valid IP host address" (RFC 4271 §6.3):
    /// unspecified, loopback, multicast or limited broadcast. RFC 7606
    /// §7.3/§3 handle it as treat-as-withdraw.
    NextHopNotHost,
    /// The BLACKHOLE community on a session without a BLACKHOLE agreement.
    /// RFC 7999 §3.3: speakers "MUST only accept and honor BGP announcements
    /// carrying the BLACKHOLE community" when, among other conditions, "the
    /// receiving party agreed to honor the BLACKHOLE community on the
    /// particular BGP session".
    BlackholeNotAgreed,
}

impl ExpectedDrop {
    /// Short label for reports.
    #[must_use]
    pub fn describe(self) -> &'static str {
        match self {
            Self::MissingMandatory => "missing mandatory attribute (RFC 7606 §3(d))",
            Self::MalformedAttribute => {
                "malformed ORIGIN / AS_PATH / NEXT_HOP / COMMUNITIES (RFC 7606 §7.1–§7.3, §7.8)"
            }
            Self::ConfedSegment => "AS_CONFED_* segment from eBGP (RFC 5065 §5)",
            Self::AsZero => "AS 0 in AS_PATH (RFC 7607 §2)",
            Self::AsSet => "AS_SET in AS_PATH (RFC 9774 §3)",
            Self::AsLoop => "receiver's AS in AS_PATH (RFC 4271 §9.1.2)",
            Self::NextHopNotHost => "NEXT_HOP not a host address (RFC 4271 §6.3)",
            Self::BlackholeNotAgreed => "BLACKHOLE community, no agreement (RFC 7999 §3.3)",
        }
    }
}

/// Classify one dump entry as replayed to a receiver in AS `receiver_as`.
/// `None` means a conforming receiver may install it.
#[must_use]
pub fn classify(entry: &RibEntry, receiver_as: u32) -> Option<ExpectedDrop> {
    let Some(attrs) = split_attributes(&entry.attrs) else {
        return Some(ExpectedDrop::MalformedAttribute);
    };

    let find = |code: u8| attrs.iter().find(|(t, _)| *t == code).map(|(_, v)| *v);
    let (Some(origin), Some(as_path), Some(next_hop)) =
        (find(ATTR_ORIGIN), find(ATTR_AS_PATH), find(ATTR_NEXT_HOP))
    else {
        return Some(ExpectedDrop::MissingMandatory);
    };
    // RFC 7606 §7.1: malformed "if its length is not 1 or if it has an
    // undefined value" (RFC 4271 §4.3 defines IGP 0, EGP 1, INCOMPLETE 2).
    // `find` sees the first instance only (RFC 7606 §3(g)).
    if !matches!(origin, [0..=2]) {
        return Some(ExpectedDrop::MalformedAttribute);
    }

    let Some(segments) = parse_as_path(as_path) else {
        return Some(ExpectedDrop::MalformedAttribute);
    };
    let Ok(nh) = <[u8; 4]>::try_from(next_hop) else {
        return Some(ExpectedDrop::MalformedAttribute);
    };
    let communities = find(ATTR_COMMUNITIES);
    if communities.is_some_and(|c| c.is_empty() || c.len() % 4 != 0) {
        return Some(ExpectedDrop::MalformedAttribute);
    }

    if segments
        .iter()
        .any(|(t, _)| matches!(*t, SEG_AS_CONFED_SEQUENCE | SEG_AS_CONFED_SET))
    {
        return Some(ExpectedDrop::ConfedSegment);
    }
    if segments.iter().any(|(_, asns)| asns.contains(&0)) {
        return Some(ExpectedDrop::AsZero);
    }
    if segments.iter().any(|(t, _)| *t == SEG_AS_SET) {
        return Some(ExpectedDrop::AsSet);
    }
    if segments.iter().any(|(_, asns)| asns.contains(&receiver_as)) {
        return Some(ExpectedDrop::AsLoop);
    }
    let nh = Ipv4Addr::from(nh);
    if nh.is_unspecified() || nh.is_loopback() || nh.is_multicast() || nh.is_broadcast() {
        return Some(ExpectedDrop::NextHopNotHost);
    }
    if communities
        .unwrap_or_default()
        .as_chunks::<4>()
        .0
        .iter()
        .any(|c| u32::from_be_bytes(*c) == COMMUNITY_BLACKHOLE)
    {
        return Some(ExpectedDrop::BlackholeNotAgreed);
    }
    None
}

/// Split path attribute bytes into `(type code, value)` pairs (RFC 4271
/// §4.3). `None` if a length runs past the end. Where a type repeats, the
/// first wins, matching RFC 7606 §3(g) ("all the occurrences of the
/// attribute other than the first one SHALL be discarded").
fn split_attributes(mut b: &[u8]) -> Option<Vec<(u8, &[u8])>> {
    let mut out: Vec<(u8, &[u8])> = Vec::new();
    while !b.is_empty() {
        let flags = *b.first()?;
        let code = *b.get(1)?;
        let (len, hdr) = if flags & FLAG_EXTENDED_LENGTH != 0 {
            (usize::from(u16::from_be_bytes([*b.get(2)?, *b.get(3)?])), 4)
        } else {
            (usize::from(*b.get(2)?), 3)
        };
        let value = b.get(hdr..hdr + len)?;
        if !out.iter().any(|(t, _)| *t == code) {
            out.push((code, value));
        }
        b = &b[hdr + len..];
    }
    Some(out)
}

/// Parse a four-octet `AS_PATH` into `(segment type, ASNs)`. `None` when
/// RFC 7606 §7.2 calls it malformed.
fn parse_as_path(mut b: &[u8]) -> Option<Vec<(u8, Vec<u32>)>> {
    let mut out = Vec::new();
    while !b.is_empty() {
        // A single trailing octet is an underrun.
        let (&seg_type, &count) = (b.first()?, b.get(1)?);
        if !matches!(
            seg_type,
            SEG_AS_SET | SEG_AS_SEQUENCE | SEG_AS_CONFED_SEQUENCE | SEG_AS_CONFED_SET
        ) || count == 0
        {
            return None;
        }
        let end = 2 + usize::from(count) * 4;
        let asns = b
            .get(2..end)?
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_be_bytes(*c))
            .collect();
        out.push((seg_type, asns));
        b = &b[end..];
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECEIVER_AS: u32 = 65002;

    fn attr(code: u8, value: &[u8]) -> Vec<u8> {
        let mut a = vec![0x40, code, u8::try_from(value.len()).unwrap()];
        a.extend_from_slice(value);
        a
    }

    fn segment(seg_type: u8, asns: &[u32]) -> Vec<u8> {
        let mut s = vec![seg_type, u8::try_from(asns.len()).unwrap()];
        for a in asns {
            s.extend_from_slice(&a.to_be_bytes());
        }
        s
    }

    fn entry_with(as_path: &[u8], next_hop: &[u8]) -> RibEntry {
        let mut attrs = attr(ATTR_ORIGIN, &[0]);
        attrs.extend(attr(ATTR_AS_PATH, as_path));
        attrs.extend(attr(ATTR_NEXT_HOP, next_hop));
        RibEntry {
            prefix: Ipv4Addr::new(203, 0, 113, 0),
            prefix_len: 24,
            attrs,
        }
    }

    fn classify_path(as_path: &[u8]) -> Option<ExpectedDrop> {
        classify(&entry_with(as_path, &[192, 0, 2, 1]), RECEIVER_AS)
    }

    #[test]
    fn ordinary_route_is_installable() {
        assert_eq!(
            classify_path(&segment(SEG_AS_SEQUENCE, &[64500, 64501])),
            None
        );
    }

    #[test]
    fn empty_as_path_is_installable() {
        // An empty AS_PATH is well-formed (RFC 4271 §5.1.2: an originated
        // route to an internal peer has one); no rule above excludes it.
        assert_eq!(classify_path(&[]), None);
    }

    /// RFC 9774 §3: `AS_SET` → treat-as-withdraw, even after a valid sequence.
    #[test]
    fn as_set_is_dropped() {
        let mut p = segment(SEG_AS_SEQUENCE, &[64500]);
        p.extend(segment(SEG_AS_SET, &[64510, 64511]));
        assert_eq!(classify_path(&p), Some(ExpectedDrop::AsSet));
    }

    /// RFC 5065 §5: confederation segments from a non-member are a
    /// malformed `AS_PATH`.
    #[test]
    fn confed_segments_from_ebgp_are_dropped() {
        for t in [SEG_AS_CONFED_SEQUENCE, SEG_AS_CONFED_SET] {
            let mut p = segment(t, &[64600]);
            p.extend(segment(SEG_AS_SEQUENCE, &[64500]));
            assert_eq!(
                classify_path(&p),
                Some(ExpectedDrop::ConfedSegment),
                "type {t}"
            );
        }
    }

    /// RFC 7607 §2: AS 0 anywhere in `AS_PATH`.
    #[test]
    fn as_zero_is_dropped() {
        assert_eq!(
            classify_path(&segment(SEG_AS_SEQUENCE, &[64500, 0, 64501])),
            Some(ExpectedDrop::AsZero)
        );
    }

    /// RFC 4271 §9.1.2: the receiver's own AS is a loop.
    #[test]
    fn receiver_as_is_a_loop() {
        assert_eq!(
            classify_path(&segment(SEG_AS_SEQUENCE, &[64500, RECEIVER_AS, 64501])),
            Some(ExpectedDrop::AsLoop)
        );
    }

    /// RFC 7606 §7.2's malformed-segment cases.
    #[test]
    fn malformed_as_paths_are_dropped() {
        let zero_len = vec![SEG_AS_SEQUENCE, 0];
        let unknown_type = segment(9, &[64500]);
        let mut overrun = segment(SEG_AS_SEQUENCE, &[64500]);
        overrun[1] = 2; // claims two ASNs, carries one
        let mut underrun = segment(SEG_AS_SEQUENCE, &[64500]);
        underrun.push(SEG_AS_SEQUENCE); // one octet left over
        for (name, p) in [
            ("zero length", zero_len),
            ("unknown type", unknown_type),
            ("overrun", overrun),
            ("underrun", underrun),
        ] {
            assert_eq!(
                classify_path(&p),
                Some(ExpectedDrop::MalformedAttribute),
                "{name}"
            );
        }
    }

    /// RFC 7606 §7.3: `NEXT_HOP` length other than 4.
    #[test]
    fn next_hop_wrong_length_is_malformed() {
        let e = entry_with(&segment(SEG_AS_SEQUENCE, &[64500]), &[192, 0, 2]);
        assert_eq!(
            classify(&e, RECEIVER_AS),
            Some(ExpectedDrop::MalformedAttribute)
        );
    }

    /// RFC 4271 §6.3: `NEXT_HOP` must be "a valid IP host address".
    #[test]
    fn next_hop_not_a_host_is_dropped() {
        for nh in [
            [0, 0, 0, 0],
            [127, 0, 0, 1],
            [224, 0, 0, 5],
            [255, 255, 255, 255],
        ] {
            let e = entry_with(&segment(SEG_AS_SEQUENCE, &[64500]), &nh);
            assert_eq!(
                classify(&e, RECEIVER_AS),
                Some(ExpectedDrop::NextHopNotHost),
                "{nh:?}"
            );
        }
    }

    /// RFC 7606 §3(d): missing `NEXT_HOP` (no `MP_REACH_NLRI` here, so the
    /// RFC 4760 reclassification does not apply).
    #[test]
    fn missing_next_hop_is_dropped() {
        let mut attrs = attr(ATTR_ORIGIN, &[0]);
        attrs.extend(attr(ATTR_AS_PATH, &segment(SEG_AS_SEQUENCE, &[64500])));
        let e = RibEntry {
            prefix: Ipv4Addr::new(203, 0, 113, 0),
            prefix_len: 24,
            attrs,
        };
        assert_eq!(
            classify(&e, RECEIVER_AS),
            Some(ExpectedDrop::MissingMandatory)
        );
    }

    fn entry_with_communities(communities: &[u8]) -> RibEntry {
        let mut e = entry_with(&segment(SEG_AS_SEQUENCE, &[64500]), &[192, 0, 2, 1]);
        e.attrs.extend(attr(ATTR_COMMUNITIES, communities));
        e
    }

    /// RFC 7999 §3.3: without an agreement on the session, a route carrying
    /// BLACKHOLE (65535:666, §5) is not accepted — wherever it sits in the
    /// list.
    #[test]
    fn blackhole_without_agreement_is_dropped() {
        let mut c = 0xFDE8_0001_u32.to_be_bytes().to_vec(); // 65000:1
        c.extend(0xFFFF_029A_u32.to_be_bytes());
        assert_eq!(
            classify(&entry_with_communities(&c), RECEIVER_AS),
            Some(ExpectedDrop::BlackholeNotAgreed)
        );
    }

    #[test]
    fn other_communities_are_installable() {
        let c = 0xFFFF_FF01_u32.to_be_bytes(); // NO_EXPORT (RFC 1997)
        assert_eq!(classify(&entry_with_communities(&c), RECEIVER_AS), None);
    }

    /// RFC 7606 §7.8: COMMUNITIES whose length "is not a non-zero multiple
    /// of 4" is malformed — treat-as-withdraw.
    #[test]
    fn malformed_communities_are_dropped() {
        for c in [&[][..], &[0xFF, 0xFF, 0x02]] {
            assert_eq!(
                classify(&entry_with_communities(c), RECEIVER_AS),
                Some(ExpectedDrop::MalformedAttribute),
                "{c:?}"
            );
        }
    }

    fn entry_with_origin(origins: &[&[u8]]) -> RibEntry {
        let mut attrs = Vec::new();
        for o in origins {
            attrs.extend(attr(ATTR_ORIGIN, o));
        }
        attrs.extend(attr(ATTR_AS_PATH, &segment(SEG_AS_SEQUENCE, &[64500])));
        attrs.extend(attr(ATTR_NEXT_HOP, &[192, 0, 2, 1]));
        RibEntry {
            prefix: Ipv4Addr::new(203, 0, 113, 0),
            prefix_len: 24,
            attrs,
        }
    }

    /// RFC 7606 §7.1: ORIGIN "is considered malformed if its length is not 1
    /// or if it has an undefined value", and the UPDATE is treat-as-withdraw.
    #[test]
    fn malformed_origin_is_dropped() {
        for (name, origin) in [
            ("value 3", &[3u8][..]),
            ("value 255", &[255]),
            ("length 0", &[]),
            ("length 2", &[0, 0]),
        ] {
            assert_eq!(
                classify(&entry_with_origin(&[origin]), RECEIVER_AS),
                Some(ExpectedDrop::MalformedAttribute),
                "{name}"
            );
        }
        for value in 0..=2u8 {
            assert_eq!(
                classify(&entry_with_origin(&[&[value]]), RECEIVER_AS),
                None,
                "{value}"
            );
        }
    }

    /// RFC 7606 §3(g): of repeated attributes, "all the occurrences of the
    /// attribute other than the first one SHALL be discarded" — so the
    /// first ORIGIN alone decides.
    #[test]
    fn first_of_repeated_origins_decides() {
        assert_eq!(
            classify(&entry_with_origin(&[&[0], &[3]]), RECEIVER_AS),
            None
        );
        assert_eq!(
            classify(&entry_with_origin(&[&[3], &[0]]), RECEIVER_AS),
            Some(ExpectedDrop::MalformedAttribute)
        );
    }

    #[test]
    fn extended_length_attribute_is_read() {
        let path = segment(SEG_AS_SEQUENCE, &[64500, 64501]);
        let mut attrs = attr(ATTR_ORIGIN, &[0]);
        attrs.extend([0x50, ATTR_AS_PATH]);
        attrs.extend(u16::try_from(path.len()).unwrap().to_be_bytes());
        attrs.extend(&path);
        attrs.extend(attr(ATTR_NEXT_HOP, &[192, 0, 2, 1]));
        let e = RibEntry {
            prefix: Ipv4Addr::new(203, 0, 113, 0),
            prefix_len: 24,
            attrs,
        };
        assert_eq!(classify(&e, RECEIVER_AS), None);
    }

    #[test]
    fn truncated_attribute_block_is_malformed() {
        let mut e = entry_with(&segment(SEG_AS_SEQUENCE, &[64500]), &[192, 0, 2, 1]);
        e.attrs.pop();
        assert_eq!(
            classify(&e, RECEIVER_AS),
            Some(ExpectedDrop::MalformedAttribute)
        );
    }
}
