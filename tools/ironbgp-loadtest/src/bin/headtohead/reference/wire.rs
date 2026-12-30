//! The UPDATEs the senders write, correct or deliberately malformed, and
//! the reading of what the receiver is sent.
//!
//! Written from RFC 4271 §4.3, RFC 4760 §3–4, RFC 1997 and RFC 8092, not on
//! `ironbgp-session`'s codec: that is the code under test. AS numbers are
//! four octets (every session negotiates RFC 6793's capability).

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

pub const ORIGIN: u8 = 1;
pub const AS_PATH: u8 = 2;
pub const NEXT_HOP: u8 = 3;
pub const MED: u8 = 4;
pub const LOCAL_PREF: u8 = 5;
pub const ATOMIC_AGGREGATE: u8 = 6;
pub const AGGREGATOR: u8 = 7;
pub const COMMUNITIES: u8 = 8;
pub const ORIGINATOR_ID: u8 = 9;
pub const CLUSTER_LIST: u8 = 10;
pub const MP_REACH: u8 = 14;
pub const MP_UNREACH: u8 = 15;
pub const EXTENDED_COMMUNITIES: u8 = 16;
pub const LARGE_COMMUNITIES: u8 = 32;

/// Attribute flags: well-known (transitive), optional transitive, optional
/// non-transitive; the extended-length bit.
pub const WELL_KNOWN: u8 = 0x40;
pub const OPTIONAL_TRANSITIVE: u8 = 0xC0;
pub const OPTIONAL: u8 = 0x80;
pub const PARTIAL: u8 = 0x20;
const EXTENDED: u8 = 0x10;

pub const IGP: u8 = 0;
pub const INCOMPLETE: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Prefix {
    pub addr: IpAddr,
    pub len: u8,
}

impl fmt::Display for Prefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.addr, self.len)
    }
}

impl Prefix {
    pub fn new(addr: impl Into<IpAddr>, len: u8) -> Self {
        Self {
            addr: addr.into(),
            len,
        }
    }

    fn encode(self) -> Vec<u8> {
        let octets = match self.addr {
            IpAddr::V4(a) => a.octets().to_vec(),
            IpAddr::V6(a) => a.octets().to_vec(),
        };
        let mut v = vec![self.len];
        v.extend(&octets[..usize::from(self.len).div_ceil(8)]);
        v
    }
}

/// One path attribute as it goes on the wire.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawAttr {
    pub flags: u8,
    pub code: u8,
    pub value: Vec<u8>,
}

pub fn attr(flags: u8, code: u8, value: impl Into<Vec<u8>>) -> RawAttr {
    RawAttr {
        flags,
        code,
        value: value.into(),
    }
}

impl RawAttr {
    fn encode(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(self.value.len() + 4);
        if let Ok(len) = u8::try_from(self.value.len()) {
            v.extend([self.flags, self.code, len]);
        } else {
            let len = u16::try_from(self.value.len()).expect("a test attribute is short");
            v.extend([self.flags | EXTENDED, self.code]);
            v.extend(len.to_be_bytes());
        }
        v.extend(&self.value);
        v
    }
}

/// A route as a sender announces it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub origin: u8,
    pub path: Vec<u32>,
    pub med: Option<u32>,
    pub communities: Vec<u32>,
    /// Further attributes, sent after the others.
    pub extra: Vec<RawAttr>,
}

/// What makes an announcement malformed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Defect {
    /// This attribute instead of the correct one of its type.
    Replace(RawAttr),
    /// This attribute besides the others, after them.
    Append(RawAttr),
    /// Without the attribute of this type.
    Omit(u8),
    /// A last attribute whose length runs past the Total Attribute Length.
    AttributeOverrun,
    /// A Total Attribute Length that exceeds the message.
    TotalLengthTooLarge,
    /// An IPv4 NLRI with prefix length 33.
    PrefixLength33,
    /// The `MP_REACH_NLRI` attribute twice.
    MpReachTwice,
}

