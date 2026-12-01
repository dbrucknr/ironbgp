//! The harness's own BGP-4 wire codec: IPv4 unicast only.
//!
//! Deliberately independent of `pathvector-session`. The harness's verdicts are
//! "what a peer read off the wire matches what it should have", and a decoder
//! shared with the daemon would hide a mistake both make. A differential test
//! below checks the two agree on well-formed messages.
//!
//! Formats: RFC 4271 §4 (header, OPEN, UPDATE, NOTIFICATION) and §4.3
//! (path attributes), RFC 5492 (capabilities), RFC 6793 (four-octet AS in
//! `AS_PATH` once negotiated), RFC 1997 and RFC 8092 (communities).

use std::{fmt, net::Ipv4Addr};

pub const HEADER_LEN: usize = 19;
pub const MAX_LEN: usize = 4096;

pub const TYPE_OPEN: u8 = 1;
pub const TYPE_UPDATE: u8 = 2;
pub const TYPE_NOTIFICATION: u8 = 3;
pub const TYPE_KEEPALIVE: u8 = 4;

const ATTR_ORIGIN: u8 = 1;
const ATTR_AS_PATH: u8 = 2;
const ATTR_NEXT_HOP: u8 = 3;
const ATTR_MED: u8 = 4;
const ATTR_LOCAL_PREF: u8 = 5;
const ATTR_COMMUNITIES: u8 = 8;
const ATTR_EXTENDED_COMMUNITIES: u8 = 16;
const ATTR_LARGE_COMMUNITIES: u8 = 32;

const FLAG_OPTIONAL: u8 = 0x80;
const FLAG_TRANSITIVE: u8 = 0x40;
const FLAG_EXTENDED_LEN: u8 = 0x10;

const WELL_KNOWN: u8 = FLAG_TRANSITIVE;
const OPTIONAL_NON_TRANSITIVE: u8 = FLAG_OPTIONAL;
const OPTIONAL_TRANSITIVE: u8 = FLAG_OPTIONAL | FLAG_TRANSITIVE;

const AS_SEQUENCE: u8 = 2;
const AS_TRANS: u16 = 23456;

/// An IPv4 prefix. Host bits are always zero.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Prefix {
    pub addr: u32,
    pub len: u8,
}

impl Prefix {
    /// # Panics
    ///
    /// Panics if `len > 32`.
    #[must_use]
    pub fn new(addr: Ipv4Addr, len: u8) -> Self {
        assert!(len <= 32, "IPv4 prefix length");
        let mask = u32::MAX.checked_shl(32 - u32::from(len)).unwrap_or(0);
        Self {
            addr: u32::from(addr) & mask,
            len,
        }
    }
}

impl fmt::Display for Prefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", Ipv4Addr::from(self.addr), self.len)
    }
}

impl fmt::Debug for Prefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// The attributes a simulated peer announces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Announce {
    pub origin: u8,
    /// One `AS_SEQUENCE`, leftmost first.
    pub as_path: Vec<u32>,
    pub next_hop: Ipv4Addr,
    pub med: Option<u32>,
    pub communities: Vec<u32>,
    pub large_communities: Vec<[u32; 3]>,
}

/// One `AS_PATH` segment as received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub kind: u8,
    pub asns: Vec<u32>,
}

/// Path attributes as received. Community lists are sorted, since their wire
/// order carries no meaning.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeenAttrs {
    pub origin: Option<u8>,
    pub as_path: Option<Vec<Segment>>,
    pub next_hop: Option<Ipv4Addr>,
    pub med: Option<u32>,
    pub local_pref: Option<u32>,
    pub communities: Vec<u32>,
    pub large_communities: Vec<[u32; 3]>,
    pub extended_communities: Vec<[u8; 8]>,
    /// Type codes of any other attribute present.
    pub other: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Update {
    pub withdrawn: Vec<Prefix>,
    pub attrs: SeenAttrs,
    pub nlri: Vec<Prefix>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    Open {
        my_as: u16,
        hold_time: u16,
        bgp_id: Ipv4Addr,
    },
    Update(Update),
    Notification {
        code: u8,
        subcode: u8,
    },
    Keepalive,
    Other(u8),
}

