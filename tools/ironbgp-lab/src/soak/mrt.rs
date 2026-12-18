//! The router's table as MRT TABLE_DUMP_V2 (RFC 6396 §4.3), which FRR's
//! bgpd writes itself (`dump bgp routes-mrt`): every route with its
//! attributes in under 100 octets, where its JSON takes over a kilobyte, so
//! 2.9 million routes can be read again and again.
//!
//! Read with the lab's own code, not `ironbgp-mrt`, so that a defect in
//! ironbgp's attribute decoding cannot sit on both sides of a comparison.

use std::collections::{BTreeSet, HashMap};
use std::io::{ErrorKind, Read};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;

use crate::judge::model::{Net, Origin, PeerRoute};

const TABLE_DUMP_V2: u16 = 13;
const PEER_INDEX_TABLE: u16 = 1;
const RIB_IPV4_UNICAST: u16 = 2;
const RIB_IPV6_UNICAST: u16 = 4;

/// A cursor over a record's octets.
struct Cur<'a>(&'a [u8]);

impl<'a> Cur<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if n > self.0.len() {
            return Err(format!("{n} octets wanted, {} left", self.0.len()));
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, String> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32, String> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
}

/// Reads every route learned from `peer`, in the file's order. A prefix held
/// from any other peer is an error: the lab's router has one. Returns the
/// number of prefixes.
///
/// # Errors
///
/// On a truncated or malformed file, or one without a peer index table.
pub fn read(
    mut from: impl Read,
    peer: Ipv4Addr,
    mut route: impl FnMut(Net, &PeerRoute),
) -> Result<usize, String> {
    let mut peers: Option<Vec<IpAddr>> = None;
    let mut known: HashMap<Vec<u8>, Arc<PeerRoute>> = HashMap::new();
    let (mut head, mut body) = ([0u8; 12], Vec::new());
    let mut n = 0;
    loop {
        match from.read_exact(&mut head[..1]) {
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => break,
            r => r.map_err(|e| e.to_string())?,
        }
        from.read_exact(&mut head[1..])
            .map_err(|e| format!("truncated record header: {e}"))?;
        let mut h = Cur(&head[4..]);
        let (kind, sub, len) = (h.u16()?, h.u16()?, h.u32()? as usize);
        body.resize(len, 0);
        from.read_exact(&mut body)
            .map_err(|e| format!("truncated record: {e}"))?;
        let mut c = Cur(&body);
        match (kind, sub) {
            (TABLE_DUMP_V2, PEER_INDEX_TABLE) => peers = Some(index(&mut c)?),
            (TABLE_DUMP_V2, RIB_IPV4_UNICAST) => {
                let peers = peers
                    .as_ref()
                    .ok_or("a route before the peer index table")?;
                let _sequence = c.u32()?;
                let plen = c.u8()?;
                let mut a = [0u8; 4];
                let octets = c.take(usize::from(plen).div_ceil(8))?;
                a.get_mut(..octets.len())
                    .ok_or_else(|| format!("prefix length {plen}"))?
                    .copy_from_slice(octets);
                let net = Net::parse(&format!("{}/{plen}", Ipv4Addr::from(a)))?;
                let entries = c.u16()?;
                for _ in 0..entries {
                    let who = peers.get(usize::from(c.u16()?)).copied();
                    let _originated = c.u32()?;
                    let len = usize::from(c.u16()?);
                    let raw = c.take(len)?;
                    if who != Some(IpAddr::V4(peer)) {
                        return Err(format!("{net}: a path from {who:?}, not {peer}"));
                    }
                    if !known.contains_key(raw) {
                        let r = attributes(raw).map_err(|e| format!("{net}: {e}"))?;
                        known.insert(raw.to_vec(), Arc::new(r));
                    }
                    route(net, &known[raw]);
                }
                if !c.0.is_empty() {
                    return Err(format!("{net}: {} octets after its paths", c.0.len()));
                }
                n += 1;
            }
            // The soak originates IPv4 only; an IPv6 route is counted by
            // the caller's comparison of the daemon's own total.
            (TABLE_DUMP_V2, RIB_IPV6_UNICAST) => {}
            other => return Err(format!("unexpected MRT record {other:?}")),
        }
    }
    if peers.is_none() {
        return Err("no peer index table: an empty or foreign file".into());
    }
    Ok(n)
}

/// RFC 6396 §4.3.1.
fn index(c: &mut Cur) -> Result<Vec<IpAddr>, String> {
    let _collector = c.u32()?;
    let view = usize::from(c.u16()?);
    c.take(view)?;
    let count = c.u16()?;
    (0..count)
        .map(|_| {
            let kind = c.u8()?;
            let _id = c.u32()?;
            let addr = if kind & 1 == 0 {
                IpAddr::from(Ipv4Addr::from(c.u32()?))
            } else {
                let b: [u8; 16] = c.take(16)?.try_into().map_err(|_| "address")?;
                IpAddr::from(b)
            };
            c.take(if kind & 2 == 0 { 2 } else { 4 })?;
            Ok(addr)
        })
        .collect()
}

