//! What Cisco XRd holds, read from its BMP stream: the Loc-RIB (RFC 9069)
//! as the router's selected table, and the pre-policy Adj-RIB-In (RFC 7854)
//! as what it received from the speaker.
//!
//! This module reads only BMP's own framing, from RFC 7854 §4.1 (common
//! header) and §4.2 (per-peer header), and RFC 9069 §4.1 (peer type 3).
//! The BGP UPDATE inside each Route Monitoring message is decoded by
//! tshark, the same independent decoder that reads the session
//! (`wire.rs`): [`bgp_pcap`] writes each encapsulated PDU into a pcap of
//! its own, one message per frame, and [`fold`] maps tshark's answer back
//! to the BMP message it came from by frame order.
//!
//! RFC 7854 §4.6: "Following the common BMP header and per-peer header is
//! a BGP Update PDU." §5: "Pre-policy routes MUST have their L flag clear
//! in the BMP header". RFC 9069 §5.1: Loc-RIB messages carry "Peer Type:
//! Set to 3 to indicate Loc-RIB Instance Peer" and a zero-filled peer
//! address. §4.9 (Peer Down): "This message is used to indicate that a
//! peering session was terminated", after which that peer's Adj-RIB-In is
//! gone; Loc-RIB changes that follow come as Route Monitoring of their own.

use std::collections::BTreeMap;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use super::model::{Net, PeerRoute, SPEAKER_V4};
use super::wire::{Capture, Kind};

/// Message types, RFC 7854 §4.1.
pub const ROUTE_MONITORING: u8 = 0;
pub const PEER_DOWN: u8 = 2;
pub const PEER_UP: u8 = 3;
pub const INITIATION: u8 = 4;
pub const TERMINATION: u8 = 5;

/// RFC 9069 §4.1.
pub const PEER_TYPE_LOC_RIB: u8 = 3;

/// Which table a message describes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum View {
    /// Peer type 3 (RFC 9069).
    LocRib,
    /// Peer type 0, L flag clear: the peer's Adj-RIB-In before policy.
    PrePolicy(IpAddr),
    /// Peer type 0, L flag set.
    PostPolicy(IpAddr),
    /// Any other peer type (RD or local instance): not this lab's.
    Other(u8),
}

/// One BMP message, framed.
#[derive(Clone, Debug)]
pub struct Message {
    pub kind: u8,
    /// None for Initiation and Termination, which have no per-peer header.
    pub view: Option<View>,
    /// The BGP PDU of a Route Monitoring message.
    pub pdu: Option<Vec<u8>>,
}

/// Splits a BMP byte stream (one TCP connection) into messages.
/// Returns the messages and the length of an incomplete tail, which a
/// stream cut mid-message leaves.
///
/// # Errors
///
/// A version other than 3 or a length too short for its type: the rest of
/// the stream cannot be framed.
pub fn split(bytes: &[u8]) -> Result<(Vec<Message>, usize), String> {
    let mut out = Vec::new();
    let mut at = 0;
    while bytes.len() - at >= 6 {
        let version = bytes[at];
        if version != 3 {
            return Err(format!("BMP version {version} at byte {at}"));
        }
        let len = u32::from_be_bytes([bytes[at + 1], bytes[at + 2], bytes[at + 3], bytes[at + 4]])
            as usize;
        let kind = bytes[at + 5];
        if len < 6 {
            return Err(format!("BMP length {len} at byte {at}"));
        }
        if bytes.len() - at < len {
            break;
        }
        let body = &bytes[at + 6..at + len];
        let msg = match kind {
            INITIATION | TERMINATION => Message {
                kind,
                view: None,
                pdu: None,
            },
            _ => {
                // RFC 7854 §4.2: 1 + 1 + 8 + 16 + 4 + 4 + 4 + 4 = 42 bytes.
                if body.len() < 42 {
                    return Err(format!(
                        "BMP type {kind} at byte {at}: {} bytes, no per-peer header",
                        body.len()
                    ));
                }
                let peer_type = body[0];
                let flags = body[1];
                let addr: [u8; 16] = body[10..26].try_into().map_err(|_| "peer address")?;
                // The V flag (bit 0, the most significant): an IPv6 peer.
                let peer = if flags & 0x80 != 0 {
                    IpAddr::V6(Ipv6Addr::from(addr))
                } else {
                    IpAddr::V4(Ipv4Addr::new(addr[12], addr[13], addr[14], addr[15]))
                };
                let view = match peer_type {
                    PEER_TYPE_LOC_RIB => View::LocRib,
                    // The L flag (bit 1): post-policy.
                    0 if flags & 0x40 != 0 => View::PostPolicy(peer),
                    0 => View::PrePolicy(peer),
                    t => View::Other(t),
                };
                let pdu = (kind == ROUTE_MONITORING).then(|| body[42..].to_vec());
                Message {
                    kind,
                    view: Some(view),
                    pdu,
                }
            }
        };
        out.push(msg);
        at += len;
    }
    Ok((out, bytes.len() - at))
}

