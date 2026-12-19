//! The session as captured at the router's interface, read as a stream.
//!
//! The route-by-route judge decodes its captures with tshark, which takes
//! kilobytes of JSON per route: too much for a day of changes and dozens of
//! full tables. This reader needs three things only: when each IPv4 prefix
//! was announced or withdrawn, what ended or restarted the connection, and
//! the capture's own once-a-second mark. It frames messages as
//! `judge::wire::delivered` does, which a test holds it to, but in bounded
//! memory.

use std::collections::{BTreeMap, HashMap};
use std::io::{ErrorKind, Read};
use std::net::Ipv4Addr;

use crate::judge::model::SPEAKER_V4;

/// The UDP port of the capture's mark (`lab/soak/hosts/heartbeat.py`).
pub const MARK_PORT: u16 = 9009;

/// Something seen on the link, at the host's time.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// The speaker announced or withdrew an IPv4 prefix; the time is when the
    /// last octet of its UPDATE arrived.
    Route {
        t: f64,
        addr: Ipv4Addr,
        len: u8,
        announce: bool,
    },
    /// A BGP connection began, ended, or carried an OPEN or a NOTIFICATION.
    Session { t: f64, what: String },
    /// The mark sent at `sent`.
    Mark { t: f64, sent: f64 },
}

/// One side of one TCP connection.
#[derive(Default)]
struct Side {
    next: Option<u32>,
    /// In-order octets not yet framed.
    buf: Vec<u8>,
    /// Segments after a hole, by distance from `next`.
    ahead: BTreeMap<u32, Vec<u8>>,
}

impl Side {
    /// Adds a segment; the octets that became readable are in `buf`.
    fn segment(&mut self, seq: u32, data: &[u8]) {
        let next = *self.next.get_or_insert(seq);
        #[allow(clippy::cast_possible_wrap)]
        let ahead = seq.wrapping_sub(next) as i32;
        if ahead > 0 {
            self.ahead.insert(seq, data.to_vec());
            return;
        }
        // Sent again, whole or in part: the new octets only.
        let old = ahead.unsigned_abs() as usize;
        if old < data.len() {
            self.buf.extend_from_slice(&data[old..]);
            self.next = Some(seq.wrapping_add(u32::try_from(data.len()).unwrap_or(0)));
            let joined: Vec<u32> = self.ahead.keys().copied().collect();
            for s in joined {
                let next = self.next.unwrap_or(0);
                #[allow(clippy::cast_possible_wrap)]
                if s.wrapping_sub(next) as i32 <= 0
                    && let Some(d) = self.ahead.remove(&s)
                {
                    self.segment(s, &d);
                }
            }
        }
    }

    /// The next whole message, its marker and length checked (RFC 4271 §4.1).
    fn message(&mut self) -> Result<Option<Vec<u8>>, String> {
        if self.buf.len() < 19 {
            return Ok(None);
        }
        if self.buf[..16] != [0xff; 16] {
            return Err("no BGP message where one must start".into());
        }
        let len = usize::from(u16::from_be_bytes([self.buf[16], self.buf[17]]));
        if len < 19 {
            return Err(format!("a message of {len} octets"));
        }
        if self.buf.len() < len {
            return Ok(None);
        }
        Ok(Some(self.buf.drain(..len).collect()))
    }
}

/// What one side left unread: octets after a hole, or part of a message.
fn unread((src, sp, _, dp): &Conn, side: &Side) -> Option<String> {
    let what = if !side.ahead.is_empty() {
        "octets missing from the capture"
    } else if !side.buf.is_empty() {
        "a message without its end"
    } else {
        return None;
    };
    Some(format!("{src}:{sp} to port {dp}: {what}"))
}

/// What the capture showed of itself.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stats {
    pub packets: u64,
    pub octets: u64,
    /// Lost packets, undecodable messages: each makes the record incomplete.
    pub problems: Vec<String>,
}

type Conn = (Ipv4Addr, u16, Ipv4Addr, u16);

