//! Builds BMP and BGP wire bytes by hand, field by field from the RFC
//! figures, so the tests do not depend on any encoder under test.
#![allow(dead_code, clippy::doc_markdown, clippy::struct_field_names)]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

// ── BMP (RFC 7854 §4) ────────────────────────────────────────────────────────

pub const ROUTE_MONITORING: u8 = 0;
pub const STATISTICS_REPORT: u8 = 1;
pub const PEER_DOWN: u8 = 2;
pub const PEER_UP: u8 = 3;
pub const INITIATION: u8 = 4;
pub const TERMINATION: u8 = 5;
pub const ROUTE_MIRRORING: u8 = 6;

pub const FLAG_V: u8 = 0x80;
pub const FLAG_L: u8 = 0x40;
pub const FLAG_A: u8 = 0x20;
pub const FLAG_O: u8 = 0x10;

/// §4.1: Version (1) = 3, Message Length (4) covering everything, Type (1).
pub fn bmp(msg_type: u8, body: &[u8]) -> Vec<u8> {
    let mut v = vec![3];
    v.extend_from_slice(&u32::try_from(6 + body.len()).unwrap().to_be_bytes());
    v.push(msg_type);
    v.extend_from_slice(body);
    v
}

/// One §4.4 TLV: Type (2), Length (2), value.
pub fn tlv(kind: u16, value: &[u8]) -> Vec<u8> {
    let mut v = kind.to_be_bytes().to_vec();
    v.extend_from_slice(&u16::try_from(value.len()).unwrap().to_be_bytes());
    v.extend_from_slice(value);
    v
}

/// A §4.2 per-peer header.
#[derive(Clone, Copy)]
pub struct Peer {
    pub peer_type: u8,
    pub flags: u8,
    pub distinguisher: u64,
    pub address: IpAddr,
    pub asn: u32,
    pub bgp_id: Ipv4Addr,
    pub ts_secs: u32,
    pub ts_micros: u32,
}

impl Peer {
    pub fn v4(addr: [u8; 4], asn: u32) -> Self {
        Self {
            peer_type: 0,
            flags: 0,
            distinguisher: 0,
            address: IpAddr::V4(Ipv4Addr::from(addr)),
            asn,
            bgp_id: Ipv4Addr::from(addr),
            ts_secs: 0,
            ts_micros: 0,
        }
    }

    pub fn flags(mut self, flags: u8) -> Self {
        self.flags = flags;
        self
    }

    pub fn bytes(&self) -> Vec<u8> {
        let mut v = vec![self.peer_type, self.flags];
        v.extend_from_slice(&self.distinguisher.to_be_bytes());
        v.extend_from_slice(&address16(self.address));
        v.extend_from_slice(&self.asn.to_be_bytes());
        v.extend_from_slice(&self.bgp_id.octets());
        v.extend_from_slice(&self.ts_secs.to_be_bytes());
        v.extend_from_slice(&self.ts_micros.to_be_bytes());
        assert_eq!(v.len(), 42);
        v
    }
}

/// §4.2: an IPv4 address takes the last 4 of 16 bytes, "with the 12 most
/// significant bytes zero-filled".
pub fn address16(addr: IpAddr) -> [u8; 16] {
    match addr {
        IpAddr::V4(a) => {
            let mut b = [0u8; 16];
            b[12..].copy_from_slice(&a.octets());
            b
        }
        IpAddr::V6(a) => a.octets(),
    }
}

pub fn initiation(sys_descr: &str, sys_name: &str) -> Vec<u8> {
    let mut body = tlv(1, sys_descr.as_bytes());
    body.extend(tlv(2, sys_name.as_bytes()));
    bmp(INITIATION, &body)
}

/// §4.10 Peer Up: per-peer header, Local Address (16), Local Port (2),
/// Remote Port (2), sent OPEN, received OPEN, TLVs.
pub fn peer_up(
    peer: &Peer,
    local: IpAddr,
    sent_open: &[u8],
    received_open: &[u8],
    tlvs: &[u8],
) -> Vec<u8> {
    let mut body = peer.bytes();
    body.extend_from_slice(&address16(local));
    body.extend_from_slice(&179u16.to_be_bytes());
    body.extend_from_slice(&50000u16.to_be_bytes());
    body.extend_from_slice(sent_open);
    body.extend_from_slice(received_open);
    body.extend_from_slice(tlvs);
    bmp(PEER_UP, &body)
}