// ── Encoding ─────────────────────────────────────────────────────────────────

fn frame(msg_type: u8, body: &[u8]) -> Vec<u8> {
    let len = u16::try_from(HEADER_LEN + body.len()).expect("message within 65535 octets");
    let mut out = Vec::with_capacity(HEADER_LEN + body.len());
    out.extend_from_slice(&[0xFF; 16]);
    out.extend_from_slice(&len.to_be_bytes());
    out.push(msg_type);
    out.extend_from_slice(body);
    out
}

#[must_use]
pub fn keepalive() -> Vec<u8> {
    frame(TYPE_KEEPALIVE, &[])
}

/// OPEN advertising the four-octet AS (65) and IPv4 unicast multiprotocol (1)
/// capabilities.
#[must_use]
pub fn open(asn: u32, hold_time: u16, bgp_id: Ipv4Addr) -> Vec<u8> {
    let mut caps = vec![65, 4];
    caps.extend_from_slice(&asn.to_be_bytes());
    // AFI 1, reserved, SAFI 1.
    caps.extend_from_slice(&[1, 4, 0, 1, 0, 1]);

    let mut body = vec![4];
    body.extend_from_slice(&u16::try_from(asn).unwrap_or(AS_TRANS).to_be_bytes());
    body.extend_from_slice(&hold_time.to_be_bytes());
    body.extend_from_slice(&bgp_id.octets());
    let caps_len = u8::try_from(caps.len()).expect("two short capabilities");
    body.push(caps_len + 2);
    body.extend_from_slice(&[2, caps_len]);
    body.extend_from_slice(&caps);
    frame(TYPE_OPEN, &body)
}

/// NOTIFICATION Cease / Administrative Shutdown (RFC 4486 §4).
#[must_use]
pub fn cease_shutdown() -> Vec<u8> {
    frame(TYPE_NOTIFICATION, &[6, 2])
}

/// A header whose Marker is not all ones (RFC 4271 §6.1: Connection Not
/// Synchronized).
#[must_use]
pub fn bad_marker() -> Vec<u8> {
    let mut m = keepalive();
    m[0] = 0;
    m
}

fn push_prefix(out: &mut Vec<u8>, p: Prefix) {
    out.push(p.len);
    out.extend_from_slice(&p.addr.to_be_bytes()[..usize::from(p.len).div_ceil(8)]);
}

fn push_attr(out: &mut Vec<u8>, flags: u8, code: u8, value: &[u8]) {
    if let Ok(len) = u8::try_from(value.len()) {
        out.extend_from_slice(&[flags, code, len]);
    } else {
        let len = u16::try_from(value.len()).expect("attribute within 65535 octets");
        out.extend_from_slice(&[flags | FLAG_EXTENDED_LEN, code]);
        out.extend_from_slice(&len.to_be_bytes());
    }
    out.extend_from_slice(value);
}

/// A deliberate defect for the malformed-peer scenarios.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Defect {
    /// ORIGIN with an undefined value. RFC 7606 §7.1: treat-as-withdraw.
    UndefinedOrigin,
    /// No `AS_PATH`. RFC 7606 §3(d): treat-as-withdraw.
    MissingAsPath,
}

fn attributes(a: &Announce, defect: Option<Defect>) -> Vec<u8> {
    let mut out = Vec::new();
    let origin = if defect == Some(Defect::UndefinedOrigin) {
        3
    } else {
        a.origin
    };
    push_attr(&mut out, WELL_KNOWN, ATTR_ORIGIN, &[origin]);
    if defect != Some(Defect::MissingAsPath) {
        let mut v = Vec::new();
        if !a.as_path.is_empty() {
            v.push(AS_SEQUENCE);
            v.push(u8::try_from(a.as_path.len()).expect("short AS_PATH"));
            for asn in &a.as_path {
                v.extend_from_slice(&asn.to_be_bytes());
            }
        }
        push_attr(&mut out, WELL_KNOWN, ATTR_AS_PATH, &v);
    }
    push_attr(&mut out, WELL_KNOWN, ATTR_NEXT_HOP, &a.next_hop.octets());
    if let Some(med) = a.med {
        push_attr(
            &mut out,
            OPTIONAL_NON_TRANSITIVE,
            ATTR_MED,
            &med.to_be_bytes(),
        );
    }
    if !a.communities.is_empty() {
        let v: Vec<u8> = a.communities.iter().flat_map(|c| c.to_be_bytes()).collect();
        push_attr(&mut out, OPTIONAL_TRANSITIVE, ATTR_COMMUNITIES, &v);
    }
    if !a.large_communities.is_empty() {
        let v: Vec<u8> = a
            .large_communities
            .iter()
            .flatten()
            .flat_map(|w| w.to_be_bytes())
            .collect();
        push_attr(&mut out, OPTIONAL_TRANSITIVE, ATTR_LARGE_COMMUNITIES, &v);
    }
    out
}