/// The pcap's frame time for message `i`: frames are numbered by time so
/// that tshark's answer maps back to its message.
pub const T0: u32 = 1_000_000_000;

/// Writes every Route Monitoring PDU of `msgs` as one TCP segment from the
/// speaker's address to port 179, frame time `T0 + i` for message `i`.
/// tshark then decodes it as a BGP message (`wire::decode`).
///
/// # Errors
///
/// I/O errors, or a PDU larger than one IPv4 packet holds.
pub fn bgp_pcap(msgs: &[Message], out: &mut impl Write) -> Result<usize, String> {
    let io = |err: std::io::Error| err.to_string();
    // pcap global header: magic, v2.4, zone 0, sigfigs 0, snaplen, Ethernet.
    let mut head = Vec::with_capacity(24);
    head.extend_from_slice(&0xa1b2_c3d4u32.to_le_bytes());
    head.extend_from_slice(&2u16.to_le_bytes());
    head.extend_from_slice(&4u16.to_le_bytes());
    head.extend_from_slice(&0i32.to_le_bytes());
    head.extend_from_slice(&0u32.to_le_bytes());
    head.extend_from_slice(&262_144u32.to_le_bytes());
    head.extend_from_slice(&1u32.to_le_bytes());
    out.write_all(&head).map_err(io)?;
    let mut seq: BTreeMap<u16, u32> = BTreeMap::new();
    let mut n = 0;
    for (i, m) in msgs.iter().enumerate() {
        let Some(pdu) = &m.pdu else { continue };
        // One TCP stream per view, so that a message is never read as the
        // continuation of another view's.
        let port = match m.view {
            Some(View::LocRib) => 40_003,
            Some(View::PrePolicy(_)) => 40_000,
            Some(View::PostPolicy(_)) => 40_001,
            _ => 40_009,
        };
        let total = 20 + 20 + pdu.len();
        let total16 = u16::try_from(total)
            .map_err(|_| format!("BMP message {i}: a {} byte PDU", pdu.len()))?;
        let s = seq.entry(port).or_insert(1);
        let mut f = Vec::with_capacity(14 + total);
        // Ethernet: zero MACs, IPv4.
        f.extend_from_slice(&[0; 12]);
        f.extend_from_slice(&0x0800u16.to_be_bytes());
        // IPv4 header, no options; checksums are not checked by tshark.
        f.extend_from_slice(&[0x45, 0]);
        f.extend_from_slice(&total16.to_be_bytes());
        f.extend_from_slice(&[0, 0, 0x40, 0, 64, 6, 0, 0]);
        f.extend_from_slice(&SPEAKER_V4.octets());
        f.extend_from_slice(&[198, 51, 100, 1]);
        // TCP: PSH+ACK, a 20-byte header.
        f.extend_from_slice(&port.to_be_bytes());
        f.extend_from_slice(&179u16.to_be_bytes());
        f.extend_from_slice(&s.to_be_bytes());
        f.extend_from_slice(&1u32.to_be_bytes());
        f.extend_from_slice(&[0x50, 0x18, 0xff, 0xff, 0, 0, 0, 0]);
        f.extend_from_slice(pdu);
        *s = s.wrapping_add(u32::try_from(pdu.len()).map_err(|e| e.to_string())?);
        let ts = T0 + u32::try_from(i).map_err(|e| e.to_string())?;
        let len = u32::try_from(f.len()).map_err(|e| e.to_string())?;
        let mut r = Vec::with_capacity(16);
        r.extend_from_slice(&ts.to_le_bytes());
        r.extend_from_slice(&0u32.to_le_bytes());
        r.extend_from_slice(&len.to_le_bytes());
        r.extend_from_slice(&len.to_le_bytes());
        out.write_all(&r).map_err(io)?;
        out.write_all(&f).map_err(io)?;
        n += 1;
    }
    Ok(n)
}