/// A Peer Up with plain OPENs: the router is AS 65000, the peer `peer.asn`.
pub fn simple_peer_up(peer: &Peer) -> Vec<u8> {
    peer_up(
        peer,
        "192.0.2.254".parse().unwrap(),
        &open(
            65000,
            Ipv4Addr::new(192, 0, 2, 254),
            &[four_octet_as(65000)],
        ),
        &open(
            u16::try_from(peer.asn).unwrap_or(23456),
            peer.bgp_id,
            &[four_octet_as(peer.asn)],
        ),
        &[],
    )
}

pub fn route_monitoring(peer: &Peer, update: &[u8]) -> Vec<u8> {
    let mut body = peer.bytes();
    body.extend_from_slice(update);
    bmp(ROUTE_MONITORING, &body)
}

pub fn peer_down(peer: &Peer, reason: u8, data: &[u8]) -> Vec<u8> {
    let mut body = peer.bytes();
    body.push(reason);
    body.extend_from_slice(data);
    bmp(PEER_DOWN, &body)
}

pub fn termination(reason: u16) -> Vec<u8> {
    bmp(TERMINATION, &tlv(1, &reason.to_be_bytes()))
}

// ── BGP (RFC 4271 §4) ────────────────────────────────────────────────────────

/// RFC 4271 §4.1: Marker (16 × 0xFF), Length (2), Type (1), body.
pub fn bgp(msg_type: u8, body: &[u8]) -> Vec<u8> {
    let mut v = vec![0xFF; 16];
    v.extend_from_slice(&u16::try_from(19 + body.len()).unwrap().to_be_bytes());
    v.push(msg_type);
    v.extend_from_slice(body);
    v
}

/// One capability (RFC 5492 §4): code, length, value.
pub fn capability(code: u8, value: &[u8]) -> Vec<u8> {
    let mut v = vec![code, u8::try_from(value.len()).unwrap()];
    v.extend_from_slice(value);
    v
}

/// RFC 6793 §3: capability 65, the four-octet AS.
pub fn four_octet_as(asn: u32) -> Vec<u8> {
    capability(65, &asn.to_be_bytes())
}

/// RFC 7911 §4: capability 69, tuples of AFI (2), SAFI (1), Send/Receive (1).
pub fn add_path(tuples: &[(u16, u8, u8)]) -> Vec<u8> {
    let mut value = Vec::new();
    for (afi, safi, sr) in tuples {
        value.extend_from_slice(&afi.to_be_bytes());
        value.push(*safi);
        value.push(*sr);
    }
    capability(69, &value)
}

/// RFC 4271 §4.2 OPEN with all `caps` in one Capabilities parameter (type 2).
pub fn open(my_as: u16, bgp_id: Ipv4Addr, caps: &[Vec<u8>]) -> Vec<u8> {
    let caps: Vec<u8> = caps.concat();
    let mut body = vec![4];
    body.extend_from_slice(&my_as.to_be_bytes());
    body.extend_from_slice(&90u16.to_be_bytes());
    body.extend_from_slice(&bgp_id.octets());
    if caps.is_empty() {
        body.push(0);
    } else {
        body.push(u8::try_from(caps.len() + 2).unwrap());
        body.push(2);
        body.push(u8::try_from(caps.len()).unwrap());
        body.extend_from_slice(&caps);
    }
    bgp(1, &body)
}

/// RFC 4271 §4.5 NOTIFICATION.
pub fn notification(code: u8, subcode: u8, data: &[u8]) -> Vec<u8> {
    let mut body = vec![code, subcode];
    body.extend_from_slice(data);
    bgp(3, &body)
}