/// Reads a capture, giving each event to `on` in the order captured.
///
/// # Errors
///
/// When it is not a pcap of Ethernet frames, or ends inside a packet.
pub fn read(mut from: impl Read, mut on: impl FnMut(Event)) -> Result<Stats, String> {
    let mut head = [0u8; 24];
    from.read_exact(&mut head)
        .map_err(|e| format!("pcap header: {e}"))?;
    let word = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let unit = match word(&head) {
        0xa1b2_c3d4 => 1e-6,
        0xa1b2_3c4d => 1e-9,
        m => return Err(format!("pcap magic {m:#x}")),
    };
    if word(&head[20..]) != 1 {
        return Err(format!("link type {}, not Ethernet", word(&head[20..])));
    }
    let mut stats = Stats::default();
    let mut sides: HashMap<Conn, Side> = HashMap::new();
    let (mut rec, mut pkt) = ([0u8; 16], Vec::new());
    loop {
        match from.read_exact(&mut rec[..1]) {
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => break,
            r => r.map_err(|e| e.to_string())?,
        }
        from.read_exact(&mut rec[1..])
            .map_err(|e| format!("the capture ends inside a packet: {e}"))?;
        let t = f64::from(word(&rec)) + f64::from(word(&rec[4..])) * unit;
        let (kept, len) = (word(&rec[8..]), word(&rec[12..]));
        pkt.resize(kept as usize, 0);
        from.read_exact(&mut pkt)
            .map_err(|e| format!("the capture ends inside a packet: {e}"))?;
        stats.packets += 1;
        stats.octets += 16 + u64::from(kept);
        if kept < len {
            stats.problems.push(format!("a packet cut at {t:.6}"));
        }
        packet(t, &pkt, &mut sides, &mut on, &mut stats.problems);
    }
    let left = sides.iter().filter_map(|(conn, side)| unread(conn, side));
    stats.problems.extend(left);
    Ok(stats)
}

fn packet(
    t: f64,
    p: &[u8],
    sides: &mut HashMap<Conn, Side>,
    on: &mut impl FnMut(Event),
    problems: &mut Vec<String>,
) {
    // Ethernet without a tag, IPv4: all the capture's filter lets through.
    if p.len() < 34 || p[12..14] != [8, 0] {
        return;
    }
    let ihl = usize::from(p[14] & 15) * 4;
    let total = usize::from(u16::from_be_bytes([p[16], p[17]]));
    // A segment over 64 KiB (TSO on a veth) has a total length of 0.
    let end = if total == 0 {
        p.len()
    } else {
        p.len().min(14 + total)
    };
    let (src, dst) = (
        Ipv4Addr::new(p[26], p[27], p[28], p[29]),
        Ipv4Addr::new(p[30], p[31], p[32], p[33]),
    );
    let Some(l4) = p.get(14 + ihl..end) else {
        return;
    };
    let port = |i: usize| u16::from_be_bytes([l4[i], l4[i + 1]]);
    match p[23] {
        17 if l4.len() >= 8 && port(2) == MARK_PORT => {
            match std::str::from_utf8(&l4[8..])
                .ok()
                .and_then(|s| s.trim().parse().ok())
            {
                Some(sent) => on(Event::Mark { t, sent }),
                None => problems.push(format!("an unreadable mark at {t:.6}")),
            }
        }
        6 if l4.len() >= 20 && (port(0) == 179 || port(2) == 179) => {
            let seq = u32::from_be_bytes([l4[4], l4[5], l4[6], l4[7]]);
            let (offset, flags) = (usize::from(l4[12] >> 4) * 4, l4[13]);
            for (bit, name) in [(2, "SYN"), (1, "FIN"), (4, "RST")] {
                if flags & bit != 0 {
                    on(Event::Session {
                        t,
                        what: format!("{name} from {src}"),
                    });
                }
            }
            let conn = (src, port(0), dst, port(2));
            if flags & 2 != 0 {
                let fresh = Side {
                    next: Some(seq.wrapping_add(1)),
                    ..Side::default()
                };
                let old = sides.insert(conn, fresh);
                problems.extend(old.and_then(|side| unread(&conn, &side)));
                return;
            }
            let data = l4.get(offset..).unwrap_or(&[]);
            if data.is_empty() {
                return;
            }
            let side = sides.entry(conn).or_default();
            side.segment(seq, data);
            loop {
                match side.message() {
                    Ok(None) => break,
                    Ok(Some(m)) => {
                        if let Err(e) = message(t, src, &m, on) {
                            problems.push(format!("from {src} at {t:.6}: {e}"));
                        }
                    }
                    Err(e) => {
                        problems.push(format!("from {src} at {t:.6}: {e}"));
                        side.buf.clear();
                        break;
                    }
                }
            }
        }
        _ => {}
    }
}

