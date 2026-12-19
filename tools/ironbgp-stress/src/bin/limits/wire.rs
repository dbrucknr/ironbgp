//! The few BGP messages the receiver needs, read and written from the RFCs.
//!
//! This shares no code with ironbgp's codec, on purpose: a receiver that used
//! it would read back an encoding mistake as what was meant. It is strict. A
//! message it can't read ends the session and fails the run, so a
//! disagreement between the two is seen, whichever of them is wrong.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::workload::Afi;

/// A prefix: address, with the bits past its length zero, and length.
pub type Prefix = (IpAddr, u8);

/// RFC 4271 §4.1: marker (16), length (2), type (1).
pub const HEADER: usize = 19;
/// RFC 4271 §4.1. The receiver does not offer Extended Messages (RFC 8654).
const MAX_MESSAGE: usize = 4096;

/// RFC 4271 §4.1 message types.
pub const OPEN: u8 = 1;
pub const UPDATE: u8 = 2;
pub const NOTIFICATION: u8 = 3;
pub const KEEPALIVE: u8 = 4;

/// Path attribute type codes (RFC 4271 §5.1, RFC 1997, RFC 4760).
const ORIGIN: u8 = 1;
const AS_PATH: u8 = 2;
const NEXT_HOP: u8 = 3;
const COMMUNITIES: u8 = 8;
const MP_REACH: u8 = 14;
const MP_UNREACH: u8 = 15;

/// Attribute flags (RFC 4271 §4.3).
const OPTIONAL: u8 = 0x80;
const TRANSITIVE: u8 = 0x40;
const EXTENDED_LENGTH: u8 = 0x10;

/// One path attribute: its flags without Extended Length (which only says how
/// the length was written), its type, and its value. For `MP_REACH_NLRI` the
/// value is the next hop alone.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Attribute {
    pub flags: u8,
    pub code: u8,
    pub value: Vec<u8>,
}

/// The attributes of an UPDATE, by type code.
pub type Attributes = Vec<Attribute>;

/// What one UPDATE says about the receiver's family.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Update {
    pub withdrawn: Vec<Prefix>,
    pub announced: Vec<Prefix>,
    pub attributes: Attributes,
    /// RFC 4724 §2: an UPDATE with nothing in it, or (other than IPv4 unicast)
    /// one with only an empty `MP_UNREACH_NLRI`.
    pub end_of_rib: bool,
}

/// The type and total length of the message at the start of `buf`, or `None`
/// until its header is there. The length must suit the type (RFC 4271 §6.1).
pub fn header(buf: &[u8]) -> Result<Option<(u8, usize)>, String> {
    let Some(h) = buf.get(..HEADER) else {
        return Ok(None);
    };
    if h[..16] != [0xff; 16] {
        return Err("message without the all-ones marker".into());
    }
    let len = usize::from(u16::from_be_bytes([h[16], h[17]]));
    if !(HEADER..=MAX_MESSAGE).contains(&len) {
        return Err(format!("message of length {len}"));
    }
    let fits = match h[18] {
        OPEN => len >= 29,
        UPDATE => len >= 23,
        NOTIFICATION => len >= 21,
        KEEPALIVE => len == HEADER,
        other => return Err(format!("message of type {other}")),
    };
    if !fits {
        return Err(format!("message of type {} and length {len}", h[18]));
    }
    Ok(Some((h[18], len)))
}

pub fn message(kind: u8, body: &[u8]) -> Vec<u8> {
    let len = u16::try_from(HEADER + body.len()).expect("short message");
    let mut m = vec![0xff; 16];
    m.extend(len.to_be_bytes());
    m.push(kind);
    m.extend(body);
    m
}

fn afi_code(afi: Afi) -> u16 {
    match afi {
        Afi::Ipv4 => 1,
        Afi::Ipv6 => 2,
    }
}

/// An OPEN (RFC 4271 §4.2) that offers `afi` unicast (RFC 4760 §8) and
/// four-octet AS numbers (RFC 6793 §3).
pub fn open(asn: u32, hold_secs: u16, id: Ipv4Addr, afi: Afi) -> Vec<u8> {
    const AS_TRANS: u16 = 23_456;
    let mut caps = vec![1, 4];
    caps.extend(afi_code(afi).to_be_bytes());
    caps.extend([0, 1]);
    caps.extend([65, 4]);
    caps.extend(asn.to_be_bytes());
    let caps_len = u8::try_from(caps.len()).expect("two capabilities");
    let mut b = vec![4];
    b.extend(u16::try_from(asn).unwrap_or(AS_TRANS).to_be_bytes());
    b.extend(hold_secs.to_be_bytes());
    b.extend(id.octets());
    // One optional parameter, of type 2: capabilities (RFC 5492 §4).
    b.extend([caps_len + 2, 2, caps_len]);
    b.extend(caps);
    message(OPEN, &b)
}