/// RFC 4271 §4.3 prefix encoding: length in bits, then just enough octets.
pub fn prefix(addr: &[u8], len: u8) -> Vec<u8> {
    let mut v = vec![len];
    v.extend_from_slice(&addr[..usize::from(len.div_ceil(8))]);
    v
}

/// RFC 4271 §4.3 UPDATE: Withdrawn Routes Length (2), Withdrawn Routes,
/// Total Path Attribute Length (2), Path Attributes, NLRI.
pub fn update(withdrawn: &[u8], attrs: &[u8], nlri: &[u8]) -> Vec<u8> {
    let mut body = u16::try_from(withdrawn.len())
        .unwrap()
        .to_be_bytes()
        .to_vec();
    body.extend_from_slice(withdrawn);
    body.extend_from_slice(&u16::try_from(attrs.len()).unwrap().to_be_bytes());
    body.extend_from_slice(attrs);
    body.extend_from_slice(nlri);
    bgp(2, &body)
}

/// A path attribute: Flags, Type Code, Length (1), value (RFC 4271 §4.3).
pub fn attr(flags: u8, code: u8, value: &[u8]) -> Vec<u8> {
    let mut v = vec![flags, code, u8::try_from(value.len()).unwrap()];
    v.extend_from_slice(value);
    v
}

/// ORIGIN IGP: well-known transitive (0x40), type 1.
pub fn origin_igp() -> Vec<u8> {
    attr(0x40, 1, &[0])
}

/// AS_PATH with one AS_SEQUENCE (type 2) of four-octet ASNs.
pub fn as_path4(asns: &[u32]) -> Vec<u8> {
    let mut v = vec![2, u8::try_from(asns.len()).unwrap()];
    for a in asns {
        v.extend_from_slice(&a.to_be_bytes());
    }
    attr(0x40, 2, &v)
}

/// AS_PATH with one AS_SEQUENCE of two-octet ASNs (pre-RFC 6793 encoding).
pub fn as_path2(asns: &[u16]) -> Vec<u8> {
    let mut v = vec![2, u8::try_from(asns.len()).unwrap()];
    for a in asns {
        v.extend_from_slice(&a.to_be_bytes());
    }
    attr(0x40, 2, &v)
}

pub fn next_hop(ip: [u8; 4]) -> Vec<u8> {
    attr(0x40, 3, &ip)
}

pub fn local_pref(v: u32) -> Vec<u8> {
    attr(0x40, 5, &v.to_be_bytes())
}

/// RFC 4760 §3 MP_REACH_NLRI for IPv6 unicast: AFI 2, SAFI 1, next hop
/// length 16, next hop, a reserved octet, NLRI. Optional (0x80).
pub fn mp_reach_v6(nh: Ipv6Addr, nlri: &[u8]) -> Vec<u8> {
    let mut v = vec![0, 2, 1, 16];
    v.extend_from_slice(&nh.octets());
    v.push(0);
    v.extend_from_slice(nlri);
    attr(0x80, 14, &v)
}

/// RFC 4760 §4 MP_UNREACH_NLRI: AFI, SAFI, withdrawn routes.
pub fn mp_unreach(afi: u16, safi: u8, nlri: &[u8]) -> Vec<u8> {
    let mut v = afi.to_be_bytes().to_vec();
    v.push(safi);
    v.extend_from_slice(nlri);
    attr(0x80, 15, &v)
}

/// An IPv4 announcement of `prefixes` with AS_PATH `[asn]` and NEXT_HOP.
pub fn announce_v4(asn: u32, prefixes: &[([u8; 4], u8)]) -> Vec<u8> {
    let attrs = [origin_igp(), as_path4(&[asn]), next_hop([192, 0, 2, 9])].concat();
    let nlri: Vec<u8> = prefixes.iter().flat_map(|(a, l)| prefix(a, *l)).collect();
    update(&[], &attrs, &nlri)
}

pub fn withdraw_v4(prefixes: &[([u8; 4], u8)]) -> Vec<u8> {
    let wd: Vec<u8> = prefixes.iter().flat_map(|(a, l)| prefix(a, *l)).collect();
    update(&wd, &[], &[])
}