fn message(t: f64, src: Ipv4Addr, m: &[u8], on: &mut impl FnMut(Event)) -> Result<(), String> {
    match m[18] {
        1 => on(Event::Session {
            t,
            what: format!("OPEN from {src}"),
        }),
        3 => on(Event::Session {
            t,
            what: format!(
                "NOTIFICATION {}/{} from {src}",
                m.get(19).copied().unwrap_or(0),
                m.get(20).copied().unwrap_or(0)
            ),
        }),
        2 if src == SPEAKER_V4 => {
            let field = |at: usize| -> Result<(usize, usize), String> {
                let b = m.get(at..at + 2).ok_or("an UPDATE cut short")?;
                let end = at + 2 + usize::from(u16::from_be_bytes([b[0], b[1]]));
                if end > m.len() {
                    return Err("an UPDATE's field runs past it".into());
                }
                Ok((at + 2, end))
            };
            let (w, w_end) = field(19)?;
            let (_, a_end) = field(w_end)?;
            for (announce, mut b) in [(false, &m[w..w_end]), (true, &m[a_end..])] {
                while let Some((&len, rest)) = b.split_first() {
                    let n = usize::from(len).div_ceil(8);
                    if len > 32 || n > rest.len() {
                        return Err(format!("a prefix of length {len}"));
                    }
                    let mut a = [0u8; 4];
                    a[..n].copy_from_slice(&rest[..n]);
                    on(Event::Route {
                        t,
                        addr: a.into(),
                        len,
                        announce,
                    });
                    b = &rest[n..];
                }
            }
        }
        2 | 4 | 5 => {}
        k => return Err(format!("message type {k}")),
    }
    Ok(())
}

/// Building captures for the tests of this module and of the judge.
#[cfg(test)]
pub(crate) mod build {
    use super::{MARK_PORT, SPEAKER_V4};
    use std::net::Ipv4Addr;