/// A sender's own addresses, its routes' next hops.
#[derive(Clone, Copy, Debug)]
pub struct NextHops {
    pub v4: Ipv4Addr,
    pub v6: Ipv6Addr,
}

fn message(body: &[u8]) -> Vec<u8> {
    let mut m = vec![0xff; 16];
    let len = u16::try_from(19 + body.len()).expect("a test UPDATE is short");
    m.extend(len.to_be_bytes());
    m.push(2);
    m.extend(body);
    m
}

fn update(withdrawn: &[u8], attrs: &[u8], nlri: &[u8]) -> Vec<u8> {
    let len = |b: &[u8]| u16::try_from(b.len()).expect("short").to_be_bytes();
    let mut b = len(withdrawn).to_vec();
    b.extend(withdrawn);
    b.extend(len(attrs));
    b.extend(attrs);
    b.extend(nlri);
    message(&b)
}

/// The UPDATE that announces `prefixes`, of one family, with `route`: IPv4 in
/// the NLRI field, IPv6 in `MP_REACH_NLRI`, first (RFC 7606 §5.1).
pub fn announce(
    prefixes: &[Prefix],
    route: &Route,
    nh: NextHops,
    defect: Option<&Defect>,
) -> Vec<u8> {
    let v6 = prefixes[0].addr.is_ipv6();
    assert!(prefixes.iter().all(|p| p.addr.is_ipv6() == v6));
    let path = if route.path.is_empty() {
        Vec::new()
    } else {
        let mut p = vec![2, u8::try_from(route.path.len()).expect("a short path")];
        p.extend(route.path.iter().flat_map(|a| a.to_be_bytes()));
        p
    };
    let mut attrs = Vec::new();
    let mut nlri: Vec<u8> = prefixes.iter().flat_map(|p| p.encode()).collect();
    if v6 {
        let mut v = vec![0, 2, 1, 16];
        v.extend(nh.v6.octets());
        v.push(0);
        v.append(&mut nlri);
        attrs.push(attr(OPTIONAL, MP_REACH, v));
    }
    attrs.push(attr(WELL_KNOWN, ORIGIN, [route.origin]));
    attrs.push(attr(WELL_KNOWN, AS_PATH, path));
    if !v6 {
        attrs.push(attr(WELL_KNOWN, NEXT_HOP, nh.v4.octets()));
    }
    if let Some(m) = route.med {
        attrs.push(attr(OPTIONAL, MED, m.to_be_bytes()));
    }
    if !route.communities.is_empty() {
        let v: Vec<u8> = route
            .communities
            .iter()
            .flat_map(|c| c.to_be_bytes())
            .collect();
        attrs.push(attr(OPTIONAL_TRANSITIVE, COMMUNITIES, v));
    }
    attrs.extend(route.extra.iter().cloned());

    match defect {
        Some(Defect::Replace(bad)) => {
            if let Some(a) = attrs.iter_mut().find(|a| a.code == bad.code) {
                *a = bad.clone();
            } else {
                attrs.push(bad.clone());
            }
        }
        Some(Defect::Append(bad)) => attrs.push(bad.clone()),
        Some(Defect::Omit(code)) => attrs.retain(|a| a.code != *code),
        Some(Defect::MpReachTwice) => {
            let reach = attrs[0].clone();
            assert_eq!(reach.code, MP_REACH, "an IPv6 case");
            attrs.push(reach);
        }
        Some(Defect::PrefixLength33) => nlri = vec![33, 203, 0, 113, 0, 0],
        Some(Defect::AttributeOverrun | Defect::TotalLengthTooLarge) | None => {}
    }
    let mut bytes: Vec<u8> = attrs.iter().flat_map(RawAttr::encode).collect();
    if defect == Some(&Defect::AttributeOverrun) {
        // LARGE_COMMUNITIES claiming 24 octets, with 12 before the end.
        bytes.extend([OPTIONAL_TRANSITIVE, LARGE_COMMUNITIES, 24]);
        bytes.extend([0; 12]);
    }
    let mut m = update(&[], &bytes, &nlri);
    if defect == Some(&Defect::TotalLengthTooLarge) {
        let too_large = u16::try_from(bytes.len() + nlri.len() + 1).expect("short");
        m[21..23].copy_from_slice(&too_large.to_be_bytes());
    }
    m
}

