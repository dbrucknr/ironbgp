//! Decoding of `MP_REACH_NLRI` and `MP_UNREACH_NLRI` (RFC 4760 §3, §4), and
//! what may be done about one that is incorrect.
//!
//! These two attributes carry routes, so an incorrect one cannot be handled
//! like other attributes. RFC 7606 §3(j): treat-as-withdraw needs them
//! "successfully parsed [...] If this is not possible, the procedures of
//! [RFC4271] and/or [RFC4760] continue to apply, meaning that the "session
//! reset" approach (or the "AFI/SAFI disable" approach) MUST be followed."
//! This speaker takes the session reset.
//!
//! "Incorrect" is RFC 7606 §5.3 (length under 3 or 5, an NLRI length that does
//! not fit the AFI/SAFI, a last NLRI that overruns the attribute, flags that
//! conflict with RFC 4760) and §7.11 (an unexpected next-hop length). The
//! flags are judged by the caller, which reads them.

use std::net::{Ipv4Addr, Ipv6Addr};

use pathvector_types::{Afi, AfiSafi, NextHop, Safi};

use super::Cursor;
use super::update::{MpReachNlri, MpUnreachNlri, Prefix, decode_nlri_list_v4, decode_nlri_list_v6};

/// Why a multiprotocol attribute could not be decoded, named after what that
/// permits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MpAttrError {
    /// The attribute is incorrect and its routes cannot be known: RFC 7606
    /// §3(j) rules out treat-as-withdraw and attribute discard.
    Unparsed(&'static str),
    /// The next hop or NLRI of a family whose encoding is not implemented did
    /// not fit the plain encodings. No route of such a family is ever
    /// installed, so this is not evidence that the peer is wrong and there is
    /// nothing a session reset would protect (RFC 4760 §7 asks that the
    /// family's routes be deleted and ignored).
    UnimplementedFamily(&'static str),
}

impl MpAttrError {
    pub(super) const fn detail(self) -> &'static str {
        match self {
            Self::Unparsed(detail) | Self::UnimplementedFamily(detail) => detail,
        }
    }
}

/// The families whose next hop and NLRI encodings are implemented: RFC 4760 §5
/// gives SAFI 1 and 2 one NLRI encoding, and RFC 2545 §3 and RFC 4271 give the
/// next hops of the two address families. For these, a value that does not fit
/// is the peer's error.
fn is_implemented(family: AfiSafi) -> bool {
    matches!(family.afi, Afi::IPV4 | Afi::IPV6)
        && matches!(family.safi, Safi::UNICAST | Safi::MULTICAST)
}

/// The error for a family-dependent defect.
fn defect(family: AfiSafi, detail: &'static str) -> MpAttrError {
    if is_implemented(family) {
        MpAttrError::Unparsed(detail)
    } else {
        MpAttrError::UnimplementedFamily(detail)
    }
}

/// Decodes the value of an `MP_REACH_NLRI` attribute.
///
/// The framing up to the Reserved octet is the same for every family, so a
/// value that breaks it is [`MpAttrError::Unparsed`] whatever it names. That
/// includes RFC 7606 §5.3's "the length of the `MP_REACH_NLRI` attribute is less
/// than 5": AFI, SAFI, next-hop length and Reserved are those five octets.
pub(super) fn decode_reach(value: &[u8]) -> Result<MpReachNlri, MpAttrError> {
    let mut cur = Cursor::new(value);
    let family = decode_family(&mut cur)?;
    let next_hop_bytes = cur
        .read_u8()
        .and_then(|len| cur.read_bytes(usize::from(len)))
        .map_err(|_| MpAttrError::Unparsed("MP_REACH_NLRI next hop overruns the attribute"))?;
    // Reserved: "SHOULD be ignored upon receipt" (RFC 4760 §3).
    cur.read_u8()
        .map_err(|_| MpAttrError::Unparsed("MP_REACH_NLRI has no Reserved octet"))?;
    // RFC 7606 §7.11: the next hop precedes the NLRI, so with an unexpected
    // length the NLRI cannot be reliably located.
    let next_hop = decode_next_hop(family.afi, next_hop_bytes)
        .ok_or_else(|| defect(family, "unexpected next-hop length for AFI"))?;
    let prefixes = decode_prefixes(family, &mut cur)?;
    Ok(MpReachNlri {
        afi_safi: family,
        next_hop,
        prefixes,
    })
}

/// Decodes the value of an `MP_UNREACH_NLRI` attribute.
pub(super) fn decode_unreach(value: &[u8]) -> Result<MpUnreachNlri, MpAttrError> {
    // RFC 7606 §5.3: "The length of the MP_UNREACH_NLRI attribute is less
    // than 3", which `decode_family` finds.
    let mut cur = Cursor::new(value);
    let family = decode_family(&mut cur)?;
    let prefixes = decode_prefixes(family, &mut cur)?;
    Ok(MpUnreachNlri {
        afi_safi: family,
        prefixes,
    })
}

fn decode_family(cur: &mut Cursor<'_>) -> Result<AfiSafi, MpAttrError> {
    let short = |_| MpAttrError::Unparsed("multiprotocol attribute too short for AFI and SAFI");
    let afi = Afi::new(cur.read_u16().map_err(short)?);
    let safi = Safi::new(cur.read_u8().map_err(short)?);
    Ok(AfiSafi::new(afi, safi))
}

/// The next hop of `MP_REACH_NLRI`, by AFI and length; `None` for a length the
/// AFI does not allow. RFC 8950 (an IPv6 next hop for IPv4 NLRI) is not
/// advertised, so it is not expected.
fn decode_next_hop(afi: Afi, bytes: &[u8]) -> Option<NextHop> {
    match (afi, bytes.len()) {
        (Afi::IPV4, 4) => Some(NextHop::V4(Ipv4Addr::from(
            <[u8; 4]>::try_from(bytes).ok()?,
        ))),
        (Afi::IPV6, 16) => Some(NextHop::V6(Ipv6Addr::from(
            <[u8; 16]>::try_from(bytes).ok()?,
        ))),
        // RFC 2545 §3: a global address followed by a link-local one.
        (Afi::IPV6, 32) => Some(NextHop::V6WithLinkLocal {
            global: Ipv6Addr::from(<[u8; 16]>::try_from(&bytes[..16]).ok()?),
            link_local: Ipv6Addr::from(<[u8; 16]>::try_from(&bytes[16..]).ok()?),
        }),
        _ => None,
    }
}

/// The NLRI list of either attribute, read by AFI. An unknown AFI has no
/// encoding here: its bytes are consumed and no prefix is reported.
fn decode_prefixes(family: AfiSafi, cur: &mut Cursor<'_>) -> Result<Vec<Prefix>, MpAttrError> {
    // RFC 7606 §5.3: a length longer than the family allows, or a last NLRI
    // that overruns the attribute.
    let bad = |_| defect(family, "malformed NLRI in multiprotocol attribute");
    match family.afi {
        Afi::IPV4 => Ok(decode_nlri_list_v4(cur)
            .map_err(bad)?
            .into_iter()
            .map(Prefix::V4)
            .collect()),
        Afi::IPV6 => Ok(decode_nlri_list_v6(cur)
            .map_err(bad)?
            .into_iter()
            .map(Prefix::V6)
            .collect()),
        _ => {
            cur.read_remaining();
            Ok(vec![])
        }
    }
}