/// The Hold Time in an OPEN's body.
pub fn open_hold_time(body: &[u8]) -> Result<u16, String> {
    let b: &[u8; 10] = body.first_chunk().ok_or("OPEN cut short")?;
    if b[0] != 4 {
        return Err(format!("OPEN of BGP version {}", b[0]));
    }
    Ok(u16::from_be_bytes([b[3], b[4]]))
}

/// Takes `n` octets off the front of `b`.
fn take<'a>(b: &mut &'a [u8], n: usize, what: &str) -> Result<&'a [u8], String> {
    let (head, rest) = b
        .split_at_checked(n)
        .ok_or_else(|| format!("{what} cut short"))?;
    *b = rest;
    Ok(head)
}

fn take_u16(b: &mut &[u8], what: &str) -> Result<u16, String> {
    let v = take(b, 2, what)?;
    Ok(u16::from_be_bytes([v[0], v[1]]))
}

/// The address whose first octets are `bytes`, with every bit past `len` zero.
fn address(afi: Afi, bytes: &[u8], len: u8) -> IpAddr {
    let mut full = [0_u8; 16];
    full[..bytes.len()].copy_from_slice(bytes);
    let mask = u128::MAX.checked_shl(128 - u32::from(len)).unwrap_or(0);
    let bits = u128::from_be_bytes(full) & mask;
    match afi {
        Afi::Ipv4 => IpAddr::V4(Ipv4Addr::from(
            u32::try_from(bits >> 96).expect("32 bits are left"),
        )),
        Afi::Ipv6 => IpAddr::V6(Ipv6Addr::from(bits)),
    }
}

/// Prefixes written as a length in bits and the octets that hold them
/// (RFC 4271 §4.3, RFC 4760 §5). "The value of trailing bits is irrelevant."
fn prefixes(mut b: &[u8], afi: Afi, out: &mut Vec<Prefix>) -> Result<(), String> {
    let max = match afi {
        Afi::Ipv4 => 32,
        Afi::Ipv6 => 128,
    };
    while !b.is_empty() {
        let len = take(&mut b, 1, "prefix")?[0];
        if len > max {
            return Err(format!("prefix of length {len}"));
        }
        let octets = take(&mut b, usize::from(len.div_ceil(8)), "prefix")?;
        out.push((address(afi, octets, len), len));
    }
    Ok(())
}

/// The family and SAFI at the start of an `MP_REACH_NLRI` or
/// `MP_UNREACH_NLRI`: anything but the offered family is an error, since the
/// other side may only send what both offered (RFC 4760 §8).
fn expect_family(v: &mut &[u8], afi: Afi) -> Result<(), String> {
    let code = take_u16(v, "address family")?;
    let safi = take(v, 1, "SAFI")?[0];
    if (code, safi) == (afi_code(afi), 1) {
        Ok(())
    } else {
        Err(format!("family {code}/{safi} was not offered"))
    }
}

/// Reads an UPDATE's body (RFC 4271 §4.3).
pub fn update(body: &[u8], afi: Afi) -> Result<Update, String> {
    let mut u = Update::default();
    let mut b = body;
    let n = take_u16(&mut b, "withdrawn routes length")?;
    let withdrawn = take(&mut b, usize::from(n), "withdrawn routes")?;
    let n = take_u16(&mut b, "attributes length")?;
    let mut attrs = take(&mut b, usize::from(n), "attributes")?;
    let nlri = b;
    if afi != Afi::Ipv4 && !(withdrawn.is_empty() && nlri.is_empty()) {
        return Err("IPv4 routes on a session that did not offer IPv4".into());
    }
    prefixes(withdrawn, Afi::Ipv4, &mut u.withdrawn)?;
    prefixes(nlri, Afi::Ipv4, &mut u.announced)?;
    let mut unreach = false;
    while !attrs.is_empty() {
        let head = take(&mut attrs, 2, "attribute")?;
        let (flags, code) = (head[0], head[1]);
        let len = if flags & EXTENDED_LENGTH == 0 {
            usize::from(take(&mut attrs, 1, "attribute length")?[0])
        } else {
            usize::from(take_u16(&mut attrs, "attribute length")?)
        };
        let mut value = take(&mut attrs, len, "attribute value")?;
        match code {
            MP_UNREACH => {
                expect_family(&mut value, afi)?;
                prefixes(value, afi, &mut u.withdrawn)?;
                if std::mem::replace(&mut unreach, true) {
                    return Err("MP_UNREACH_NLRI twice in one UPDATE".into());
                }
                continue;
            }
            MP_REACH => {
                expect_family(&mut value, afi)?;
                let n = take(&mut value, 1, "next hop length")?[0];
                let hop = take(&mut value, usize::from(n), "next hop")?;
                take(&mut value, 1, "reserved octet")?;
                prefixes(value, afi, &mut u.announced)?;
                value = hop;
            }
            _ => {}
        }
        if u.attributes.iter().any(|a| a.code == code) {
            return Err(format!("attribute {code} twice in one UPDATE"));
        }
        u.attributes.push(Attribute {
            flags: flags & !EXTENDED_LENGTH,
            code,
            value: value.to_vec(),
        });
    }
    u.attributes.sort_by_key(|a| a.code);
    let empty = u.withdrawn.is_empty() && u.announced.is_empty() && u.attributes.is_empty();
    u.end_of_rib = empty && (unreach || body.len() == 4);
    Ok(u)
}