pub fn withdraw(prefix: Prefix) -> Vec<u8> {
    if prefix.addr.is_ipv4() {
        return update(&prefix.encode(), &[], &[]);
    }
    let mut v = vec![0, 2, 1];
    v.extend(prefix.encode());
    update(&[], &attr(OPTIONAL, MP_UNREACH, v).encode(), &[])
}

/// A received route's attributes, normalised: sets sorted, the next hop
/// left out (it depends on the topology).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Attrs {
    pub origin: Option<u8>,
    /// Segments as text: `65002 65101`, a set in braces.
    pub as_path: String,
    pub med: Option<u32>,
    pub local_pref: Option<u32>,
    pub communities: BTreeSet<u32>,
    /// Every other attribute except the next hop, `MP_REACH_NLRI` and
    /// `MP_UNREACH_NLRI`: type to value.
    pub others: BTreeMap<u8, Vec<u8>>,
    /// The types received with the Partial bit set. `None` in an expectation
    /// that says nothing about it.
    pub partial: Option<BTreeSet<u8>>,
}

/// One received UPDATE.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Update {
    pub withdrawn: Vec<Prefix>,
    pub announced: Vec<Prefix>,
    pub attrs: Attrs,
}

fn take<'a>(b: &mut &'a [u8], n: usize, what: &str) -> Result<&'a [u8], String> {
    let (head, tail) = b
        .split_at_checked(n)
        .ok_or_else(|| format!("{what}: truncated"))?;
    *b = tail;
    Ok(head)
}

fn take_u16(b: &mut &[u8], what: &str) -> Result<u16, String> {
    let v = take(b, 2, what)?;
    Ok(u16::from_be_bytes([v[0], v[1]]))
}

fn prefixes(mut b: &[u8], v6: bool) -> Result<Vec<Prefix>, String> {
    let mut out = Vec::new();
    while !b.is_empty() {
        let len = take(&mut b, 1, "prefix length")?[0];
        if len > if v6 { 128 } else { 32 } {
            return Err(format!("prefix length {len}"));
        }
        let octets = take(&mut b, usize::from(len).div_ceil(8), "prefix")?;
        let mut full = [0u8; 16];
        full[..octets.len()].copy_from_slice(octets);
        let addr: IpAddr = if v6 {
            Ipv6Addr::from(full).into()
        } else {
            Ipv4Addr::new(full[0], full[1], full[2], full[3]).into()
        };
        out.push(Prefix { addr, len });
    }
    Ok(out)
}

fn path_text(mut b: &[u8]) -> Result<String, String> {
    let mut parts = Vec::new();
    while !b.is_empty() {
        let head = take(&mut b, 2, "AS_PATH segment")?;
        let (kind, n) = (head[0], usize::from(head[1]));
        let ases: Vec<String> = take(&mut b, n * 4, "AS_PATH segment")?
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_be_bytes(*c).to_string())
            .collect();
        parts.push(match kind {
            2 => ases.join(" "),
            1 => format!("{{{}}}", ases.join(",")),
            k => return Err(format!("AS_PATH segment type {k}")),
        });
    }
    Ok(parts.join(" "))
}

fn u32s(code: u8, v: &[u8]) -> Result<Vec<u32>, String> {
    let (words, rest) = v.as_chunks::<4>();
    if words.is_empty() || !rest.is_empty() {
        return Err(format!("attribute {code}: length {}", v.len()));
    }
    Ok(words.iter().map(|c| u32::from_be_bytes(*c)).collect())
}

fn one_u32(code: u8, v: &[u8]) -> Result<u32, String> {
    match u32s(code, v)?[..] {
        [n] => Ok(n),
        _ => Err(format!("attribute {code}: length {}", v.len())),
    }
}

