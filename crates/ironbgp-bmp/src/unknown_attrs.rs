//! Mandatory attributes a router did not know yet, in the pre-policy
//! Adj-RIB-Out.
//!
//! RFC 8671 §5.2: "Some attributes are set only during transmission of the BGP
//! message, i.e., post-policy. ... All mandatory attributes, such as next hop,
//! MUST be either zero or have an empty length if they are unknown at the
//! pre-policy phase completion. The BMP receiver will treat zero or empty
//! mandatory attributes as self-originated."
//!
//! To a BGP speaker an empty `ORIGIN`, `NEXT_HOP` or next hop in
//! `MP_REACH_NLRI` is malformed (RFC 7606 §§7.1, 7.3, 7.11), and that is how
//! the session codec judges it. So for this one view the empty attributes are
//! taken out of the UPDATE, and noted, before the codec reads it. Everything
//! else about the UPDATE is still the codec's to judge.

use ironbgp_types::{AsPath, NextHop};

const ORIGIN: u8 = 1;
const NEXT_HOP: u8 = 3;
const MP_REACH_NLRI: u8 = 14;

/// The Optional, Transitive and Partial flags (RFC 4271 §4.3).
const FLAG_KIND: u8 = 0xE0;
const WELL_KNOWN: u8 = 0x40;
const OPTIONAL_NON_TRANSITIVE: u8 = 0x80;
const EXTENDED_LENGTH: u8 = 0x10;

/// Marker, Length and Type (RFC 4271 §4.1).
const HEADER: usize = 19;
/// The message type of an UPDATE.
const UPDATE: u8 = 2;

/// The mandatory attributes that were sent with an empty length. An empty
/// `AS_PATH` is not among them: it is valid, and the codec reads it as such.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct UnknownAttributes {
    /// `ORIGIN`.
    pub(crate) origin: bool,
    /// `NEXT_HOP`, the next hop of the prefixes in the NLRI field.
    pub(crate) next_hop: bool,
    /// The next hop of the prefixes in `MP_REACH_NLRI`.
    pub(crate) mp_next_hop: bool,
}

impl UnknownAttributes {
    /// Whether a route with these attributes is one the receiver "will treat
    /// ... as self-originated": a mandatory attribute of it is empty, or its
    /// next hop is zero. `next_hop` is `None` for an empty one.
    ///
    /// An `ORIGIN` of zero does not count. It is a known value, IGP (RFC 4271
    /// §5.1.1), and counting it would make nearly every route self-originated.
    pub(crate) fn self_originated(self, as_path: &AsPath, next_hop: Option<NextHop>) -> bool {
        self.origin
            || as_path.is_empty()
            || match next_hop {
                None => true,
                Some(NextHop::V4(ip)) => ip.is_unspecified(),
                Some(NextHop::V6(ip) | NextHop::V6WithLinkLocal { global: ip, .. }) => {
                    ip.is_unspecified()
                }
            }
    }
}