/// The attributes a route must arrive with, from what the client asked for
/// and what the RFCs have an eBGP speaker send:
///
/// - ORIGIN IGP, as asked;
/// - `AS_PATH`: one `AS_SEQUENCE` holding the sender's AS (RFC 4271 §5.1.2),
///   in four octets (RFC 6793 §4.1);
/// - the next hop: the sender's own address, as asked (`NEXT_HOP`, or inside
///   `MP_REACH_NLRI` for IPv6);
/// - the one community, as asked (RFC 1997);
/// - and nothing else: no `LOCAL_PREF` toward eBGP (RFC 4271 §5.1.5).
pub fn expected(asn: u32, next_hop: IpAddr, community: u32) -> Attributes {
    let mut path = vec![2, 1];
    path.extend(asn.to_be_bytes());
    let of = |flags, code, value| Attribute { flags, code, value };
    let mut out = vec![
        of(TRANSITIVE, ORIGIN, vec![0]),
        of(TRANSITIVE, AS_PATH, path),
    ];
    let communities = of(
        OPTIONAL | TRANSITIVE,
        COMMUNITIES,
        community.to_be_bytes().to_vec(),
    );
    match next_hop {
        IpAddr::V4(a) => {
            out.push(of(TRANSITIVE, NEXT_HOP, a.octets().to_vec()));
            out.push(communities);
        }
        IpAddr::V6(a) => {
            out.push(communities);
            out.push(of(OPTIONAL, MP_REACH, a.octets().to_vec()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(a: [u8; 4], len: u8) -> Prefix {
        (IpAddr::from(a), len)
    }

    // Every octet below is laid out by hand from the RFC's message formats.

    /// RFC 4271 §4.3: withdrawn 198.51.100.0/24; ORIGIN IGP, `AS_PATH` (65002),
    /// `NEXT_HOP` 192.0.2.1, COMMUNITIES 65002:666; NLRI 203.0.113.7/32 and
    /// 203.0.113.128/25.
    #[rustfmt::skip]
    const V4_UPDATE: &[u8] = &[
        0, 4,  24, 198, 51, 100,
        0, 27,
        0x40, 1, 1,  0,
        0x40, 2, 6,  2, 1, 0, 0, 0xfd, 0xea,
        0x40, 3, 4,  192, 0, 2, 1,
        0xc0, 8, 4,  0xfd, 0xea, 0x02, 0x9a,
        32, 203, 0, 113, 7,
        25, 203, 0, 113, 128,
    ];

    #[test]
    fn an_ipv4_update_reads_as_the_rfc_lays_it_out() {
        let u = update(V4_UPDATE, Afi::Ipv4).unwrap();
        assert_eq!(u.withdrawn, [v4([198, 51, 100, 0], 24)]);
        assert_eq!(
            u.announced,
            [v4([203, 0, 113, 7], 32), v4([203, 0, 113, 128], 25)]
        );
        let hop = IpAddr::from([192, 0, 2, 1]);
        assert_eq!(u.attributes, expected(65_002, hop, 0xfdea_029a));
        assert!(!u.end_of_rib);
    }

    /// RFC 4760 §3 and §4: next hop `2001:db8::1`, NLRI `2001:db8:1::/48`,
    /// and `2001:db8::5/128` withdrawn, with an extended-length `MP_REACH_NLRI`.
    #[test]
    fn an_ipv6_update_reads_as_the_rfc_lays_it_out() {
        let hop: Ipv6Addr = "2001:db8::1".parse().unwrap();
        let gone: Ipv6Addr = "2001:db8::5".parse().unwrap();
        let mut reach = vec![0, 2, 1, 16];
        reach.extend(hop.octets());
        reach.extend([0, 48, 0x20, 1, 0x0d, 0xb8, 0, 1]);
        let mut unreach = vec![0x80, 15, 20, 0, 2, 1, 128];
        unreach.extend(gone.octets());
        let mut attrs = vec![0x90, 14, 0, 28];
        attrs.extend(reach);
        attrs.extend(unreach);
        attrs.extend([0x40, 1, 1, 0, 0x40, 2, 6, 2, 1, 0, 0, 0xfd, 0xea]);
        attrs.extend([0xc0, 8, 4, 0xfd, 0xea, 2, 0x9a]);
        let mut body = vec![0, 0];
        body.extend(u16::try_from(attrs.len()).unwrap().to_be_bytes());
        body.extend(attrs);
        let u = update(&body, Afi::Ipv6).unwrap();
        assert_eq!(u.withdrawn, [(IpAddr::from(gone), 128)]);
        assert_eq!(u.announced, [("2001:db8:1::".parse().unwrap(), 48)]);
        assert_eq!(u.attributes, expected(65_002, hop.into(), 0xfdea_029a));
    }

    #[test]
    fn end_of_rib_is_the_empty_update_of_rfc_4724() {
        assert!(update(&[0, 0, 0, 0], Afi::Ipv4).unwrap().end_of_rib);
        let v6 = [0, 0, 0, 6, 0x80, 15, 3, 0, 2, 1];
        assert!(update(&v6, Afi::Ipv6).unwrap().end_of_rib);
        // A withdrawal is not one.
        let one = [0, 2, 8, 10, 0, 0];
        assert!(!update(&one, Afi::Ipv4).unwrap().end_of_rib);
    }

    #[test]
    fn bits_past_the_prefix_length_do_not_matter() {
        let mut out = Vec::new();
        prefixes(&[25, 203, 0, 113, 0xff], Afi::Ipv4, &mut out).unwrap();
        prefixes(&[0], Afi::Ipv4, &mut out).unwrap();
        assert_eq!(out, [v4([203, 0, 113, 128], 25), v4([0, 0, 0, 0], 0)]);
    }

    #[test]
    fn what_the_rfcs_do_not_allow_is_refused() {
        let cut = &V4_UPDATE[..V4_UPDATE.len() - 1];
        assert!(update(cut, Afi::Ipv4).is_err(), "a prefix cut short");
        assert!(update(&[0, 2, 33, 1, 0, 0], Afi::Ipv4).is_err(), "a /33");
        assert!(update(V4_UPDATE, Afi::Ipv6).is_err(), "IPv4 not offered");
        let twice = [0, 0, 0, 8, 0x40, 1, 1, 0, 0x40, 1, 1, 0];
        assert!(update(&twice, Afi::Ipv4).is_err(), "ORIGIN twice");
        let mut m = message(KEEPALIVE, &[]);
        assert_eq!(header(&m), Ok(Some((KEEPALIVE, 19))));
        assert_eq!(header(&m[..18]), Ok(None));
        m[0] = 0;
        assert!(header(&m).is_err(), "a broken marker");
        let mut long = message(UPDATE, &[0; 4]);
        long[16..18].copy_from_slice(&4097_u16.to_be_bytes());
        assert!(header(&long).is_err(), "4,097 octets");
        // RFC 4271 §4.2 to §4.5: at least 29, 23 and 21 octets, and 19 exactly.
        for (kind, body, fits) in [
            (OPEN, 9, false),
            (OPEN, 10, true),
            (UPDATE, 3, false),
            (UPDATE, 4, true),
            (NOTIFICATION, 1, false),
            (NOTIFICATION, 2, true),
            (KEEPALIVE, 0, true),
            (KEEPALIVE, 1, false),
            (5, 4, false),
        ] {
            let m = message(kind, &vec![0; body]);
            assert_eq!(header(&m).is_ok(), fits, "type {kind}, body of {body}");
        }
    }

    /// RFC 4271 §4.2, RFC 5492 §4, RFC 4760 §8 and RFC 6793 §3.
    #[test]
    fn the_open_is_laid_out_as_the_rfcs_have_it() {
        let m = open(65_101, 90, Ipv4Addr::new(10, 0, 0, 1), Afi::Ipv6);
        #[rustfmt::skip]
        let body = [
            4, 0xfe, 0x4d, 0, 90, 10, 0, 0, 1,
            14, 2, 12,
            1, 4, 0, 2, 0, 1,
            65, 4, 0, 0, 0xfe, 0x4d,
        ];
        assert_eq!(m[HEADER..], body);
        assert_eq!(header(&m), Ok(Some((OPEN, HEADER + body.len()))));
        assert_eq!(open_hold_time(&body), Ok(90));
    }
}