/// Reads an UPDATE's body. An error is a message no receiver should be
/// sent: malformed, or an attribute twice.
pub fn decode(mut body: &[u8]) -> Result<Update, String> {
    let mut u = Update::default();
    let len = take_u16(&mut body, "Withdrawn Routes Length")?;
    u.withdrawn = prefixes(take(&mut body, len.into(), "Withdrawn Routes")?, false)?;
    let len = take_u16(&mut body, "Total Path Attribute Length")?;
    let mut attrs = take(&mut body, len.into(), "Path Attributes")?;
    u.announced = prefixes(body, false)?;
    let mut seen = BTreeSet::new();
    let mut partial = BTreeSet::new();
    while !attrs.is_empty() {
        let head = take(&mut attrs, 2, "attribute")?;
        let (flags, code) = (head[0], head[1]);
        let len = if flags & EXTENDED == 0 {
            u16::from(take(&mut attrs, 1, "attribute length")?[0])
        } else {
            take_u16(&mut attrs, "attribute length")?
        };
        let value = take(&mut attrs, len.into(), "attribute value")?;
        if !seen.insert(code) {
            return Err(format!("attribute {code} twice"));
        }
        if flags & PARTIAL != 0 {
            partial.insert(code);
        }
        read_attribute(&mut u, code, value)?;
    }
    u.attrs.partial = Some(partial);
    Ok(u)
}