/// The tables a BMP stream describes, at its end.
#[derive(Debug, Default)]
pub struct Tables {
    /// Loc-RIB (peer type 3).
    pub loc_rib: BTreeMap<Net, PeerRoute>,
    /// The speaker's pre-policy Adj-RIB-In.
    pub pre_policy: BTreeMap<Net, PeerRoute>,
    /// End-of-RIB markers seen (an UPDATE with nothing in it, RFC 4724 §2),
    /// per view.
    pub end_of_rib: BTreeMap<String, usize>,
    pub peer_up: usize,
    pub peer_down: usize,
    pub route_monitoring: usize,
    /// What could not be read; any is a harness failure.
    pub problems: Vec<String>,
}

/// Folds `msgs` in order, with each Route Monitoring PDU as tshark decoded
/// it (`decoded`, from the pcap [`bgp_pcap`] wrote). Last change wins, per
/// view and prefix (RFC 7854 §5: "When a change occurs to a route ... the
/// router must update the monitoring station with the new attribute").
#[must_use]
pub fn fold(msgs: &[Message], decoded: &Capture) -> Tables {
    let mut t = Tables::default();
    let mut by_index: BTreeMap<usize, Vec<&Kind>> = BTreeMap::new();
    for m in &decoded.msgs {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let i = (m.t - f64::from(T0)).round() as usize;
        by_index.entry(i).or_default().push(&m.kind);
    }
    t.problems.extend(decoded.problems.iter().take(10).cloned());
    // tshark leaves a PDU longer than 4,096 octets undecoded (`wire.rs`);
    // this view does not split them, so one is a problem, not a gap.
    t.problems
        .extend(decoded.oversized.iter().take(10).map(|o| {
            format!(
                "a {}-octet Route Monitoring PDU (frame {}) tshark did not decode",
                o.length, o.frame
            )
        }));
    for (i, m) in msgs.iter().enumerate() {
        match (m.kind, m.view) {
            (PEER_UP, _) => t.peer_up += 1,
            (PEER_DOWN, Some(View::PrePolicy(p) | View::PostPolicy(p))) => {
                t.peer_down += 1;
                if p == IpAddr::V4(SPEAKER_V4) {
                    t.pre_policy.clear();
                }
            }
            (PEER_DOWN, _) => t.peer_down += 1,
            (ROUTE_MONITORING, Some(view)) => {
                t.route_monitoring += 1;
                let table = match view {
                    View::LocRib => &mut t.loc_rib,
                    View::PrePolicy(p) if p == IpAddr::V4(SPEAKER_V4) => &mut t.pre_policy,
                    _ => continue,
                };
                let kinds = by_index.remove(&i).unwrap_or_default();
                if kinds.len() != 1 {
                    t.problems.push(format!(
                        "BMP message {i}: tshark decoded {} BGP messages",
                        kinds.len()
                    ));
                    continue;
                }
                match kinds[0] {
                    Kind::Update {
                        withdrawn,
                        announced,
                    } => {
                        if withdrawn.is_empty() && announced.is_empty() {
                            *t.end_of_rib.entry(format!("{view:?}")).or_default() += 1;
                        }
                        for p in withdrawn {
                            table.remove(p);
                        }
                        for (p, r) in announced {
                            let mut r = (**r).clone();
                            // The router's own LOCAL_PREF is in its tables
                            // (Loc-RIB always has one); whether one came over
                            // the wire is judged from the session capture.
                            r.local_pref = None;
                            table.insert(*p, r);
                        }
                    }
                    // RFC 7854 §3.3: the router marks the end of each
                    // peer's initial dump with End-of-RIB. It changes no
                    // route.
                    Kind::EndOfRib(_) => {}
                    other => t.problems.push(format!(
                        "BMP message {i}: Route Monitoring carries {other:?}"
                    )),
                }
            }
            _ => {}
        }
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A BMP message, built by hand from RFC 7854 §4.1 and §4.2.
    fn bmp(kind: u8, peer_type: u8, flags: u8, peer: [u8; 4], body: &[u8]) -> Vec<u8> {
        let mut m = vec![3, 0, 0, 0, 0, kind];
        if kind != INITIATION && kind != TERMINATION {
            m.push(peer_type);
            m.push(flags);
            m.extend_from_slice(&[0; 8]);
            m.extend_from_slice(&[0; 12]);
            m.extend_from_slice(&peer);
            m.extend_from_slice(&64496u32.to_be_bytes());
            m.extend_from_slice(&peer);
            m.extend_from_slice(&[0; 8]);
        }
        m.extend_from_slice(body);
        let len = u32::try_from(m.len()).unwrap().to_be_bytes();
        m[1..5].copy_from_slice(&len);
        m
    }

    #[test]
    fn framing_follows_rfc_7854_and_9069() {
        let mut s = bmp(INITIATION, 0, 0, [0; 4], &[0, 1, 0, 0]);
        s.extend(bmp(ROUTE_MONITORING, 0, 0, [198, 51, 100, 2], b"pre"));
        s.extend(bmp(ROUTE_MONITORING, 0, 0x40, [198, 51, 100, 2], b"post"));
        s.extend(bmp(ROUTE_MONITORING, 3, 0, [0; 4], b"loc"));
        s.extend(bmp(PEER_DOWN, 0, 0, [198, 51, 100, 2], &[2, 0, 0]));
        let cut = bmp(ROUTE_MONITORING, 3, 0, [0; 4], b"cut");
        s.extend(&cut[..cut.len() - 1]);
        let (m, tail) = split(&s).unwrap();
        assert_eq!(tail, cut.len() - 1);
        assert_eq!(m.len(), 5);
        let peer = IpAddr::V4(SPEAKER_V4);
        assert_eq!(m[0].view, None);
        assert_eq!(m[1].view, Some(View::PrePolicy(peer)));
        assert_eq!(m[1].pdu.as_deref(), Some(&b"pre"[..]));
        assert_eq!(m[2].view, Some(View::PostPolicy(peer)));
        assert_eq!(m[3].view, Some(View::LocRib));
        assert_eq!(m[3].pdu.as_deref(), Some(&b"loc"[..]));
        assert_eq!((m[4].kind, m[4].pdu.as_ref()), (PEER_DOWN, None));
        // A version other than 3 cannot be framed.
        let mut bad = bmp(ROUTE_MONITORING, 3, 0, [0; 4], b"x");
        bad[0] = 2;
        assert!(split(&bad).is_err());
        // An IPv6 peer (V flag).
        let mut v6 = bmp(ROUTE_MONITORING, 0, 0x80, [0; 4], b"");
        v6[6 + 10] = 0x20;
        let (m, _) = split(&v6).unwrap();
        assert!(matches!(m[0].view, Some(View::PrePolicy(IpAddr::V6(_)))));
    }

    #[test]
    fn pcap_has_one_frame_per_route_monitoring_message() {
        let mut s = bmp(INITIATION, 0, 0, [0; 4], &[]);
        s.extend(bmp(ROUTE_MONITORING, 3, 0, [0; 4], &[0xff; 23]));
        s.extend(bmp(PEER_UP, 0, 0, [198, 51, 100, 2], &[]));
        s.extend(bmp(ROUTE_MONITORING, 0, 0, [198, 51, 100, 2], &[0xff; 23]));
        let (m, _) = split(&s).unwrap();
        let mut out = Vec::new();
        assert_eq!(bgp_pcap(&m, &mut out).unwrap(), 2);
        // Global header, then two records of 16 + 14 + 20 + 20 + 23 bytes.
        assert_eq!(out.len(), 24 + 2 * (16 + 77));
        // The first record's time is message 1's: T0 + 1.
        assert_eq!(u32::from_le_bytes(out[24..28].try_into().unwrap()), T0 + 1);
        assert_eq!(
            u32::from_le_bytes(out[24 + 93..24 + 97].try_into().unwrap()),
            T0 + 3
        );
    }

    fn route(hop: &str, community: u32) -> std::sync::Arc<PeerRoute> {
        std::sync::Arc::new(PeerRoute {
            origin: crate::judge::model::Origin::Igp,
            as_path: "64496".into(),
            next_hop: hop.parse().unwrap(),
            med: None,
            local_pref: Some(100),
            communities: [community].into_iter().collect(),
            large: std::collections::BTreeSet::new(),
            other: Vec::new(),
        })
    }

    fn decoded(i: u32, withdrawn: &[&str], announced: &[(&str, u32)]) -> crate::judge::wire::Msg {
        crate::judge::wire::Msg {
            t: f64::from(T0) + f64::from(i),
            stream: 0,
            from_speaker: true,
            kind: Kind::Update {
                withdrawn: withdrawn.iter().map(|p| Net::parse(p).unwrap()).collect(),
                announced: announced
                    .iter()
                    .map(|(p, c)| (Net::parse(p).unwrap(), route("198.51.100.2", *c)))
                    .collect(),
            },
        }
    }

    #[test]
    fn fold_is_last_change_wins_per_view() {
        let speaker = [198, 51, 100, 2];
        let mut s = bmp(INITIATION, 0, 0, [0; 4], &[]);
        s.extend(bmp(PEER_UP, 0, 0, speaker, &[])); // 1
        s.extend(bmp(ROUTE_MONITORING, 0, 0, speaker, b"u")); // 2 pre: a, refused r
        s.extend(bmp(ROUTE_MONITORING, 3, 0, [0; 4], b"u")); // 3 loc: a
        s.extend(bmp(ROUTE_MONITORING, 3, 0, [0; 4], b"u")); // 4 loc: a changed, b
        s.extend(bmp(ROUTE_MONITORING, 3, 0, [0; 4], b"u")); // 5 loc: b withdrawn
        s.extend(bmp(ROUTE_MONITORING, 3, 0, [0; 4], b"u")); // 6 loc: End-of-RIB
        s.extend(bmp(ROUTE_MONITORING, 0, 0x40, speaker, b"u")); // 7 post: ignored
        let (m, _) = split(&s).unwrap();
        let cap = Capture {
            msgs: vec![
                decoded(2, &[], &[("198.18.0.1/32", 1), ("198.18.255.1/32", 1)]),
                decoded(3, &[], &[("198.18.0.1/32", 1)]),
                decoded(4, &[], &[("198.18.0.1/32", 2), ("198.18.0.2/32", 1)]),
                decoded(5, &["198.18.0.2/32"], &[]),
                decoded(6, &[], &[]),
                decoded(7, &[], &[("198.18.0.9/32", 1)]),
            ],
            ..Capture::default()
        };
        let t = fold(&m, &cap);
        assert!(t.problems.is_empty(), "{:?}", t.problems);
        let a = Net::parse("198.18.0.1/32").unwrap();
        assert_eq!(t.loc_rib.keys().copied().collect::<Vec<_>>(), vec![a]);
        // The last change: community 2; the router's own LOCAL_PREF dropped.
        assert!(t.loc_rib[&a].communities.contains(&2));
        assert_eq!(t.loc_rib[&a].local_pref, None);
        assert_eq!(t.pre_policy.len(), 2);
        assert_eq!(t.end_of_rib.get("LocRib"), Some(&1));
        assert_eq!((t.peer_up, t.route_monitoring), (1, 6));

        // A Peer Down empties the speaker's pre-policy table, not Loc-RIB.
        let mut s2 = s.clone();
        s2.extend(bmp(PEER_DOWN, 0, 0, speaker, &[2, 0, 0])); // 8
        let (m2, _) = split(&s2).unwrap();
        let t2 = fold(&m2, &cap);
        assert!(t2.pre_policy.is_empty());
        assert_eq!(t2.loc_rib.len(), 1);

        // A Route Monitoring message tshark did not decode is a problem,
        // never an empty update.
        let mut msgs = cap.msgs.clone();
        msgs.remove(1);
        let short = Capture {
            msgs,
            ..Capture::default()
        };
        assert!(!fold(&m, &short).problems.is_empty());
    }

    /// A stream XRd vRouter 25.2.21 sent in the lab, and tshark 4.6's
    /// decoding of its PDUs (made as `router.rs` makes it). What the lab
    /// did, in order: originated 198.18.0.1/32, 198.18.255.1/32 (refused
    /// by XR's policy) and 2001:db8:1::/48; reset the BMP session (Loc-RIB
    /// and post-policy dump); withdrew 198.18.0.1/32; originated
    /// 198.18.0.2/32 with a community and the large community 64496:1:2;
    /// switched XR to pre-policy monitoring. So Loc-RIB must end with
    /// 198.18.0.2/32 and 2001:db8:1::/48, and pre-policy hold those and the
    /// refused route too.
    #[test]
    fn a_real_xrd_stream_folds_to_what_the_lab_did() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let raw = std::fs::read(dir.join("judge-xrd-bmp.raw")).unwrap();
        let (msgs, tail) = split(&raw).unwrap();
        assert_eq!(tail, 0);
        // Loc-RIB messages are peer type 3 (RFC 9069 section 5.1).
        assert!(msgs.iter().any(|m| m.view == Some(View::LocRib)));
        let json = std::fs::File::open(dir.join("judge-xrd-bmp-tshark.json")).unwrap();
        let cap = crate::judge::wire::decode(json).unwrap();
        let t = fold(&msgs, &cap);
        assert!(t.problems.is_empty(), "{:?}", t.problems);
        let n = |p: &str| Net::parse(p).unwrap();
        let loc: Vec<Net> = t.loc_rib.keys().copied().collect();
        assert_eq!(loc, vec![n("198.18.0.2/32"), n("2001:db8:1::/48")]);
        let r = &t.loc_rib[&n("198.18.0.2/32")];
        assert_eq!(r.next_hop.to_string(), "198.51.100.2");
        assert_eq!(r.as_path, "64496");
        assert_eq!(
            r.communities.iter().copied().collect::<Vec<_>>(),
            vec![4_226_809_498]
        );
        assert_eq!(
            r.large.iter().copied().collect::<Vec<_>>(),
            vec![[64496, 1, 2]]
        );
        assert!(r.other.is_empty(), "{:?}", r.other);
        assert_eq!(
            t.loc_rib[&n("2001:db8:1::/48")].next_hop.to_string(),
            "2001:db8:100::2"
        );
        let pre: Vec<Net> = t.pre_policy.keys().copied().collect();
        assert_eq!(
            pre,
            vec![
                n("198.18.0.2/32"),
                n("198.18.255.1/32"),
                n("2001:db8:1::/48")
            ]
        );
        // The initial Loc-RIB dump ended with End-of-RIB markers.
        assert!(t.end_of_rib.get("LocRib").copied().unwrap_or(0) >= 1);
    }
}