    pub const ROUTER: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 1);

    pub fn header() -> Vec<u8> {
        let mut h = 0xa1b2_c3d4u32.to_le_bytes().to_vec();
        h.extend([2, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 0, 1, 0, 0, 0]);
        h
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn frame(t: f64, src: Ipv4Addr, dst: Ipv4Addr, proto: u8, l4: &[u8]) -> Vec<u8> {
        let mut p = vec![0; 12];
        p.extend([8, 0, 0x45, 0]);
        p.extend(u16::try_from(20 + l4.len()).unwrap().to_be_bytes());
        p.extend([0, 0, 0, 0, 64, proto, 0, 0]);
        p.extend(src.octets());
        p.extend(dst.octets());
        p.extend(l4);
        let micros = (t * 1e6).round() as u64;
        let mut r = ((micros / 1_000_000) as u32).to_le_bytes().to_vec();
        r.extend(((micros % 1_000_000) as u32).to_le_bytes());
        r.extend((p.len() as u32).to_le_bytes());
        r.extend((p.len() as u32).to_le_bytes());
        r.extend(p);
        r
    }

    /// A segment from the speaker.
    pub fn tcp(t: f64, seq: u32, flags: u8, data: &[u8]) -> Vec<u8> {
        let mut l4 = 40_000u16.to_be_bytes().to_vec();
        l4.extend(179u16.to_be_bytes());
        l4.extend(seq.to_be_bytes());
        l4.extend([0, 0, 0, 0, 0x50, flags, 255, 255, 0, 0, 0, 0]);
        l4.extend(data);
        frame(t, SPEAKER_V4, ROUTER, 6, &l4)
    }

    pub fn mark(t: f64, sent: f64) -> Vec<u8> {
        let text = format!("{sent:.6}");
        let mut l4 = 40_001u16.to_be_bytes().to_vec();
        l4.extend(MARK_PORT.to_be_bytes());
        l4.extend(u16::try_from(8 + text.len()).unwrap().to_be_bytes());
        l4.extend([0, 0]);
        l4.extend(text.as_bytes());
        frame(t, SPEAKER_V4, ROUTER, 17, &l4)
    }

    pub fn bgp(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut m = vec![0xff; 16];
        m.extend(u16::try_from(19 + body.len()).unwrap().to_be_bytes());
        m.push(kind);
        m.extend(body);
        m
    }

    /// An UPDATE of /32s, RFC 4271 §4.3.
    pub fn update(withdrawn: &[Ipv4Addr], announced: &[Ipv4Addr]) -> Vec<u8> {
        let nlri = |v: &[Ipv4Addr]| -> Vec<u8> {
            v.iter()
                .flat_map(|a| std::iter::once(32).chain(a.octets()))
                .collect()
        };
        let w = nlri(withdrawn);
        let mut b = u16::try_from(w.len()).unwrap().to_be_bytes().to_vec();
        b.extend(w);
        let attrs: &[u8] = if announced.is_empty() {
            &[]
        } else {
            &[0x40, 1, 1, 2]
        };
        b.extend(u16::try_from(attrs.len()).unwrap().to_be_bytes());
        b.extend(attrs);
        b.extend(nlri(announced));
        bgp(2, &b)
    }
}

#[cfg(test)]
mod tests {
    use super::build::{bgp, header, mark, tcp, update};
    use super::*;
    use crate::judge::scenarios::Rng;
    use crate::judge::wire::{Segment, delivered};

    fn events(cap: &[u8]) -> (Vec<Event>, Stats) {
        let mut out = Vec::new();
        let s = read(cap, |e| out.push(e)).unwrap();
        (out, s)
    }

    fn a(i: u8) -> Ipv4Addr {
        Ipv4Addr::new(100, 64, 0, i)
    }

    #[test]
    fn routes_sessions_and_marks_are_read() {
        let mut cap = header();
        cap.extend(tcp(1.0, 99, 2, &[]));
        let m = update(&[a(1)], &[a(2), a(3)]);
        // In two segments: the message arrived when the second did.
        cap.extend(tcp(2.0, 100, 16, &m[..30]));
        cap.extend(tcp(2.5, 130, 16, &m[30..]));
        cap.extend(mark(3.0, 2.9));
        let at = 100 + u32::try_from(m.len()).unwrap();
        cap.extend(tcp(4.0, at, 16, &bgp(3, &[6, 2])));
        cap.extend(tcp(5.0, at + 21, 17, &[]));
        let (e, s) = events(&cap);
        let route = |i, announce| Event::Route {
            t: 2.5,
            addr: a(i),
            len: 32,
            announce,
        };
        let session = |t, what: &str| Event::Session {
            t,
            what: what.into(),
        };
        assert_eq!(
            e,
            [
                session(1.0, "SYN from 198.51.100.2"),
                route(1, false),
                route(2, true),
                route(3, true),
                Event::Mark { t: 3.0, sent: 2.9 },
                session(4.0, "NOTIFICATION 6/2 from 198.51.100.2"),
                session(5.0, "FIN from 198.51.100.2"),
            ]
        );
        assert_eq!(s.problems, Vec::<String>::new());
    }