fn read_attribute(u: &mut Update, code: u8, mut value: &[u8]) -> Result<(), String> {
    match code {
        ORIGIN => match value {
            [origin @ 0..=2] => u.attrs.origin = Some(*origin),
            _ => return Err(format!("ORIGIN {value:?}")),
        },
        AS_PATH => u.attrs.as_path = path_text(value)?,
        // Not compared: it depends on the topology.
        NEXT_HOP => {}
        MED => u.attrs.med = Some(one_u32(code, value)?),
        LOCAL_PREF => u.attrs.local_pref = Some(one_u32(code, value)?),
        COMMUNITIES => u.attrs.communities = u32s(code, value)?.into_iter().collect(),
        MP_REACH | MP_UNREACH => {
            let v6 = match take(&mut value, 3, "AFI/SAFI")? {
                [0, 1, 1] => false,
                [0, 2, 1] => true,
                other => return Err(format!("AFI/SAFI {other:?} was not negotiated")),
            };
            if code == MP_REACH {
                let len = take(&mut value, 1, "next hop length")?[0];
                take(&mut value, len.into(), "next hop")?;
                take(&mut value, 1, "reserved octet")?;
                u.announced.extend(prefixes(value, v6)?);
            } else {
                u.withdrawn.extend(prefixes(value, v6)?);
            }
        }
        _ => {
            u.attrs.others.insert(code, value.to_vec());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NH: NextHops = NextHops {
        v4: Ipv4Addr::new(198, 18, 1, 1),
        v6: Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 1),
    };

    fn v4() -> Prefix {
        Prefix::new(Ipv4Addr::new(203, 0, 113, 0), 24)
    }
    fn v6() -> Prefix {
        Prefix::new(Ipv6Addr::new(0x2001, 0xdb8, 1, 0, 0, 0, 0, 0), 48)
    }
    fn route() -> Route {
        Route {
            origin: IGP,
            path: vec![65101, 65201],
            med: Some(7),
            communities: vec![9, 5],
            extra: vec![attr(WELL_KNOWN, ATOMIC_AGGREGATE, [])],
        }
    }

    /// The octets of a small UPDATE, written out by hand from RFC 4271 §4.3.
    #[test]
    fn an_ipv4_announcement_has_the_rfcs_octets() {
        let r = Route {
            med: None,
            communities: vec![],
            extra: vec![],
            ..route()
        };
        let m = announce(&[v4()], &r, NH, None);
        assert_eq!(m[..16], [0xff; 16]);
        assert_eq!(usize::from(u16::from_be_bytes([m[16], m[17]])), m.len());
        assert_eq!(
            m[18..],
            [
                2, 0, 0, 0, 24, 0x40, 1, 1, 0, 0x40, 2, 10, 2, 2, 0, 0, 0xfe, 0x4d, 0, 0, 0xfe,
                0xb1, 0x40, 3, 4, 198, 18, 1, 1, 24, 203, 0, 113
            ]
        );
    }

    /// RFC 4271 §4.3: the NLRI field lists prefixes "that share common path
    /// attributes"; so does `MP_REACH_NLRI` (RFC 4760 §3).
    #[test]
    fn prefixes_announced_together_read_back_from_one_update() {
        let more = [
            [v4(), Prefix::new(Ipv4Addr::new(203, 0, 113, 128), 25)],
            [
                Prefix::new("2001:db8:1::".parse::<Ipv6Addr>().unwrap(), 48),
                Prefix::new("2001:db8:2::".parse::<Ipv6Addr>().unwrap(), 47),
            ],
        ];
        for prefixes in more {
            let u = decode(&announce(&prefixes, &route(), NH, None)[19..]).unwrap();
            assert_eq!(u.announced, prefixes);
        }
    }

    #[test]
    fn announcements_and_withdrawals_read_back_in_both_families() {
        for p in [v4(), v6()] {
            let u = decode(&announce(&[p], &route(), NH, None)[19..]).unwrap();
            assert_eq!(u.announced, [p]);
            assert_eq!(u.withdrawn, []);
            assert_eq!(u.attrs.origin, Some(IGP));
            assert_eq!(u.attrs.as_path, "65101 65201");
            assert_eq!(u.attrs.med, Some(7));
            assert_eq!(u.attrs.communities, BTreeSet::from([5, 9]));
            assert_eq!(u.attrs.others, BTreeMap::from([(ATOMIC_AGGREGATE, vec![])]));
            let u = decode(&withdraw(p)[19..]).unwrap();
            assert_eq!((u.announced, u.withdrawn), (vec![], vec![p]));
        }
    }

    /// Each defect changes the octets it names, and nothing else.
    #[test]
    fn defects_are_where_they_are_meant_to_be() {
        let good = announce(&[v4()], &route(), NH, None);
        let body = |d: &Defect, p| announce(&[p], &route(), NH, Some(d))[19..].to_vec();

        let e = decode(&body(&Defect::AttributeOverrun, v4())).unwrap_err();
        assert_eq!(e, "attribute value: truncated");
        let e = decode(&body(&Defect::PrefixLength33, v4())).unwrap_err();
        assert_eq!(e, "prefix length 33");
        let e = decode(&body(&Defect::MpReachTwice, v6())).unwrap_err();
        assert_eq!(e, "attribute 14 twice");
        let e = decode(&body(&Defect::TotalLengthTooLarge, v4())).unwrap_err();
        assert_eq!(e, "Path Attributes: truncated");
        let long = announce(&[v4()], &route(), NH, Some(&Defect::TotalLengthTooLarge));
        assert_eq!((&good[..21], &good[23..]), (&long[..21], &long[23..]));

        let u = decode(&body(&Defect::Omit(ORIGIN), v4())).unwrap();
        assert_eq!(u.attrs.origin, None);
        let bad = Defect::Replace(attr(WELL_KNOWN, ORIGIN, [3]));
        assert_eq!(decode(&body(&bad, v4())).unwrap_err(), "ORIGIN [3]");
    }

    #[test]
    fn a_set_segment_and_an_unnegotiated_family_are_told_apart() {
        assert_eq!(
            path_text(&[2, 1, 0, 0, 0, 1, 1, 2, 0, 0, 0, 2, 0, 0, 0, 3]).unwrap(),
            "1 {2,3}"
        );
        let labelled = attr(OPTIONAL, MP_UNREACH, [0, 1, 4]).encode();
        let e = decode(&update(&[], &labelled, &[])[19..]).unwrap_err();
        assert!(e.contains("not negotiated"), "{e}");
    }
}