/// Takes the empty mandatory attributes out of an UPDATE PDU: the PDU without
/// them, and which they were. An empty next hop in `MP_REACH_NLRI` becomes a
/// zero one of the family's length, as its attribute holds the prefixes too.
///
/// `None` if there are none, or if the PDU cannot be taken apart or put back
/// together (it would pass the 65 535 bytes a BGP message can have): it is
/// then judged as it was sent.
pub(crate) fn take_empty(pdu: &[u8]) -> Option<(Vec<u8>, UnknownAttributes)> {
    let (header, body) = pdu.split_at_checked(HEADER)?;
    let &[.., len0, len1, UPDATE] = header else {
        return None;
    };
    if usize::from(u16::from_be_bytes([len0, len1])) != pdu.len() {
        return None;
    }
    let (withdrawn, rest) = split_counted(body)?;
    let (mut attrs, nlri) = split_counted(rest)?;

    let mut unknown = UnknownAttributes::default();
    let mut kept = Vec::with_capacity(attrs.len());
    // RFC 7606 §3(g): of a repeated attribute only the first counts, so once
    // the first was empty the later ones go too.
    let mut seen_origin = false;
    let mut seen_next_hop = false;
    let mut seen_mp_reach = false;
    while !attrs.is_empty() {
        let (attr, rest) = split_attribute(attrs)?;
        attrs = rest;
        let kind = attr.flags & FLAG_KIND;
        let empty = kind == WELL_KNOWN && attr.value.is_empty();
        match attr.type_code {
            ORIGIN => {
                unknown.origin |= empty && !seen_origin;
                seen_origin = true;
                if unknown.origin {
                    continue;
                }
            }
            NEXT_HOP => {
                unknown.next_hop |= empty && !seen_next_hop;
                seen_next_hop = true;
                if unknown.next_hop {
                    continue;
                }
            }
            MP_REACH_NLRI => {
                let first = !std::mem::replace(&mut seen_mp_reach, true);
                if first
                    && kind == OPTIONAL_NON_TRANSITIVE
                    && let Some(value) = with_zero_next_hop(attr.value)
                {
                    unknown.mp_next_hop = true;
                    kept.extend([attr.flags | EXTENDED_LENGTH, MP_REACH_NLRI]);
                    kept.extend(u16::try_from(value.len()).ok()?.to_be_bytes());
                    kept.extend(value);
                    continue;
                }
            }
            _ => {}
        }
        kept.extend(attr.wire);
    }
    if unknown == UnknownAttributes::default() {
        return None;
    }

    let mut out = header.to_vec();
    out.extend(u16::try_from(withdrawn.len()).ok()?.to_be_bytes());
    out.extend(withdrawn);
    out.extend(u16::try_from(kept.len()).ok()?.to_be_bytes());
    out.extend(kept);
    out.extend(nlri);
    let len = u16::try_from(out.len()).ok()?;
    out[16..18].copy_from_slice(&len.to_be_bytes());
    Some((out, unknown))
}

/// The value of an `MP_REACH_NLRI` whose next hop is empty, with a zero one
/// instead (RFC 4760 §3: AFI, SAFI, next-hop length, next hop, a reserved
/// octet, NLRI). `None` for any other value, and for a family other than IPv4
/// and IPv6, whose next-hop length is not known here.
fn with_zero_next_hop(value: &[u8]) -> Option<Vec<u8>> {
    let (&[afi0, afi1, safi, 0], rest) = value.split_first_chunk::<4>()? else {
        return None;
    };
    let len: u8 = match u16::from_be_bytes([afi0, afi1]) {
        1 => 4,
        2 => 16,
        _ => return None,
    };
    let mut out = vec![afi0, afi1, safi, len];
    out.resize(4 + usize::from(len), 0);
    out.extend(rest);
    Some(out)
}

/// A two-octet length and that many octets, then the rest.
fn split_counted(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let (len, rest) = bytes.split_first_chunk::<2>()?;
    rest.split_at_checked(usize::from(u16::from_be_bytes(*len)))
}

struct Attribute<'a> {
    flags: u8,
    type_code: u8,
    value: &'a [u8],
    /// The whole attribute as sent.
    wire: &'a [u8],
}

/// The first path attribute (RFC 4271 §4.3), then the rest.
fn split_attribute(bytes: &[u8]) -> Option<(Attribute<'_>, &[u8])> {
    let (&[flags, type_code], after) = bytes.split_first_chunk::<2>()?;
    let (value, rest) = if flags & EXTENDED_LENGTH != 0 {
        split_counted(after)?
    } else {
        let (&len, after) = after.split_first()?;
        after.split_at_checked(usize::from(len))?
    };
    let attr = Attribute {
        flags,
        type_code,
        value,
        wire: &bytes[..bytes.len() - rest.len()],
    };
    Some((attr, rest))
}