    #[test]
    fn a_lost_packet_is_a_problem_and_a_resent_one_is_not() {
        let (m, n) = (update(&[], &[a(1)]), update(&[], &[a(2)]));
        let l = u32::try_from(m.len()).unwrap();
        let mut cap = header();
        cap.extend(tcp(1.0, 0, 2, &[]));
        cap.extend(tcp(2.0, 1, 16, &m));
        cap.extend(tcp(2.1, 1, 16, &m));
        cap.extend(tcp(2.2, 1 + l, 16, &n));
        let (e, s) = events(&cap);
        assert_eq!((e.len(), s.problems.len()), (3, 0), "{e:?}");

        let mut cap = header();
        cap.extend(tcp(1.0, 0, 2, &[]));
        cap.extend(tcp(2.2, 1 + l, 16, &n));
        let (e, s) = events(&cap);
        assert_eq!((e.len(), s.problems.len()), (1, 1), "{e:?}");
    }

    #[test]
    fn a_message_without_its_end_is_a_problem() {
        let m = update(&[], &[a(1)]);
        let mut cap = header();
        cap.extend(tcp(1.0, 0, 2, &[]));
        cap.extend(tcp(2.0, 1, 16, &m[..25]));
        cap.extend(mark(3.0, 3.0));
        let (_, s) = events(&cap);
        assert_eq!(s.problems.len(), 1, "{:?}", s.problems);
        // Nor does a new connection from the same port hide it.
        cap.extend(tcp(4.0, 500, 2, &[]));
        cap.extend(tcp(5.0, 501, 16, &m));
        let (_, s) = events(&cap);
        assert_eq!(s.problems.len(), 1, "{:?}", s.problems);
    }

    #[test]
    fn a_capture_cut_in_a_packet_is_an_error() {
        let mut cap = header();
        cap.extend(mark(1.0, 1.0));
        let whole = cap.len();
        cap.extend(mark(2.0, 2.0));
        assert!(read(&cap[..whole], |_| {}).is_ok());
        assert!(read(&cap[..whole + 30], |_| {}).is_err());
        assert!(read(&cap[..10], |_| {}).is_err());
    }

    /// This reader and `judge::wire::delivered` must frame the same messages
    /// at the same times, however the octets were cut, reordered and resent.
    #[test]
    fn framing_equals_the_judges() {
        for seed in 0..200 {
            let mut r = Rng::new(seed);
            let mut bytes = Vec::new();
            for i in 0..20u8 {
                let list: Vec<Ipv4Addr> = (0..r.below(30))
                    .map(|k| Ipv4Addr::new(100, 64, i, u8::try_from(k).unwrap()))
                    .collect();
                bytes.extend(update(&[a(i)], &list));
            }
            let mut segs: Vec<(usize, usize)> = Vec::new();
            let mut at = 0;
            while at < bytes.len() {
                let n = (1 + r.below(120)).min(bytes.len() - at);
                segs.push((at, at + n));
                at += n;
            }
            for _ in 0..r.below(10) {
                let (x, y) = (r.below(segs.len()), r.below(segs.len()));
                segs.swap(x, y);
                let again = segs[r.below(segs.len())];
                segs.push(again);
            }
            let mut cap = header();
            cap.extend(tcp(0.5, 0, 2, &[]));
            let mut theirs = Vec::new();
            for (k, (x, y)) in segs.iter().enumerate() {
                let t = 1.0 + f64::from(u32::try_from(k).unwrap());
                cap.extend(tcp(t, u32::try_from(x + 1).unwrap(), 16, &bytes[*x..*y]));
                theirs.push(Segment {
                    frame: k as u64,
                    t,
                    seq: *x as u64 + 1,
                    data: bytes[*x..*y].to_vec(),
                });
            }
            let mut want = Vec::new();
            for f in delivered(&theirs).unwrap() {
                message(f.t, SPEAKER_V4, &f.bytes, &mut |e| want.push(e)).unwrap();
            }
            let (mut got, s) = events(&cap);
            got.remove(0);
            assert_eq!(got, want, "seed {seed}");
            assert!(s.problems.is_empty(), "seed {seed}: {:?}", s.problems);
        }
    }
}