/// Path attributes as TABLE_DUMP_V2 holds them: "All AS numbers in the
/// AS_PATH attribute MUST be encoded as 4-byte AS numbers" (RFC 6396
/// §4.3.4).
fn attributes(raw: &[u8]) -> Result<PeerRoute, String> {
    let mut c = Cur(raw);
    let (mut origin, mut as_path, mut next_hop) = (None, None, None);
    let (mut med, mut communities, mut large) = (None, BTreeSet::new(), BTreeSet::new());
    let mut other = Vec::new();
    while !c.0.is_empty() {
        let (flags, code) = (c.u8()?, c.u8()?);
        let len = if flags & 0x10 == 0 {
            usize::from(c.u8()?)
        } else {
            usize::from(c.u16()?)
        };
        let mut v = Cur(c.take(len)?);
        match code {
            1 => {
                origin = Some(match v.u8()? {
                    0 => Origin::Igp,
                    1 => Origin::Egp,
                    2 => Origin::Incomplete,
                    o => return Err(format!("ORIGIN {o}")),
                });
            }
            2 => as_path = Some(path(&mut v)?),
            3 => next_hop = Some(IpAddr::from(Ipv4Addr::from(v.u32()?))),
            4 => med = Some(v.u32()?),
            // LOCAL_PREF is the router's own: whether one crossed the
            // session is the route-by-route judge's question.
            5 => {
                v.u32()?;
            }
            8 => {
                while !v.0.is_empty() {
                    communities.insert(v.u32()?);
                }
            }
            32 => {
                while !v.0.is_empty() {
                    large.insert([v.u32()?, v.u32()?, v.u32()?]);
                }
            }
            c => {
                other.push(format!("attribute {c}"));
                v.0 = &[];
            }
        }
        if !v.0.is_empty() {
            return Err(format!("attribute {code}: {} octets too many", v.0.len()));
        }
    }
    Ok(PeerRoute {
        origin: origin.ok_or("no ORIGIN")?,
        as_path: as_path.ok_or("no AS_PATH")?,
        next_hop: next_hop.ok_or("no NEXT_HOP")?,
        med,
        local_pref: None,
        communities,
        large,
        other,
    })
}

/// AS_PATH as text, an AS_SET in braces, as `PeerRoute::as_path` has it.
fn path(v: &mut Cur) -> Result<String, String> {
    let mut out = Vec::new();
    while !v.0.is_empty() {
        let (kind, n) = (v.u8()?, v.u8()?);
        let ases = (0..n)
            .map(|_| v.u32().map(|a| a.to_string()))
            .collect::<Result<Vec<_>, _>>()?;
        out.push(match kind {
            2 => ases.join(" "),
            1 => format!("{{{}}}", ases.join(",")),
            k => return Err(format!("AS_PATH segment type {k}")),
        });
    }
    Ok(out.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(sub: u16, body: &[u8]) -> Vec<u8> {
        let mut r = vec![0, 0, 0, 9, 0, 13];
        r.extend(sub.to_be_bytes());
        r.extend(u32::try_from(body.len()).unwrap().to_be_bytes());
        r.extend(body);
        r
    }

    /// A peer index with 198.51.100.2 (AS 64496, 4-octet) and one /32 from
    /// it, written out octet by octet from RFC 6396 §4.3 and RFC 4271 §4.3.
    fn file() -> Vec<u8> {
        let mut f = record(
            1,
            &[
                198, 51, 100, 1, 0, 0, 0, 1, // collector, no view name, one peer
                2, 198, 51, 100, 2, 198, 51, 100, 2, 0, 0, 0xfb, 0xf0,
            ],
        );
        let attrs = [
            0x40, 1, 1, 2, // ORIGIN INCOMPLETE
            0x40, 2, 6, 2, 1, 0, 0, 0xfb, 0xf0, // AS_PATH 64496
            0x40, 3, 4, 198, 51, 100, 2, // NEXT_HOP
            0xc0, 8, 4, 0xfb, 0xf0, 2, 0x9a, // 64496:666
        ];
        let mut b = vec![0, 0, 0, 0, 32, 100, 64, 0, 7, 0, 1, 0, 0, 0, 0, 0, 9, 0];
        b.push(u8::try_from(attrs.len()).unwrap());
        b.extend(attrs);
        f.extend(record(2, &b));
        f
    }

    const PEER: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 2);

    #[test]
    fn a_route_is_read_with_its_attributes() {
        let mut got = Vec::new();
        assert_eq!(
            read(&file()[..], PEER, |n, r| got.push((n, r.clone()))),
            Ok(1)
        );
        assert_eq!(got[0].0.to_string(), "100.64.0.7/32");
        let r = &got[0].1;
        assert_eq!(r.origin, Origin::Incomplete);
        assert_eq!(r.as_path, "64496");
        assert_eq!(r.next_hop, IpAddr::V4(PEER));
        assert_eq!(r.communities, [64496 * 65536 + 666].into());
        assert!(r.med.is_none() && r.large.is_empty() && r.other.is_empty());
    }

    #[test]
    fn a_truncated_empty_or_foreign_table_is_an_error() {
        let f = file();
        for cut in 1..f.len() {
            let r = read(&f[..cut], PEER, |_, _| {});
            // Cut between the two records it is a whole, empty table.
            assert_eq!(r.is_ok(), cut == 12 + 21, "cut at {cut}: {r:?}");
        }
        assert!(read(&[][..], PEER, |_, _| {}).is_err());
        assert!(read(&f[..], Ipv4Addr::new(198, 51, 100, 9), |_, _| {}).is_err());
    }
}