fn update(withdrawn: &[u8], attrs: &[u8], nlri: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(4 + withdrawn.len() + attrs.len() + nlri.len());
    body.extend_from_slice(&u16::try_from(withdrawn.len()).expect("<4096").to_be_bytes());
    body.extend_from_slice(withdrawn);
    body.extend_from_slice(&u16::try_from(attrs.len()).expect("<4096").to_be_bytes());
    body.extend_from_slice(attrs);
    body.extend_from_slice(nlri);
    frame(TYPE_UPDATE, &body)
}

/// Splits `prefixes` into encodings of at most `room` octets each.
fn nlri_chunks(prefixes: &[Prefix], room: usize) -> Vec<Vec<u8>> {
    let mut chunks = Vec::new();
    let mut current = Vec::new();
    for &p in prefixes {
        let need = 1 + usize::from(p.len).div_ceil(8);
        if !current.is_empty() && current.len() + need > room {
            chunks.push(std::mem::take(&mut current));
        }
        push_prefix(&mut current, p);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// UPDATEs announcing `prefixes` with one attribute set.
#[must_use]
pub fn announce(a: &Announce, prefixes: &[Prefix]) -> Vec<Vec<u8>> {
    announce_with(a, prefixes, None)
}

/// [`announce`] with a deliberate defect in the path attributes.
#[must_use]
pub fn announce_with(a: &Announce, prefixes: &[Prefix], defect: Option<Defect>) -> Vec<Vec<u8>> {
    let attrs = attributes(a, defect);
    let room = MAX_LEN - HEADER_LEN - 4 - attrs.len();
    nlri_chunks(prefixes, room)
        .iter()
        .map(|nlri| update(&[], &attrs, nlri))
        .collect()
}

/// UPDATEs withdrawing `prefixes`.
#[must_use]
pub fn withdraw(prefixes: &[Prefix]) -> Vec<Vec<u8>> {
    nlri_chunks(prefixes, MAX_LEN - HEADER_LEN - 4)
        .iter()
        .map(|w| update(w, &[], &[]))
        .collect()
}

// ── Decoding ─────────────────────────────────────────────────────────────────

struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize, what: &str) -> Result<&'a [u8], String> {
        if self.0.len() < n {
            return Err(format!("truncated {what}"));
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Ok(head)
    }

    fn u8(&mut self, what: &str) -> Result<u8, String> {
        Ok(self.take(1, what)?[0])
    }

    fn u16(&mut self, what: &str) -> Result<u16, String> {
        let b = self.take(2, what)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn u32(&mut self, what: &str) -> Result<u32, String> {
        let b = self.take(4, what)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
}

fn prefixes(mut c: Cursor<'_>) -> Result<Vec<Prefix>, String> {
    let mut out = Vec::new();
    while !c.0.is_empty() {
        let len = c.u8("prefix length")?;
        if len > 32 {
            return Err(format!("prefix length {len}"));
        }
        let bytes = c.take(usize::from(len).div_ceil(8), "prefix")?;
        let mut addr = [0u8; 4];
        addr[..bytes.len()].copy_from_slice(bytes);
        out.push(Prefix::new(Ipv4Addr::from(addr), len));
    }
    Ok(out)
}

fn exact<const N: usize>(v: &[u8], what: &str) -> Result<[u8; N], String> {
    v.try_into()
        .map_err(|_| format!("{what} length {}", v.len()))
}

fn check_flags(code: u8, flags: u8) -> Result<(), String> {
    let want = match code {
        ATTR_ORIGIN | ATTR_AS_PATH | ATTR_NEXT_HOP | ATTR_LOCAL_PREF => WELL_KNOWN,
        ATTR_MED => OPTIONAL_NON_TRANSITIVE,
        ATTR_COMMUNITIES | ATTR_EXTENDED_COMMUNITIES | ATTR_LARGE_COMMUNITIES => {
            OPTIONAL_TRANSITIVE
        }
        _ => return Ok(()),
    };
    if flags & (FLAG_OPTIONAL | FLAG_TRANSITIVE) != want {
        return Err(format!("attribute {code} has flags {flags:#04x}"));
    }
    Ok(())
}

fn seen_attrs(mut c: Cursor<'_>) -> Result<SeenAttrs, String> {
    let mut a = SeenAttrs::default();
    let mut present = [false; 256];
    while !c.0.is_empty() {
        let flags = c.u8("attribute flags")?;
        let code = c.u8("attribute type")?;
        let len = if flags & FLAG_EXTENDED_LEN != 0 {
            usize::from(c.u16("attribute length")?)
        } else {
            usize::from(c.u8("attribute length")?)
        };
        let v = c.take(len, "attribute value")?;
        // RFC 4271 §5: an attribute appears at most once per UPDATE.
        if std::mem::replace(&mut present[usize::from(code)], true) {
            return Err(format!("attribute {code} appears twice"));
        }
        check_flags(code, flags)?;
        // RFC 7606 §7.8 and §7.14, RFC 8092 §6.
        let member = match code {
            ATTR_COMMUNITIES => Some(4),
            ATTR_EXTENDED_COMMUNITIES => Some(8),
            ATTR_LARGE_COMMUNITIES => Some(12),
            _ => None,
        };
        if member.is_some_and(|m| v.is_empty() || !v.len().is_multiple_of(m)) {
            return Err(format!("attribute {code} length {}", v.len()));
        }
        match code {
            ATTR_ORIGIN => a.origin = Some(exact::<1>(v, "ORIGIN")?[0]),
            ATTR_AS_PATH => {
                let mut s = Cursor(v);
                let mut segments = Vec::new();
                while !s.0.is_empty() {
                    let kind = s.u8("segment type")?;
                    let count = s.u8("segment length")?;
                    // RFC 7606 §7.2; types 3 and 4 are RFC 5065's.
                    if !(1..=4).contains(&kind) || count == 0 {
                        return Err(format!("AS_PATH segment type {kind} of {count}"));
                    }
                    let asns = (0..count)
                        .map(|_| s.u32("segment ASN"))
                        .collect::<Result<_, _>>()?;
                    segments.push(Segment { kind, asns });
                }
                a.as_path = Some(segments);
            }
            ATTR_NEXT_HOP => a.next_hop = Some(Ipv4Addr::from(exact::<4>(v, "NEXT_HOP")?)),
            ATTR_MED => a.med = Some(u32::from_be_bytes(exact(v, "MED")?)),
            ATTR_LOCAL_PREF => a.local_pref = Some(u32::from_be_bytes(exact(v, "LOCAL_PREF")?)),
            ATTR_COMMUNITIES => {
                let mut s = Cursor(v);
                while !s.0.is_empty() {
                    a.communities.push(s.u32("community")?);
                }
                a.communities.sort_unstable();
            }
            ATTR_LARGE_COMMUNITIES => {
                let mut s = Cursor(v);
                while !s.0.is_empty() {
                    a.large_communities.push([
                        s.u32("large community")?,
                        s.u32("large community")?,
                        s.u32("large community")?,
                    ]);
                }
                a.large_communities.sort_unstable();
            }
            ATTR_EXTENDED_COMMUNITIES => {
                let mut s = Cursor(v);
                while !s.0.is_empty() {
                    a.extended_communities.push(exact(
                        s.take(8, "extended community")?,
                        "extended community",
                    )?);
                }
                a.extended_communities.sort_unstable();
            }
            other => a.other.push(other),
        }
    }
    Ok(a)
}

/// The optional parameters, read from their length field on, must end exactly
/// where the message does: no message is padded (RFC 4271 §4.1), and §4.2
/// gives an OPEN at least this field. RFC 9072 §2: a first parameter type of
/// 255 means the length is the two octets that follow it.
fn open_parameters_end_the_message(mut c: Cursor<'_>) -> Result<(), String> {
    let mut len = usize::from(c.u8("optional parameters length")?);
    if len != 0 && c.0.first() == Some(&255) {
        c.u8("extended length type")?;
        len = usize::from(c.u16("extended optional parameters length")?);
    }
    if c.0.len() != len {
        return Err(format!(
            "OPEN optional parameters of {} octets, {len} announced",
            c.0.len()
        ));
    }
    Ok(())
}

/// Decodes one message body of type `msg_type`.
///
/// # Errors
///
/// A description of the malformation. UPDATE attribute errors are not
/// recovered from: the harness's peers expect only well-formed messages.
pub fn decode(msg_type: u8, body: &[u8]) -> Result<Message, String> {
    let mut c = Cursor(body);
    match msg_type {
        TYPE_OPEN => {
            let _version = c.u8("version")?;
            let my_as = c.u16("my AS")?;
            let hold_time = c.u16("hold time")?;
            let bgp_id = Ipv4Addr::from(c.u32("BGP identifier")?);
            open_parameters_end_the_message(c)?;
            Ok(Message::Open {
                my_as,
                hold_time,
                bgp_id,
            })
        }
        TYPE_UPDATE => {
            let wlen = usize::from(c.u16("withdrawn length")?);
            let withdrawn = prefixes(Cursor(c.take(wlen, "withdrawn routes")?))?;
            let alen = usize::from(c.u16("attribute length")?);
            let attrs = seen_attrs(Cursor(c.take(alen, "path attributes")?))?;
            let nlri = prefixes(c)?;
            Ok(Message::Update(Update {
                withdrawn,
                attrs,
                nlri,
            }))
        }
        TYPE_NOTIFICATION => Ok(Message::Notification {
            code: c.u8("error code")?,
            subcode: c.u8("error subcode")?,
        }),
        // RFC 4271 §4.4 and §6.1: a KEEPALIVE is the header alone.
        TYPE_KEEPALIVE if body.is_empty() => Ok(Message::Keepalive),
        TYPE_KEEPALIVE => Err(format!("KEEPALIVE of length {}", HEADER_LEN + body.len())),
        other => Ok(Message::Other(other)),
    }
}

/// The body length a header announces.
///
/// # Errors
///
/// A bad Marker or a Length outside 19..=4096 (RFC 4271 §4.1).
pub fn body_len(header: &[u8; HEADER_LEN]) -> Result<usize, String> {
    if header[..16] != [0xFF; 16] {
        return Err("marker is not all ones".to_string());
    }
    let len = usize::from(u16::from_be_bytes([header[16], header[17]]));
    if !(HEADER_LEN..=MAX_LEN).contains(&len) {
        return Err(format!("message length {len}"));
    }
    Ok(len - HEADER_LEN)
}

#[cfg(test)]
mod tests {
    use pathvector_session::message::{BgpMessage, PathAttribute};

    use super::*;

    fn p(s: &str, len: u8) -> Prefix {
        Prefix::new(s.parse().unwrap(), len)
    }

    fn attrs() -> Announce {
        Announce {
            origin: 0,
            as_path: vec![64501, 65537],
            next_hop: Ipv4Addr::new(192, 0, 2, 1),
            med: Some(7),
            communities: vec![0xFBF4_0002, 0xFBF4_0001],
            large_communities: vec![[64501, 1, 2]],
        }
    }

    fn body(msg: &[u8]) -> (u8, &[u8]) {
        let header: &[u8; HEADER_LEN] = msg[..HEADER_LEN].try_into().unwrap();
        assert_eq!(body_len(header).unwrap(), msg.len() - HEADER_LEN);
        (msg[18], &msg[HEADER_LEN..])
    }

    fn decode_one(msg: &[u8]) -> Message {
        let (t, b) = body(msg);
        decode(t, b).unwrap()
    }

    /// RFC 4271 §4.3: `<length, prefix>` with the minimum number of octets.
    #[test]
    fn withdrawn_routes_encode_the_minimum_number_of_octets() {
        let msgs = withdraw(&[p("10.1.2.0", 24), p("10.0.0.0", 7), p("0.0.0.0", 0)]);
        let (t, b) = body(&msgs[0]);
        assert_eq!(t, TYPE_UPDATE);
        assert_eq!(b, [0, 7, 24, 10, 1, 2, 7, 10, 0, 0, 0]);
    }

    #[test]
    fn an_announcement_round_trips_with_sorted_communities() {
        let routes = [p("10.1.0.0", 24), p("10.1.1.0", 24)];
        let Message::Update(u) = decode_one(&announce(&attrs(), &routes)[0]) else {
            panic!("not an UPDATE");
        };
        assert_eq!(u.nlri, routes);
        assert_eq!(u.attrs.origin, Some(0));
        assert_eq!(
            u.attrs.as_path,
            Some(vec![Segment {
                kind: AS_SEQUENCE,
                asns: vec![64501, 65537]
            }])
        );
        assert_eq!(u.attrs.med, Some(7));
        assert_eq!(u.attrs.communities, [0xFBF4_0001, 0xFBF4_0002]);
        assert_eq!(u.attrs.large_communities, [[64501, 1, 2]]);
        assert!(u.attrs.other.is_empty());
    }

    /// Both directions against the daemon's codec, which is written
    /// separately: what we send it reads, and what it writes we read.
    #[test]
    fn agrees_with_the_daemons_codec_in_both_directions() {
        let routes = [p("10.2.0.0", 24)];
        let ours = announce(&attrs(), &routes).remove(0);
        let theirs = BgpMessage::decode(&ours).expect("daemon codec reads our UPDATE");
        let BgpMessage::Update(u) = &theirs else {
            panic!("{theirs:?}");
        };
        assert_eq!(u.announced.len(), 1);
        assert!(u.attributes.contains(&PathAttribute::Med(7)));

        let back = theirs.encode();
        assert_eq!(decode_one(&back), decode_one(&ours));

        let theirs =
            BgpMessage::decode(&open(65537, 9, Ipv4Addr::new(127, 0, 0, 2))).expect("OPEN");
        let BgpMessage::Open(o) = theirs else {
            panic!("not an OPEN");
        };
        assert_eq!((o.my_as, o.hold_time), (AS_TRANS, 9));
        assert!(matches!(
            BgpMessage::decode(&keepalive()),
            Ok(BgpMessage::Keepalive)
        ));
    }

    #[test]
    fn large_announcements_split_at_the_message_limit() {
        let routes: Vec<Prefix> = (0..3000u32)
            .map(|i| Prefix::new(Ipv4Addr::from(0x0A00_0000 + i * 256), 24))
            .collect();
        let msgs = announce(&attrs(), &routes);
        assert!(msgs.len() > 1 && msgs.iter().all(|m| m.len() <= MAX_LEN));
        let seen: usize = msgs
            .iter()
            .map(|m| match decode_one(m) {
                Message::Update(u) => u.nlri.len(),
                other => panic!("{other:?}"),
            })
            .sum();
        assert_eq!(seen, routes.len());
    }

    #[test]
    fn malformed_input_is_reported_not_guessed_at() {
        // Same attribute twice (RFC 4271 §5).
        let twice = [0, 0, 0, 8, 0x40, 1, 1, 0, 0x40, 1, 1, 0];
        assert!(decode(TYPE_UPDATE, &twice).unwrap_err().contains("twice"));
        // ORIGIN flagged optional.
        let flags = [0, 0, 0, 4, 0x80, 1, 1, 0];
        assert!(decode(TYPE_UPDATE, &flags).unwrap_err().contains("flags"));
        // Withdrawn length running past the end.
        assert!(decode(TYPE_UPDATE, &[0, 9, 24]).is_err());
        let header: [u8; HEADER_LEN] = bad_marker()[..HEADER_LEN].try_into().unwrap();
        assert!(body_len(&header).is_err());
    }

    /// RFC 4271 §4.4: "A KEEPALIVE message consists of only the message header
    /// and has a length of 19 octets"; §6.1 makes any other length an error.
    #[test]
    fn a_keepalive_with_a_body_is_malformed() {
        assert_eq!(decode(TYPE_KEEPALIVE, &[]), Ok(Message::Keepalive));
        assert!(decode(TYPE_KEEPALIVE, &[0]).is_err());
    }

    /// RFC 4271 §4.2: an OPEN is at least 29 octets; §4.1: no padding after the
    /// message. RFC 9072 §2: with an Optional Parameter type of 255 the length
    /// is a two-octet Extended Optional Parameters Length.
    #[test]
    fn an_open_is_as_long_as_it_says() {
        let fixed = [4, 0xFB, 0xF4, 0, 90, 192, 0, 2, 1];
        let with = |rest: &[u8]| decode(TYPE_OPEN, &[&fixed[..], rest].concat());
        assert!(with(&[0]).is_ok(), "29 octets, no parameters");
        assert!(with(&[]).is_err(), "28 octets");
        assert!(with(&[0, 0]).is_err(), "padding");
        assert!(with(&[4, 2, 2, 2, 0]).is_ok());
        assert!(with(&[4, 2, 2, 2]).is_err(), "parameters cut short");
        assert!(with(&[255, 255, 0, 5, 2, 0, 2, 2, 0]).is_ok(), "extended");
        assert!(with(&[255, 255, 0, 5, 2, 0, 2]).is_err(), "extended, cut");
    }

    /// RFC 4271 §4.3 and §4.5: an UPDATE is at least 23 octets and a
    /// NOTIFICATION at least 21.
    #[test]
    fn updates_and_notifications_have_minimum_lengths() {
        assert!(decode(TYPE_UPDATE, &[0, 0, 0, 0]).is_ok());
        assert!(decode(TYPE_UPDATE, &[0, 0, 0]).is_err());
        assert!(decode(TYPE_NOTIFICATION, &[6, 2]).is_ok());
        assert!(decode(TYPE_NOTIFICATION, &[6]).is_err());
    }

    /// RFC 7606 §7.8 and §7.14, RFC 8092 §6: a community attribute's length is
    /// a non-zero multiple of its member size. RFC 7606 §7.2: an `AS_PATH`
    /// segment is of a known type and has at least one AS number.
    #[test]
    fn empty_community_attributes_and_bad_segments_are_malformed() {
        let with = |attr: &[u8]| {
            let len = u8::try_from(attr.len()).unwrap();
            decode(TYPE_UPDATE, &[&[0, 0, 0, len][..], attr].concat())
        };
        for code in [8, 16, 32] {
            assert!(with(&[0xC0, code, 0]).is_err(), "attribute {code} empty");
        }
        // An empty AS_PATH is what a route sent to an internal peer has.
        assert!(with(&[0x40, 2, 0]).is_ok());
        assert!(with(&[0x40, 2, 2, 2, 0]).is_err(), "empty segment");
        assert!(with(&[0x40, 2, 6, 9, 1, 0, 0, 0, 1]).is_err(), "type 9");
    }

    /// The defects used by the malformed-peer scenarios are the ones the
    /// daemon classifies as treat-as-withdraw (RFC 7606 §3(d), §7.1), so the
    /// session must survive them.
    #[test]
    fn deliberate_defects_are_treat_as_withdraw_material() {
        for defect in [Defect::UndefinedOrigin, Defect::MissingAsPath] {
            let msg = announce_with(&attrs(), &[p("10.3.0.0", 24)], Some(defect)).remove(0);
            let Message::Update(u) = decode_one(&msg) else {
                panic!("still frames as an UPDATE");
            };
            match defect {
                Defect::UndefinedOrigin => assert_eq!(u.attrs.origin, Some(3)),
                Defect::MissingAsPath => assert_eq!(u.attrs.as_path, None),
            }
        }
    }
}
