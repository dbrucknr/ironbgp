//! The session as captured, decoded by tshark: an independent BGP decoder,
//! so the judge does not read the wire with ironbgp's own codec.
//!
//! tshark writes one JSON object per frame (`-T json --no-duplicate-keys`),
//! which this module reads as a stream, one frame at a time, so a large
//! capture is never held as one JSON tree. A frame can carry several BGP
//! messages (`bgp` is then an array); a message that spans frames is decoded
//! once, at the frame that completes it, which is the time it arrived.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::net::IpAddr;
use std::sync::Arc;

use serde::de::{SeqAccess, Visitor};
use serde_json::Value;

use super::model::{Family, Net, Origin, PeerRoute, SPEAKER_V4};

/// One BGP message.
#[derive(Debug, Clone)]
pub struct Msg {
    /// Arrival time at the router's interface, seconds since the epoch.
    pub t: f64,
    /// tshark's TCP stream index: one per BGP connection.
    pub stream: u64,
    /// Sent by the speaker (198.51.100.2), not the router.
    pub from_speaker: bool,
    pub kind: Kind,
}

/// The Graceful Restart capability of an OPEN (RFC 4724 §3, code 64):
/// the Restart State bit (R), RFC 8538's Notification bit (N), the Restart
/// Time, and each address family with its Forwarding State bit (F).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrCap {
    pub restart: bool,
    pub notification: bool,
    pub time: u64,
    /// `(AFI, SAFI, F)`, in the order sent.
    pub afs: Vec<(u64, u64, bool)>,
}

impl GrCap {
    /// The Forwarding State bit for `f` (unicast), or `None` when the
    /// family is not listed.
    #[must_use]
    pub fn forwarding(&self, f: Family) -> Option<bool> {
        let afi = match f {
            Family::Ipv4 => 1,
            Family::Ipv6 => 2,
        };
        self.afs
            .iter()
            .find(|(a, s, _)| *a == afi && *s == 1)
            .map(|(_, _, fwd)| *fwd)
    }
}

#[derive(Debug, Clone)]
pub enum Kind {
    /// An OPEN, with its Graceful Restart capability if it had one.
    Open(Option<GrCap>),
    /// An End-of-RIB marker (RFC 4724 §2): for IPv4 unicast an UPDATE with
    /// no withdrawn routes, no path attributes and no NLRI; for another
    /// family an UPDATE whose only attribute is an empty MP_UNREACH_NLRI of
    /// that family.
    EndOfRib(Family),
    Keepalive,
    Notification,
    /// ROUTE-REFRESH (RFC 2918) for one address family, when its AFI is
    /// IPv4 (1) or IPv6 (2).
    RouteRefresh(Option<Family>),
    Update {
        withdrawn: Vec<Net>,
        announced: Vec<(Net, Arc<PeerRoute>)>,
    },
    Other(u64),
}

/// A capture, decoded.
#[derive(Debug, Default)]
pub struct Capture {
    pub msgs: Vec<Msg>,
    pub frames: u64,
    /// Fields tshark gave that the decoder did not understand; any is a
    /// harness failure, since a misread message would be judged wrongly.
    pub problems: Vec<String>,
    /// The first FIN or RST of each TCP stream, from a second tshark pass
    /// (`closes`): when the session it carried ended.
    pub closes: BTreeMap<u64, f64>,
    /// Every FIN or RST the speaker sent, from the same pass
    /// (`speaker_closes`): `judge.host_loss` requires that a lost host sent
    /// none while it was down, and no FIN on its old connections after.
    pub speaker_closes: Vec<SpeakerClose>,
    /// Each (stream, from the speaker) whose OPEN advertised the Extended
    /// Message capability (RFC 8654 §3, code 6).
    pub extended: BTreeSet<(u64, bool)>,
    /// Messages longer than 4,096 octets, which tshark 4.6 does not decode
    /// ("Length is invalid") even where RFC 8654 allows them. Each is
    /// decoded afterwards (`oversized_pieces`, `insert_oversized`), at its
    /// place in `msgs`.
    pub oversized: Vec<Oversized>,
    /// Octets of the BGP messages decoded (their `bgp.length`, oversized
    /// ones included), per (stream, from the speaker): `undecoded` compares
    /// them with the payload captured.
    pub decoded_bytes: BTreeMap<(u64, bool), u64>,
    /// tshark's "Continuation" entries, which carry no message.
    pub continuations: u64,
    /// The frame each of `msgs` came in (tshark's `frame.number`), when
    /// they were decoded from a capture.
    pub msg_frames: Vec<u64>,
    /// Octets of the messages tshark decoded in each frame, by (stream,
    /// from the speaker, frame).
    pub frame_bytes: BTreeMap<(u64, bool, u64), u64>,
    /// Frames whose messages were framed by `delivered` and decoded again
    /// (`replace_frames`), because tshark read fewer bytes in them.
    pub recovered: Vec<u64>,
    /// Each NOTIFICATION, with its code and subcode.
    pub notices: Vec<Notice>,
    /// The Hold Time of each side's OPEN, per (stream, from the speaker).
    pub hold_times: BTreeMap<(u64, bool), u64>,
}

/// A NOTIFICATION (RFC 4271 §4.5).
#[derive(Debug, Clone, PartialEq)]
pub struct Notice {
    pub t: f64,
    pub stream: u64,
    pub from_speaker: bool,
    pub code: u8,
    pub subcode: u8,
    /// The code and subcode a Hard Reset carries (RFC 8538 §3.1).
    pub inner: Option<(u8, u8)>,
}

/// A message tshark did not decode because it is longer than 4,096 octets.
#[derive(Debug, Clone)]
pub struct Oversized {
    pub frame: u64,
    pub t: f64,
    pub stream: u64,
    pub from_speaker: bool,
    pub length: u64,
    /// Where it belongs in `Capture::msgs` (the number of messages decoded
    /// before it).
    pub at: usize,
}

impl Capture {
    /// Streams in which the speaker sent an UPDATE: one per established
    /// session. An OPEN alone does not count: a connection that lost a
    /// collision, or that the router never answered, carries one too.
    #[must_use]
    pub fn sessions(&self) -> BTreeSet<u64> {
        self.msgs
            .iter()
            .filter(|m| m.from_speaker && matches!(m.kind, Kind::Update { .. } | Kind::EndOfRib(_)))
            .map(|m| m.stream)
            .collect()
    }

    /// UPDATE messages the speaker sent.
    #[must_use]
    pub fn updates(&self) -> usize {
        self.msgs
            .iter()
            .filter(|m| m.from_speaker && matches!(m.kind, Kind::Update { .. }))
            .count()
    }
}

/// Decodes tshark's JSON from `reader`.
///
/// # Errors
///
/// When the JSON itself does not parse.
pub fn decode(reader: impl Read) -> Result<Capture, String> {
    struct Each<'a>(&'a mut Capture);
    impl<'de> Visitor<'de> for Each<'_> {
        type Value = ();
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a JSON array of frames")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            while let Some(v) = seq.next_element::<Value>()? {
                self.0.frames += 1;
                frame(&v, self.0);
            }
            Ok(())
        }
    }
    let mut cap = Capture::default();
    let mut de = serde_json::Deserializer::from_reader(std::io::BufReader::new(reader));
    serde::Deserializer::deserialize_seq(&mut de, Each(&mut cap)).map_err(|e| e.to_string())?;
    Ok(cap)
}

/// The first FIN or RST of each stream, from `tshark -T fields -e
/// tcp.stream -e frame.time_epoch` over those frames.
///
/// # Errors
///
/// A line that is not a stream number and a time.
pub fn closes(text: &str) -> Result<BTreeMap<u64, f64>, String> {
    let mut out: BTreeMap<u64, f64> = BTreeMap::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let mut it = line.split('\t');
        let (Some(s), Some(t)) = (it.next(), it.next()) else {
            return Err(format!("tshark closes: {line:?}"));
        };
        let s: u64 = s
            .trim()
            .parse()
            .map_err(|_| format!("tshark closes: {line:?}"))?;
        let t = parse_time(t.trim())?;
        let e = out.entry(s).or_insert(t);
        *e = e.min(t);
    }
    Ok(out)
}

/// A FIN or RST segment the speaker sent.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct SpeakerClose {
    pub stream: u64,
    pub t: f64,
    /// FIN set (a close by a socket that still existed); otherwise a RST.
    pub fin: bool,
}

/// The FINs and RSTs the speaker sent, from the same `tshark -T fields`
/// pass as [`closes`], with three more fields: the sender's IPv4 and IPv6
/// address (one of them empty) and `tcp.flags.fin`. A line whose sender
/// is not the speaker is skipped.
///
/// # Errors
///
/// A line without those fields, or whose stream or time does not parse.
pub fn speaker_closes(text: &str) -> Result<Vec<SpeakerClose>, String> {
    let speaker = [
        super::model::SPEAKER_V4.to_string(),
        super::model::SPEAKER_V6.to_string(),
    ];
    let mut out = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let f: Vec<&str> = line.split('\t').collect();
        let bad = || format!("tshark closes: {line:?}");
        if f.len() < 5 {
            return Err(bad());
        }
        let stream: u64 = f[0].trim().parse().map_err(|_| bad())?;
        let t = parse_time(f[1].trim())?;
        let src = if f[2].trim().is_empty() { f[3] } else { f[2] }.trim();
        if !speaker.iter().any(|a| a == src) {
            continue;
        }
        let fin = matches!(f[4].trim(), "1" | "True" | "true");
        out.push(SpeakerClose { stream, t, fin });
    }
    out.sort_by(|a, b| a.t.total_cmp(&b.t));
    Ok(out)
}

/// Bytes of the session the capture never saw, from `tshark -Y tcp -T
/// fields -e tcp.stream -e ip.src -e tcp.seq -e tcp.len -e tcp.ack -e
/// tcp.flags.ack -e tcp.flags.fin` (relative sequence numbers): per stream
/// and sender, the gaps between the data segments captured, and any data
/// the other side acknowledged past the last captured byte (and its FIN).
///
/// A segment that never crossed the link and was sent again later (TCP's
/// retransmission after the lab cut the link) is no gap: its bytes are
/// captured once they cross. tshark's own `tcp.analysis.lost_segment`
/// flags the moment it first sees a later byte, even when the
/// retransmission fills the gap later, so it is not used.
///
/// Returns each gap as `stream sender: from..to`.
///
/// # Errors
///
/// A line that does not parse.
pub fn uncaptured(text: &str) -> Result<Vec<String>, String> {
    tcp_view(text).map(|(gaps, _)| gaps)
}

/// Payload bytes captured per (stream, sender address), each byte once
/// however often it was sent, from the same tshark output as
/// [`uncaptured`].
pub type PayloadBytes = BTreeMap<(u64, String), u64>;

/// [`uncaptured`]'s gaps, and the payload bytes captured per stream and
/// sender, which every decoded BGP message must account for
/// (`undecoded`).
///
/// # Errors
///
/// A line that does not parse.
pub fn tcp_view(text: &str) -> Result<(Vec<String>, PayloadBytes), String> {
    #[derive(Default)]
    struct Side {
        data: Vec<(u64, u64)>,
        payload: Vec<(u64, u64)>,
    }
    let mut sides: BTreeMap<(u64, String), Side> = BTreeMap::new();
    let mut acked: BTreeMap<(u64, String), u64> = BTreeMap::new();
    let mut senders: BTreeMap<u64, BTreeSet<String>> = BTreeMap::new();
    let flag = |x: &str| matches!(x.trim(), "1" | "True" | "true");
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let f: Vec<&str> = line.split('\t').collect();
        let bad = || format!("tshark tcp fields: {line:?}");
        if f.len() < 7 {
            return Err(bad());
        }
        let n = |i: usize| f[i].trim().parse::<u64>().map_err(|_| bad());
        let (stream, src) = (n(0)?, f[1].trim().to_owned());
        let (seq, len) = (n(2)?, n(3)?);
        senders.entry(stream).or_default().insert(src.clone());
        let side = sides.entry((stream, src.clone())).or_default();
        // A FIN takes one sequence number after the segment's data.
        let fin = u64::from(flag(f[6]));
        if len + fin > 0 {
            side.data.push((seq, seq + len + fin));
        }
        if len > 0 {
            side.payload.push((seq, seq + len));
        }
        if flag(f[5]) {
            let a = acked.entry((stream, src)).or_insert(0);
            *a = (*a).max(n(4)?);
        }
    }
    let mut gaps = Vec::new();
    let mut bytes = PayloadBytes::new();
    for ((stream, src), side) in &mut sides {
        side.payload.sort_unstable();
        let (mut total, mut upto) = (0, 0);
        for (a, b) in &side.payload {
            let a = (*a).max(upto);
            if *b > a {
                total += b - a;
            }
            upto = upto.max(*b);
        }
        bytes.insert((*stream, src.clone()), total);
        side.data.sort_unstable();
        // Data starts at relative sequence 1, after the SYN.
        let mut end = 1;
        for (a, b) in &side.data {
            if *a > end {
                gaps.push(format!("stream {stream} {src}: {end}..{a}"));
            }
            end = end.max(*b);
        }
        // What the other side acknowledged of this side's bytes.
        let other = senders
            .get(stream)
            .into_iter()
            .flatten()
            .filter(|o| *o != src)
            .filter_map(|o| acked.get(&(*stream, o.clone())))
            .max()
            .copied()
            .unwrap_or(0);
        let sent = end;
        if other > sent {
            gaps.push(format!(
                "stream {stream} {src}: {sent}..{other} (acknowledged, never captured)"
            ));
        }
    }
    Ok((gaps, bytes))
}

/// Streams in which the BGP messages decoded do not add up to the payload
/// the capture holds: bytes tshark did not read as any message. tshark 4.6
/// can lose a message whose first octets end a segment it marked "window
/// full", and lists only an empty "Continuation" for the rest; this is how
/// that is found.
#[must_use]
pub fn undecoded(cap: &Capture, payload: &PayloadBytes) -> Vec<String> {
    let speaker = SPEAKER_V4.to_string();
    let mut out = Vec::new();
    for ((stream, src), bytes) in payload {
        let from_speaker = *src == speaker;
        let decoded = cap
            .decoded_bytes
            .get(&(*stream, from_speaker))
            .copied()
            .unwrap_or(0);
        if decoded != *bytes {
            out.push(format!(
                "stream {stream} from {src}: {bytes} payload bytes, {decoded} decoded as BGP messages"
            ));
        }
    }
    out
}

/// One captured segment of one side of a connection.
#[derive(Debug, Clone)]
pub struct Segment {
    pub frame: u64,
    pub t: f64,
    /// Relative sequence number: the side's first data octet is 1.
    pub seq: u64,
    pub data: Vec<u8>,
}

/// A message framed from a side's bytes: the frame (and its time) after
/// which a receiver reading the bytes in order holds all of it.
#[derive(Debug, Clone, PartialEq)]
pub struct Framed {
    pub frame: u64,
    pub t: f64,
    pub bytes: Vec<u8>,
}

/// Frames one side's messages from its segments, independently of tshark's
/// TCP reassembly: the bytes are put in place by sequence number (a byte
/// sent again must be the same), and split by each message's own length
/// (RFC 4271 §4.1). Each message is given the first frame, in capture
/// order, after which every byte up to its end has been captured.
///
/// # Errors
///
/// A hole in the bytes, a byte sent twice with two values, a message
/// without the marker, or bytes after the last whole message.
pub fn delivered(segs: &[Segment]) -> Result<Vec<Framed>, String> {
    let end = segs
        .iter()
        .map(|g| g.seq + g.data.len() as u64)
        .max()
        .unwrap_or(1);
    let size = usize::try_from(end.saturating_sub(1)).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; size];
    let mut have: BTreeMap<u64, u64> = BTreeMap::new();
    let mut upto = 1u64;
    // (the frame and time at which the in-order bytes first reached `hwm`)
    let mut steps: Vec<(u64, u64, f64)> = Vec::new();
    let mut order: Vec<&Segment> = segs.iter().filter(|g| !g.data.is_empty()).collect();
    order.sort_by_key(|g| g.frame);
    let mut filled: BTreeMap<u64, u64> = BTreeMap::new();
    for g in &order {
        let (a, b) = (g.seq, g.seq + g.data.len() as u64);
        if a == 0 {
            return Err(format!("frame {}: sequence 0 carries data", g.frame));
        }
        // Bytes seen before must match. `filled` holds disjoint, coalesced
        // ranges, so only those that overlap or touch [a, b) are visited.
        let touching: Vec<(u64, u64)> = filled
            .range(..=b)
            .rev()
            .take_while(|(_, y)| **y >= a)
            .map(|(x, y)| (*x, *y))
            .collect();
        for &(x, y) in &touching {
            let (lo, hi) = (x.max(a), y.min(b));
            if lo < hi {
                let old = &buf
                    [usize::try_from(lo - 1).unwrap_or(0)..usize::try_from(hi - 1).unwrap_or(0)];
                let new = &g.data
                    [usize::try_from(lo - a).unwrap_or(0)..usize::try_from(hi - a).unwrap_or(0)];
                if old != new {
                    return Err(format!(
                        "frame {}: bytes {lo}..{hi} differ from when they were first sent",
                        g.frame
                    ));
                }
            }
        }
        let start = usize::try_from(a - 1).map_err(|e| e.to_string())?;
        buf[start..start + g.data.len()].copy_from_slice(&g.data);
        let (mut lo, mut hi) = (a, b);
        for (x, y) in touching {
            filled.remove(&x);
            lo = lo.min(x);
            hi = hi.max(y);
        }
        filled.insert(lo, hi);
        let e = have.entry(a).or_insert(b);
        *e = (*e).max(b);
        let before = upto;
        while let Some((&x, &y)) = have.iter().next() {
            if x > upto {
                break;
            }
            upto = upto.max(y);
            have.remove(&x);
        }
        if upto > before {
            steps.push((upto, g.frame, g.t));
        }
    }
    if upto != end {
        return Err(format!("a hole in the bytes at {upto} (of {end})"));
    }
    let mut out = Vec::new();
    let (mut i, mut step) = (0usize, 0usize);
    while i < buf.len() {
        if buf.len() - i < 19 || buf[i..i + 16] != [0xff; 16] {
            return Err(format!("no BGP message at sequence {}", i + 1));
        }
        let len = usize::from(u16::from_be_bytes([buf[i + 16], buf[i + 17]]));
        if len < 19 || i + len > buf.len() {
            return Err(format!("a {len}-octet message at sequence {}", i + 1));
        }
        let last = (i + len) as u64 + 1;
        while steps[step].0 < last {
            step += 1;
        }
        out.push(Framed {
            frame: steps[step].1,
            t: steps[step].2,
            bytes: buf[i..i + len].to_vec(),
        });
        i += len;
    }
    Ok(out)
}

/// The frames, of those `framed` came in, in which tshark decoded a
/// different number of octets than were delivered there: where it lost a
/// message, or placed one elsewhere.
#[must_use]
pub fn short_frames(
    cap: &Capture,
    stream: u64,
    from_speaker: bool,
    framed: &[Framed],
) -> BTreeSet<u64> {
    let mut mine: BTreeMap<u64, u64> = BTreeMap::new();
    for f in framed {
        *mine.entry(f.frame).or_insert(0) += f.bytes.len() as u64;
    }
    let theirs: BTreeMap<u64, u64> = cap
        .frame_bytes
        .range((stream, from_speaker, 0)..=(stream, from_speaker, u64::MAX))
        .map(|((_, _, f), n)| (*f, *n))
        .collect();
    mine.keys()
        .chain(theirs.keys())
        .copied()
        .filter(|f| mine.get(f) != theirs.get(f))
        .collect()
}

/// Replaces what tshark decoded in each of the `short` frames of one side with
/// `kinds`: for each message `delivered` framed there, in order, what it
/// decoded to again (more than one for a message `split_update` split). Frame numbers grow with time, so each goes before the first
/// message of a later frame. `notices` are the codes of the NOTIFICATIONs
/// among `kinds`, in order; they take the place of those frames' own.
///
/// # Errors
///
/// `kinds` not holding one entry per framed message of those frames, or
/// `notices` one per NOTIFICATION.
#[allow(clippy::too_many_lines)]
pub fn replace_frames(
    cap: &mut Capture,
    stream: u64,
    from_speaker: bool,
    framed: &[Framed],
    short: &BTreeSet<u64>,
    kinds: Vec<Vec<Kind>>,
    notices: Vec<Notice>,
) -> Result<(), String> {
    let chosen: Vec<&Framed> = framed.iter().filter(|f| short.contains(&f.frame)).collect();
    if chosen.len() != kinds.len() {
        return Err(format!(
            "{} message(s) framed in {} frame(s), {} decoded",
            chosen.len(),
            short.len(),
            kinds.len()
        ));
    }
    if cap.msg_frames.len() != cap.msgs.len() {
        return Err("messages without their short".into());
    }
    let told: Vec<f64> = chosen
        .iter()
        .zip(&kinds)
        .flat_map(|(x, ks)| ks.iter().map(|k| (x.t, k)))
        .filter(|(_, k)| matches!(k, Kind::Notification))
        .map(|(t, _)| t)
        .collect();
    if told.len() != notices.len() {
        return Err(format!(
            "{} NOTIFICATION(s) decoded, {} with their codes",
            told.len(),
            notices.len()
        ));
    }
    let mut msgs = Vec::with_capacity(cap.msgs.len() + kinds.len());
    let mut at = Vec::with_capacity(msgs.capacity());
    let (mut old_bytes, mut new_bytes) = (0u64, 0u64);
    for f in short {
        old_bytes += cap
            .frame_bytes
            .get(&(stream, from_speaker, *f))
            .copied()
            .unwrap_or(0);
    }
    let mut add = chosen.into_iter().zip(kinds).peekable();
    for (m, f) in std::mem::take(&mut cap.msgs)
        .into_iter()
        .zip(std::mem::take(&mut cap.msg_frames))
    {
        while let Some((x, _)) = add.peek() {
            if x.frame > f {
                break;
            }
            let (x, ks) = add.next().unwrap_or_else(|| unreachable!());
            new_bytes += x.bytes.len() as u64;
            for kind in ks {
                msgs.push(Msg {
                    t: x.t,
                    stream,
                    from_speaker,
                    kind,
                });
                at.push(x.frame);
            }
        }
        if short.contains(&f) && m.stream == stream && m.from_speaker == from_speaker {
            cap.notices.retain(|n| {
                (n.t, n.stream, n.from_speaker) != (m.t, stream, from_speaker)
                    || !matches!(m.kind, Kind::Notification)
            });
            continue;
        }
        msgs.push(m);
        at.push(f);
    }
    for (x, ks) in add {
        new_bytes += x.bytes.len() as u64;
        for kind in ks {
            msgs.push(Msg {
                t: x.t,
                stream,
                from_speaker,
                kind,
            });
            at.push(x.frame);
        }
    }
    cap.msgs = msgs;
    cap.msg_frames = at;
    cap.notices
        .extend(told.into_iter().zip(notices).map(|(t, n)| Notice {
            t,
            stream,
            from_speaker,
            ..n
        }));
    cap.notices.sort_by(|a, b| a.t.total_cmp(&b.t));
    for f in short {
        let n: u64 = framed
            .iter()
            .filter(|x| x.frame == *f)
            .map(|x| x.bytes.len() as u64)
            .sum();
        cap.frame_bytes.insert((stream, from_speaker, *f), n);
    }
    let d = cap.decoded_bytes.entry((stream, from_speaker)).or_insert(0);
    *d = (*d + new_bytes).saturating_sub(old_bytes);
    cap.recovered.extend(short.iter().copied());
    Ok(())
}

fn as_list(v: &Value) -> Vec<&Value> {
    match v {
        Value::Array(a) => a.iter().collect(),
        Value::Null => Vec::new(),
        other => vec![other],
    }
}

fn s<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn num(v: &Value, key: &str) -> Option<u64> {
    s(v, key).and_then(|x| x.parse().ok())
}

#[allow(clippy::too_many_lines)]
fn frame(v: &Value, cap: &mut Capture) {
    let Some(layers) = v.pointer("/_source/layers") else {
        cap.problems.push("a frame without layers".into());
        return;
    };
    let Some(bgp) = layers.get("bgp") else {
        return;
    };
    let t = match layers
        .get("frame")
        .and_then(|f| s(f, "frame.time_epoch"))
        .map(parse_time)
    {
        Some(Ok(t)) => t,
        Some(Err(e)) => {
            cap.problems.push(e);
            return;
        }
        None => {
            cap.problems.push("a frame without frame.time_epoch".into());
            return;
        }
    };
    let Some(stream) = layers.get("tcp").and_then(|t| num(t, "tcp.stream")) else {
        cap.problems
            .push(format!("a BGP frame at {t} without tcp.stream"));
        return;
    };
    let src = layers
        .get("ip")
        .and_then(|i| s(i, "ip.src"))
        .or_else(|| layers.get("ipv6").and_then(|i| s(i, "ipv6.src")));
    let from_speaker = src.is_some_and(|a| a.parse::<IpAddr>() == Ok(IpAddr::V4(SPEAKER_V4)));
    let frame_no = layers
        .get("frame")
        .and_then(|f| num(f, "frame.number"))
        .unwrap_or(0);
    for m in as_list(bgp) {
        // A frame can hold the tail of a message tshark could not
        // reassemble: no type, no message. One longer than 4,096 octets
        // has no type either: tshark 4.6 calls its length invalid, though
        // RFC 8654 allows up to 65,535 once negotiated. It is decoded later.
        if let Some(len) = num(m, "bgp.length") {
            *cap.decoded_bytes.entry((stream, from_speaker)).or_insert(0) += len;
            *cap.frame_bytes
                .entry((stream, from_speaker, frame_no))
                .or_insert(0) += len;
        }
        if m.get("bgp.continuation").is_some() && m.get("bgp.length").is_none() {
            // No message here. tshark 4.6 also writes one where it lost a
            // message whose head was in an earlier segment (seen at a full
            // receive window); `undecoded` finds those bytes and
            // `replace_frames` decodes them.
            cap.continuations += 1;
            continue;
        }
        let Some(ty) = num(m, "bgp.type") else {
            match num(m, "bgp.length") {
                Some(length) if length > 4096 => cap.oversized.push(Oversized {
                    frame: frame_no,
                    t,
                    stream,
                    from_speaker,
                    length,
                    at: cap.msgs.len(),
                }),
                _ => cap
                    .problems
                    .push(format!("a BGP message without a type at {t}")),
            }
            continue;
        };
        let kind = match ty {
            1 => match open(m, stream, from_speaker, cap) {
                Ok(k) => k,
                Err(e) => {
                    cap.problems.push(format!("OPEN at {t}: {e}"));
                    continue;
                }
            },
            2 => match update_or_end_of_rib(m) {
                Ok(k) => k,
                Err(e) => {
                    cap.problems.push(format!("UPDATE at {t}: {e}"));
                    continue;
                }
            },
            3 => {
                match notice(m, t, stream, from_speaker) {
                    Some(n) => cap.notices.push(n),
                    None => cap
                        .problems
                        .push(format!("NOTIFICATION at {t}: no code and subcode")),
                }
                Kind::Notification
            }
            4 => Kind::Keepalive,
            5 => Kind::RouteRefresh(match num(m, "bgp.route_refresh.afi") {
                Some(1) => Some(Family::Ipv4),
                Some(2) => Some(Family::Ipv6),
                _ => None,
            }),
            other => Kind::Other(other),
        };
        cap.msgs.push(Msg {
            t,
            stream,
            from_speaker,
            kind,
        });
        cap.msg_frames.push(frame_no);
    }
}

/// The code and subcode of a NOTIFICATION, and those a Hard Reset (6, 9)
/// carries in its data. tshark names the subcode's field after the code
/// (`bgp.notify.minor_error_cease`), one per message.
fn notice(m: &Value, t: f64, stream: u64, from_speaker: bool) -> Option<Notice> {
    let byte = |n: u64| u8::try_from(n).ok();
    let code = num(m, "bgp.notify.major_error").and_then(byte)?;
    let subcode = m
        .as_object()?
        .iter()
        .find(|(k, _)| k.starts_with("bgp.notify.minor_error"))
        .and_then(|(_, v)| v.as_str()?.parse().ok())?;
    let inner = ((code, subcode) == (6, 9))
        .then(|| s(m, "bgp.notify.minor_data"))
        .flatten()
        .and_then(|d| {
            let mut b = d.split(':').map(|x| u8::from_str_radix(x, 16).ok());
            Some((b.next()??, b.next()??))
        });
    Some(Notice {
        t,
        stream,
        from_speaker,
        code,
        subcode,
        inner,
    })
}

/// The BGP messages in `bytes` (RFC 4271 §4.1: a 16-octet marker of all
/// ones, a 2-octet length, a type) longer than 4,096 octets, in order.
/// `bytes` is tshark's reassembled data for a frame (`tcp.reassembled.data`),
/// or the segment itself (`tcp.payload`) when the message came in one; a
/// segment can begin with the tail of an earlier message, so a message is
/// looked for at each marker.
#[must_use]
pub fn oversized_in(bytes: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 19 <= bytes.len() {
        if bytes[at..at + 16].iter().all(|b| *b == 0xff) {
            let len = usize::from(u16::from_be_bytes([bytes[at + 16], bytes[at + 17]]));
            if len >= 19 && at + len <= bytes.len() {
                if len > 4096 {
                    out.push(&bytes[at..at + len]);
                }
                at += len;
                continue;
            }
        }
        at += 1;
    }
    out
}

/// Prefixes as encoded in NLRI and withdrawn routes (RFC 4271 §4.3: a
/// length in bits, then that many bits rounded up to whole octets), each
/// as its encoded bytes.
fn encoded_prefixes(mut b: &[u8]) -> Result<Vec<&[u8]>, String> {
    let mut out = Vec::new();
    while let Some(&bits) = b.first() {
        let n = 1 + usize::from(bits).div_ceil(8);
        if n > b.len() {
            return Err("a prefix runs past its field".into());
        }
        out.push(&b[..n]);
        b = &b[n..];
    }
    Ok(out)
}

/// Groups `items` (encoded prefixes) into runs whose total length is at
/// most `room` octets each.
fn runs(items: &[&[u8]], room: usize) -> Result<Vec<Vec<u8>>, String> {
    let mut out: Vec<Vec<u8>> = Vec::new();
    let mut cur = Vec::new();
    for it in items {
        if it.len() > room {
            return Err("a prefix larger than a message".into());
        }
        if cur.len() + it.len() > room {
            out.push(std::mem::take(&mut cur));
        }
        cur.extend_from_slice(it);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    Ok(out)
}

fn message(withdrawn: &[u8], attrs: &[u8], nlri: &[u8]) -> Vec<u8> {
    let len = 19 + 2 + withdrawn.len() + 2 + attrs.len() + nlri.len();
    let mut m = vec![0xff; 16];
    m.extend_from_slice(&u16::try_from(len).unwrap_or(u16::MAX).to_be_bytes());
    m.push(2);
    m.extend_from_slice(
        &u16::try_from(withdrawn.len())
            .unwrap_or(u16::MAX)
            .to_be_bytes(),
    );
    m.extend_from_slice(withdrawn);
    m.extend_from_slice(&u16::try_from(attrs.len()).unwrap_or(u16::MAX).to_be_bytes());
    m.extend_from_slice(attrs);
    m.extend_from_slice(nlri);
    m
}

fn attribute(flags: u8, code: u8, value: &[u8]) -> Vec<u8> {
    let mut a = vec![flags | 0x10, code];
    a.extend_from_slice(&u16::try_from(value.len()).unwrap_or(u16::MAX).to_be_bytes());
    a.extend_from_slice(value);
    a
}

/// Splits an UPDATE longer than 4,096 octets into UPDATEs of at most 4,096
/// that say the same: the withdrawn routes, the MP_UNREACH_NLRI routes, the
/// MP_REACH_NLRI routes and the NLRI each spread over as many messages as
/// they need, the announcements with every other path attribute unchanged.
/// Withdrawals come first, as within one UPDATE (RFC 4271 §9; RFC 7606
/// §5.3). Only the framing (RFC 4271 §4.3, RFC 4760 §3 and §4) is read
/// here: every piece is decoded by tshark like any other message.
///
/// # Errors
///
/// When the message is not an UPDATE or its fields do not add up.
pub fn split_update(msg: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    const ROOM: usize = 4096;
    let bad = |what: &str| format!("oversized UPDATE: {what}");
    if msg.len() < 23 || msg[18] != 2 {
        return Err(bad("not an UPDATE"));
    }
    let body = &msg[19..];
    let wlen = usize::from(u16::from_be_bytes([body[0], body[1]]));
    let withdrawn = body
        .get(2..2 + wlen)
        .ok_or_else(|| bad("withdrawn length"))?;
    let rest = &body[2 + wlen..];
    if rest.len() < 2 {
        return Err(bad("no attribute length"));
    }
    let alen = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
    let mut attrs = rest
        .get(2..2 + alen)
        .ok_or_else(|| bad("attribute length"))?;
    let nlri = &rest[2 + alen..];
    // Path attributes (RFC 4271 §4.3): flags, type, a length of one octet,
    // or two with the Extended Length bit (0x10).
    let mut others = Vec::new();
    let mut reach: Option<(u8, Vec<u8>, &[u8])> = None;
    let mut unreach: Option<(u8, Vec<u8>, &[u8])> = None;
    while !attrs.is_empty() {
        if attrs.len() < 3 {
            return Err(bad("an attribute header"));
        }
        let (flags, code) = (attrs[0], attrs[1]);
        let (hl, vl) = if flags & 0x10 != 0 {
            if attrs.len() < 4 {
                return Err(bad("an attribute header"));
            }
            (4, usize::from(u16::from_be_bytes([attrs[2], attrs[3]])))
        } else {
            (3, usize::from(attrs[2]))
        };
        let value = attrs
            .get(hl..hl + vl)
            .ok_or_else(|| bad("an attribute length"))?;
        // A second MP_REACH_NLRI or MP_UNREACH_NLRI makes the UPDATE
        // malformed (RFC 7606 §3(g): "a NOTIFICATION message MUST be sent");
        // splitting it would keep only one, and hide that. Any other
        // repeated attribute is copied unchanged into every piece.
        if (code == 14 && reach.is_some()) || (code == 15 && unreach.is_some()) {
            return Err(bad(&format!(
                "attribute {code} appears more than once (RFC 7606 §3(g))"
            )));
        }
        match code {
            // MP_REACH_NLRI (RFC 4760 §3): AFI, SAFI, next hop length, next
            // hop, a reserved octet, then NLRI.
            14 => {
                let nh = usize::from(*value.get(3).ok_or_else(|| bad("MP_REACH_NLRI"))?);
                let head_len = 4 + nh + 1;
                let head = value.get(..head_len).ok_or_else(|| bad("MP_REACH_NLRI"))?;
                reach = Some((flags, head.to_vec(), &value[head_len..]));
            }
            // MP_UNREACH_NLRI (RFC 4760 §4): AFI, SAFI, withdrawn routes.
            15 => {
                let head = value.get(..3).ok_or_else(|| bad("MP_UNREACH_NLRI"))?;
                unreach = Some((flags, head.to_vec(), &value[3..]));
            }
            _ => others.extend_from_slice(&attrs[..hl + vl]),
        }
        attrs = &attrs[hl + vl..];
    }
    let fixed = 19 + 2 + 2;
    let mut out = Vec::new();
    for run in runs(&encoded_prefixes(withdrawn)?, ROOM - fixed)? {
        out.push(message(&run, &[], &[]));
    }
    if let Some((flags, head, routes)) = unreach {
        for run in runs(&encoded_prefixes(routes)?, ROOM - fixed - 4 - head.len())? {
            let mut v = head.clone();
            v.extend_from_slice(&run);
            out.push(message(&[], &attribute(flags, 15, &v), &[]));
        }
    }
    if let Some((flags, head, routes)) = reach {
        let room = ROOM
            .checked_sub(fixed + others.len() + 4 + head.len())
            .ok_or_else(|| bad("attributes fill a message"))?;
        for run in runs(&encoded_prefixes(routes)?, room)? {
            let mut v = head.clone();
            v.extend_from_slice(&run);
            let mut a = others.clone();
            a.extend_from_slice(&attribute(flags, 14, &v));
            out.push(message(&[], &a, &[]));
        }
    }
    if !nlri.is_empty() {
        let room = ROOM
            .checked_sub(fixed + others.len())
            .ok_or_else(|| bad("attributes fill a message"))?;
        for run in runs(&encoded_prefixes(nlri)?, room)? {
            out.push(message(&[], &others, &run));
        }
    }
    if out.is_empty() {
        return Err(bad("nothing in it"));
    }
    Ok(out)
}

/// Puts the decoded pieces of each oversized message at its place in
/// `cap.msgs`, with its time, stream and sender. `pieces[i]` are the
/// messages tshark decoded from `cap.oversized[i]`'s pieces.
///
/// # Errors
///
/// When a message longer than 4,096 octets was sent to a peer that had not
/// advertised the Extended Message capability (RFC 8654 §4: "MAY send BGP
/// Extended Messages to a peer only if the BGP Extended Message Capability
/// was received from that peer"), or a piece did not decode as an UPDATE.
pub fn insert_oversized(cap: &mut Capture, pieces: Vec<Vec<Kind>>) -> Result<(), String> {
    if pieces.len() != cap.oversized.len() {
        return Err(format!(
            "{} oversized message(s), {} decoded",
            cap.oversized.len(),
            pieces.len()
        ));
    }
    // Every check first, so that a failure leaves `cap` as it was.
    for (o, kinds) in cap.oversized.iter().zip(&pieces) {
        if !cap.extended.contains(&(o.stream, !o.from_speaker)) {
            return Err(format!(
                "a {}-octet message at {} to a peer that did not advertise Extended Message (RFC 8654 §4)",
                o.length, o.t
            ));
        }
        if kinds.is_empty() || kinds.iter().any(|k| !matches!(k, Kind::Update { .. })) {
            return Err(format!(
                "the oversized message at {} did not decode as UPDATEs",
                o.t
            ));
        }
    }
    let list = std::mem::take(&mut cap.oversized);
    for (o, kinds) in list.iter().zip(pieces).rev() {
        let at = o.at;
        if cap.msg_frames.len() >= at {
            cap.msg_frames
                .splice(at..at, std::iter::repeat_n(o.frame, kinds.len()));
        }
        cap.msgs.splice(
            at..at,
            kinds.into_iter().map(|kind| Msg {
                t: o.t,
                stream: o.stream,
                from_speaker: o.from_speaker,
                kind,
            }),
        );
    }
    cap.oversized = list;
    Ok(())
}

/// The prefixes under an NLRI-like object: tshark keys each by its text
/// (`198.18.0.1/32`); a prefix listed twice in one message becomes an array
/// and is returned twice.
fn prefixes(v: Option<&Value>) -> Result<Vec<Net>, String> {
    let Some(Value::Object(map)) = v else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for (k, child) in map {
        let n = Net::parse(k)?;
        for _ in 0..as_list(child).len().max(1) {
            out.push(n);
        }
    }
    Ok(out)
}

/// An UPDATE, or an End-of-RIB marker (`end_of_rib`) when it carries no
/// route.
fn update_or_end_of_rib(m: &Value) -> Result<Kind, String> {
    match update(m)? {
        Kind::Update {
            withdrawn,
            announced,
        } if withdrawn.is_empty() && announced.is_empty() => Ok(match end_of_rib(m)? {
            Some(f) => Kind::EndOfRib(f),
            // An End-of-RIB of a family the judge does not track (XRd's BMP
            // sends labeled unicast's, SAFI 4).
            None => Kind::Update {
                withdrawn,
                announced,
            },
        }),
        k => Ok(k),
    }
}

/// An OPEN: notes the Extended Message capability (RFC 8654 §3, code 6)
/// in `cap`, and reads the Graceful Restart capability (code 64), of which
/// RFC 4724 §3 sends one; which of several a receiver uses is not the
/// judge's to guess.
fn open(m: &Value, stream: u64, from_speaker: bool, cap: &mut Capture) -> Result<Kind, String> {
    if let Some(h) = num(m, "bgp.open.holdtime") {
        cap.hold_times.insert((stream, from_speaker), h);
    }
    let mut caps = Vec::new();
    find_with(m, "bgp.cap.type", &mut caps);
    if caps.iter().any(|c| num(c, "bgp.cap.type") == Some(6)) {
        cap.extended.insert((stream, from_speaker));
    }
    let gr: Vec<&Value> = caps
        .iter()
        .copied()
        .filter(|c| num(c, "bgp.cap.type") == Some(64))
        .collect();
    match gr.as_slice() {
        [] => Ok(Kind::Open(None)),
        [c] => gr_cap(c).map(|g| Kind::Open(Some(g))),
        _ => Err(format!("{} Graceful Restart capabilities", gr.len())),
    }
}

/// The Graceful Restart capability (RFC 4724 §3) from tshark's fields:
/// the flags and Restart Time (`bgp.cap.gr.timers.*`), then one AFI, SAFI
/// and flags octet per family (`bgp.cap.gr.afi`, `.safi`, `.flag`), whose
/// most significant bit is the Forwarding State bit.
fn gr_cap(c: &Value) -> Result<GrCap, String> {
    let mut t = Vec::new();
    find_with(c, "bgp.cap.gr.timers.restart_time", &mut t);
    let [timers] = t.as_slice() else {
        return Err(format!(
            "Graceful Restart capability without its timers: {c}"
        ));
    };
    let bit = |k: &str| -> Result<bool, String> {
        match s(timers, k) {
            Some("1" | "True" | "true") => Ok(true),
            Some("0" | "False" | "false") => Ok(false),
            other => Err(format!("{k}: {other:?}")),
        }
    };
    let col = |k: &str| -> Vec<Option<u64>> {
        c.get(k)
            .map(as_list)
            .unwrap_or_default()
            .into_iter()
            .map(|x| {
                x.as_str().and_then(|x| {
                    x.strip_prefix("0x")
                        .map_or_else(|| x.parse().ok(), |h| u64::from_str_radix(h, 16).ok())
                })
            })
            .collect()
    };
    let (afi, safi, flag) = (
        col("bgp.cap.gr.afi"),
        col("bgp.cap.gr.safi"),
        col("bgp.cap.gr.flag"),
    );
    if afi.len() != safi.len() || afi.len() != flag.len() {
        return Err(format!("Graceful Restart families do not line up: {c}"));
    }
    let mut afs = Vec::new();
    for i in 0..afi.len() {
        match (afi[i], safi[i], flag[i]) {
            (Some(a), Some(sf), Some(fl)) => afs.push((a, sf, fl & 0x80 != 0)),
            _ => return Err(format!("Graceful Restart family {i} unreadable: {c}")),
        }
    }
    Ok(GrCap {
        restart: bit("bgp.cap.gr.timers.restart_flag")?,
        notification: bit("bgp.cap.gr.timers.notification_flag")?,
        time: num(timers, "bgp.cap.gr.timers.restart_time")
            .ok_or("Graceful Restart capability without a Restart Time")?,
        afs,
    })
}

/// The family of an UPDATE that carries no route (RFC 4724 §2): none for
/// IPv4 unicast, which has no attributes at all; otherwise its only
/// attribute is an MP_UNREACH_NLRI (code 15) with no prefix: `None` for a
/// family other than IPv4 or IPv6 unicast. Anything else empty is not an
/// End-of-RIB, and a problem.
fn end_of_rib(m: &Value) -> Result<Option<Family>, String> {
    let attrs = m
        .get("bgp.update.path_attributes")
        .and_then(|a| a.get("bgp.update.path_attribute"))
        .map(as_list)
        .unwrap_or_default();
    match attrs.as_slice() {
        [] => Ok(Some(Family::Ipv4)),
        [a] if num(a, "bgp.update.path_attribute.type_code") == Some(15) => {
            let mut afi = Vec::new();
            find_with(a, "bgp.update.path_attribute.mp_unreach_nlri.afi", &mut afi);
            let mut safi = Vec::new();
            find_with(
                a,
                "bgp.update.path_attribute.mp_unreach_nlri.safi",
                &mut safi,
            );
            let get = |v: &[&Value], k: &str| v.first().and_then(|o| num(o, k));
            match (
                get(&afi, "bgp.update.path_attribute.mp_unreach_nlri.afi"),
                get(&safi, "bgp.update.path_attribute.mp_unreach_nlri.safi"),
            ) {
                (Some(1), Some(1)) => Ok(Some(Family::Ipv4)),
                (Some(2), Some(1)) => Ok(Some(Family::Ipv6)),
                (Some(_), Some(_)) => Ok(None),
                other => Err(format!("an empty MP_UNREACH_NLRI for {other:?}")),
            }
        }
        _ => Err("an UPDATE with attributes and no route".into()),
    }
}

/// Every object under `v` (itself included) that has the key `key`.
fn find_with<'a>(v: &'a Value, key: &str, out: &mut Vec<&'a Value>) {
    match v {
        Value::Object(map) => {
            if map.contains_key(key) {
                out.push(v);
                return;
            }
            for child in map.values() {
                find_with(child, key, out);
            }
        }
        Value::Array(a) => {
            for child in a {
                find_with(child, key, out);
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_lines)]
fn update(m: &Value) -> Result<Kind, String> {
    let mut withdrawn = prefixes(m.get("bgp.update.withdrawn_routes"))?;
    let mut nlri = prefixes(m.get("bgp.update.nlri"))?;
    let mut mp_nlri = Vec::new();
    let mut origin = None;
    let mut as_path = Vec::new();
    let mut next_hop = None;
    let mut mp_next_hop = None;
    let mut med = None;
    let mut local_pref = None;
    let mut communities = Vec::new();
    let mut large = Vec::new();
    let mut other = Vec::new();
    let attrs = m
        .get("bgp.update.path_attributes")
        .and_then(|a| a.get("bgp.update.path_attribute"))
        .map(as_list)
        .unwrap_or_default();
    for a in attrs {
        let code = num(a, "bgp.update.path_attribute.type_code")
            .ok_or("a path attribute without a type code")?;
        match code {
            1 => {
                origin = Some(match num(a, "bgp.update.path_attribute.origin") {
                    Some(0) => Origin::Igp,
                    Some(1) => Origin::Egp,
                    Some(2) => Origin::Incomplete,
                    o => return Err(format!("ORIGIN {o:?}")),
                });
            }
            2 => {
                let segs = a
                    .get("bgp.update.path_attribute.as_path_segment")
                    .map(as_list)
                    .unwrap_or_default();
                for seg in segs {
                    let asns: Vec<&str> = seg
                        .get("bgp.update.path_attribute.as_path_segment.as4")
                        .or_else(|| seg.get("bgp.update.path_attribute.as_path_segment.as2"))
                        .map(as_list)
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(Value::as_str)
                        .collect();
                    match num(seg, "bgp.update.path_attribute.as_path_segment.type") {
                        Some(2) => as_path.push(asns.join(" ")),
                        Some(1) => as_path.push(format!("{{{}}}", asns.join(","))),
                        t => return Err(format!("AS_PATH segment type {t:?}")),
                    }
                }
            }
            3 => {
                next_hop = Some(
                    s(a, "bgp.update.path_attribute.next_hop")
                        .ok_or("NEXT_HOP without an address")?
                        .parse::<IpAddr>()
                        .map_err(|e| e.to_string())?,
                );
            }
            4 => med = num(a, "bgp.update.path_attribute.multi_exit_disc"),
            5 => local_pref = num(a, "bgp.update.path_attribute.local_pref"),
            8 => {
                let cs = a
                    .get("bgp.update.path_attribute.communities")
                    .and_then(|c| c.get("bgp.update.path_attribute.community"))
                    .map(as_list)
                    .unwrap_or_default();
                for c in cs {
                    let asn = num(c, "bgp.update.path_attribute.community_as");
                    let val = num(c, "bgp.update.path_attribute.community_value");
                    match (asn, val) {
                        (Some(x), Some(y)) if x <= 0xffff && y <= 0xffff => {
                            #[allow(clippy::cast_possible_truncation)]
                            communities.push(((x as u32) << 16) | y as u32);
                        }
                        // Well-known communities are decoded without the
                        // AS/value pair; keep them visible as unexpected.
                        _ => other.push(format!("community {c}")),
                    }
                }
            }
            14 => {
                let afi = num(a, "bgp.update.path_attribute.mp_reach_nlri.afi");
                // IPv6 (AFI 2) from the session; IPv4 (AFI 1) too, which
                // RFC 4760 allows and XRd's BMP Loc-RIB uses (lab/xrd-judge).
                let hop_key = match afi {
                    Some(1) => "bgp.update.path_attribute.mp_reach_nlri.next_hop.ipv4",
                    Some(2) => "bgp.update.path_attribute.mp_reach_nlri.next_hop.ipv6",
                    _ => {
                        other.push(format!("MP_REACH_NLRI AFI {afi:?}"));
                        "bgp.update.path_attribute.mp_reach_nlri.next_hop.ipv6"
                    }
                };
                let hops: Vec<IpAddr> = a
                    .get("bgp.update.path_attribute.mp_reach_nlri.next_hop_tree")
                    .and_then(|t| t.get(hop_key))
                    .map(as_list)
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(Value::as_str)
                    .filter_map(|x| x.parse().ok())
                    .collect();
                // RFC 2545 §3: the global address, then optionally a
                // link-local one.
                mp_next_hop = hops.into_iter().find(|h| match h {
                    IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) != 0xfe80,
                    IpAddr::V4(_) => true,
                });
                mp_nlri = prefixes(a.get("bgp.update.path_attribute.mp_reach_nlri"))?;
            }
            15 => {
                withdrawn.extend(prefixes(
                    a.get("bgp.update.path_attribute.mp_unreach_nlri"),
                )?);
            }
            32 => {
                // tshark 4.6 nests each value's fields (`bgp.large_communities.ga`,
                // `.ldp1`, `.ldp2`) under the attribute; find every object that
                // holds a global administrator, wherever it sits.
                let mut found = Vec::new();
                find_with(a, "bgp.large_communities.ga", &mut found);
                if found.is_empty() {
                    other.push("LARGE_COMMUNITY with no value decoded".into());
                }
                for l in found {
                    // One value per object, or, when tshark folds repeated
                    // keys of one object, parallel arrays.
                    let col = |k: &str| -> Vec<Option<u32>> {
                        l.get(k)
                            .map(as_list)
                            .unwrap_or_default()
                            .into_iter()
                            .map(|x| x.as_str().and_then(|x| x.parse().ok()))
                            .collect()
                    };
                    let (g, d1, d2) = (
                        col("bgp.large_communities.ga"),
                        col("bgp.large_communities.ldp1"),
                        col("bgp.large_communities.ldp2"),
                    );
                    if g.len() != d1.len() || g.len() != d2.len() {
                        other.push(format!("large community {l}"));
                        continue;
                    }
                    for i in 0..g.len() {
                        match (g[i], d1[i], d2[i]) {
                            (Some(g), Some(d1), Some(d2)) => large.push([g, d1, d2]),
                            _ => other.push(format!("large community {l}")),
                        }
                    }
                }
            }
            c => other.push(format!("attribute type {c}")),
        }
    }
    let mut announced = Vec::new();
    let large_set: BTreeSet<[u32; 3]> = large.iter().copied().collect();
    if large_set.len() != large.len() {
        other.push("a large community repeated (RFC 8092 §3)".into());
    }
    let base = |hop: Option<IpAddr>| -> Result<Arc<PeerRoute>, String> {
        Ok(Arc::new(PeerRoute {
            origin: origin.ok_or("announcement without ORIGIN")?,
            as_path: as_path.join(" "),
            next_hop: hop.ok_or("announcement without a next hop")?,
            med: med.and_then(|m| u32::try_from(m).ok()),
            local_pref: local_pref.and_then(|m| u32::try_from(m).ok()),
            communities: communities.iter().copied().collect(),
            large: large_set.clone(),
            other: other.clone(),
        }))
    };
    if !nlri.is_empty() {
        let r = base(next_hop)?;
        for p in nlri.drain(..) {
            announced.push((p, r.clone()));
        }
    }
    if !mp_nlri.is_empty() {
        let r = base(mp_next_hop)?;
        for p in mp_nlri {
            announced.push((p, r.clone()));
        }
    }
    Ok(Kind::Update {
        withdrawn,
        announced,
    })
}

/// `2026-12-14T14:54:46.330130000Z` (tshark 4.6's `frame.time_epoch`) or a
/// plain number of seconds (older tshark), to seconds since the epoch.
///
/// # Errors
///
/// When it is neither.
pub fn parse_time(text: &str) -> Result<f64, String> {
    if let Ok(x) = text.parse::<f64>() {
        return Ok(x);
    }
    let bad = || format!("time {text:?}");
    let body = text.strip_suffix('Z').ok_or_else(bad)?;
    let (date, time) = body.split_once('T').ok_or_else(bad)?;
    let d: Vec<i64> = date
        .split('-')
        .map(|x| x.parse().map_err(|_| bad()))
        .collect::<Result<_, _>>()?;
    let (hms, frac) = time.split_once('.').unwrap_or((time, "0"));
    let h: Vec<i64> = hms
        .split(':')
        .map(|x| x.parse().map_err(|_| bad()))
        .collect::<Result<_, _>>()?;
    if d.len() != 3 || h.len() != 3 {
        return Err(bad());
    }
    let frac: f64 = format!("0.{frac}").parse().map_err(|_| bad())?;
    // Days from the civil date (Howard Hinnant's algorithm).
    let (y, m, day) = (d[0] - i64::from(d[1] <= 2), d[1], d[2]);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    #[allow(clippy::cast_precision_loss)]
    Ok((days * 86_400 + h[0] * 3600 + h[1] * 60 + h[2]) as f64 + frac)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cut of the partition scenarios: the speaker's segment 1..58 is
    /// dropped before it crosses, its next segment and an ACK are seen
    /// first, the retransmission after. Nothing is missing.
    /// Payload counted once however often it was sent, and compared with
    /// the messages decoded: an empty Continuation is no loss, a byte no
    /// message accounts for is.
    #[test]
    fn every_payload_byte_must_belong_to_a_decoded_message() {
        let rows = [
            "3\t198.51.100.2\t1\t100\t1\tTrue\tFalse",
            "3\t198.51.100.2\t1\t100\t1\tTrue\tFalse",
            "3\t198.51.100.2\t101\t57\t1\tTrue\tFalse",
            "3\t198.51.100.1\t1\t19\t158\tTrue\tFalse",
        ];
        let (gaps, payload) = tcp_view(&rows.join("\n")).unwrap();
        assert!(gaps.is_empty());
        assert_eq!(payload[&(3, "198.51.100.2".to_owned())], 157);
        let mut cap = Capture::default();
        cap.decoded_bytes.insert((3, true), 157);
        cap.decoded_bytes.insert((3, false), 19);
        assert!(undecoded(&cap, &payload).is_empty());
        cap.decoded_bytes.insert((3, true), 100);
        let u = undecoded(&cap, &payload);
        assert_eq!(u.len(), 1, "{u:?}");
        assert!(u[0].contains("157 payload bytes, 100 decoded"));
    }

    /// tshark's JSON for a segment it began with an empty Continuation
    /// (seen after a segment it marked "window full"): no message and no
    /// problem here, since `undecoded` counts the octets it lost, and the
    /// message after it counted.
    #[test]
    fn an_empty_continuation_is_not_a_message() {
        let json = r#"[{"_source":{"layers":{
            "frame":{"frame.time_epoch":"1700000000.500000000","frame.number":"40"},
            "ip":{"ip.src":"198.51.100.2"},
            "tcp":{"tcp.stream":"3"},
            "bgp":[{"bgp.continuation":""},
                   {"bgp.length":"23","bgp.type":"2",
                    "bgp.update.withdrawn_routes":{"198.18.0.0/24":{}}}]}}}]"#;
        let cap = decode(json.as_bytes()).unwrap();
        assert!(cap.problems.is_empty(), "{:?}", cap.problems);
        assert_eq!(cap.continuations, 1);
        assert_eq!(cap.msgs.len(), 1);
        assert_eq!(cap.decoded_bytes[&(3, true)], 23);
        assert_eq!(cap.frame_bytes[&(3, true, 40)], 23);
        assert_eq!(cap.msg_frames, [40]);
    }

    /// A BGP message of `len` octets whose type octet is `ty`; the body
    /// is `ty` repeated, so two messages of one type and length are equal.
    fn bgp(len: usize, ty: u8) -> Vec<u8> {
        let mut m = vec![0xff; 16];
        m.extend_from_slice(&u16::try_from(len).unwrap().to_be_bytes());
        m.push(ty);
        m.resize(len, ty);
        m
    }

    fn seg(frame: u64, seq: u64, data: &[u8]) -> Segment {
        Segment {
            frame,
            t: f64::from(u32::try_from(frame).unwrap()),
            seq,
            data: data.to_vec(),
        }
    }

    /// Worked by hand: messages of 19, 30 and 19 octets occupy sequence
    /// [1,20), [20,50), [50,69). Frame 1 carries [1,26), frame 2 [40,69)
    /// out of order, frame 3 the hole [26,40), frame 4 frame 1 again. A
    /// receiver holds the first after frame 1 and the others after frame 3.
    #[test]
    fn messages_are_framed_from_bytes_in_the_order_a_receiver_gets_them() {
        let (a, b, c) = (bgp(19, 4), bgp(30, 2), bgp(19, 4));
        let all = [a.clone(), b.clone(), c.clone()].concat();
        let segs = [
            seg(1, 1, &all[0..25]),
            seg(2, 40, &all[39..68]),
            seg(3, 26, &all[25..39]),
            seg(4, 1, &all[0..25]),
        ];
        let got = delivered(&segs).unwrap();
        let want = [(1, a), (3, b), (3, c)];
        assert_eq!(got.len(), 3);
        for (g, (frame, bytes)) in got.iter().zip(want) {
            assert_eq!((g.frame, &g.bytes), (frame, &bytes));
        }
        // Bytes sent again must be the same bytes.
        let mut changed = segs.to_vec();
        changed[3].data[20] ^= 1;
        assert!(delivered(&changed).unwrap_err().contains("differ"));
        // A hole, and bytes that are no message, are errors.
        assert!(delivered(&segs[..2]).unwrap_err().contains("hole"));
        let mut junk = all.clone();
        junk[19] = 0;
        assert!(
            delivered(&[seg(1, 1, &junk)])
                .unwrap_err()
                .contains("no BGP message")
        );
    }

    /// A resend that spans two earlier segments is checked against both,
    /// once they have been merged into one range; and a long in-order
    /// stream is framed without comparing each segment with every earlier
    /// one (100,000 segments: quadratic work would take minutes here).
    #[test]
    fn a_resend_across_segments_is_checked_and_long_streams_stay_linear() {
        let all = [bgp(19, 4), bgp(19, 4)].concat();
        let ok = [
            seg(1, 1, &all[0..10]),
            seg(2, 11, &all[10..20]),
            seg(3, 5, &all[4..15]),
            seg(4, 21, &all[20..]),
        ];
        assert_eq!(delivered(&ok).unwrap().len(), 2);
        let mut bad = ok.to_vec();
        bad[2].data[8] ^= 1; // sequence 13, first sent in frame 2
        assert!(delivered(&bad).unwrap_err().contains("differ"));
        let long: Vec<u8> = (0..20_000).flat_map(|_| bgp(50, 2)).collect();
        let segs: Vec<Segment> = long
            .chunks(10)
            .enumerate()
            .map(|(i, c)| seg(i as u64 + 1, (i * 10) as u64 + 1, c))
            .collect();
        assert_eq!(segs.len(), 100_000);
        assert_eq!(delivered(&segs).unwrap().len(), 20_000);
    }

    /// Random messages cut into random segments, some sent twice, in a
    /// shuffled order: the messages framed are the messages sent, each
    /// in the frame that completed the bytes up to its end.
    #[test]
    fn framing_any_segmentation_gives_back_the_messages_sent() {
        let mut rng = crate::judge::scenarios::Rng::new(15);
        for _ in 0..300 {
            let msgs: Vec<Vec<u8>> = (0..=rng.below(30))
                .map(|_| bgp(19 + rng.below(200), 2 + u8::try_from(rng.below(3)).unwrap()))
                .collect();
            let all = msgs.concat();
            let mut cuts = vec![0, all.len()];
            for _ in 0..rng.below(40) {
                cuts.push(rng.below(all.len()));
            }
            cuts.sort_unstable();
            cuts.dedup();
            let mut pieces: Vec<(usize, usize)> = cuts.windows(2).map(|w| (w[0], w[1])).collect();
            for _ in 0..rng.below(4) {
                let i = rng.below(pieces.len());
                pieces.push(pieces[i]);
            }
            for i in (1..pieces.len()).rev() {
                pieces.swap(i, rng.below(i + 1));
            }
            let segs: Vec<Segment> = pieces
                .iter()
                .enumerate()
                .map(|(i, (a, b))| seg(i as u64 + 1, *a as u64 + 1, &all[*a..*b]))
                .collect();
            let got = delivered(&segs).unwrap();
            let bytes: Vec<Vec<u8>> = got.iter().map(|g| g.bytes.clone()).collect();
            assert_eq!(bytes, msgs);
            // The model: the first frame after which every octet up to the
            // message's end has arrived.
            let mut end = 0;
            for (g, m) in got.iter().zip(&msgs) {
                end += m.len();
                let first = (1..=segs.len() as u64)
                    .find(|f| {
                        let mut have = vec![false; end];
                        for s in segs.iter().filter(|s| s.frame <= *f) {
                            let a = usize::try_from(s.seq - 1).unwrap();
                            for x in have.iter_mut().take((a + s.data.len()).min(end)).skip(a) {
                                *x = true;
                            }
                        }
                        have.iter().all(|x| *x)
                    })
                    .unwrap();
                assert_eq!(g.frame, first);
            }
        }
    }

    /// The case seen at a full receive window: tshark read frame 3 as a
    /// Continuation and the second of its two messages, and lost the first.
    /// The frame is found by its octets and decoded again in place; the
    /// router's message between them, and frames tshark read right, stay.
    #[test]
    fn a_frame_tshark_read_short_is_replaced_by_its_framed_messages() {
        let (a, b, c) = (bgp(19, 4), bgp(30, 2), bgp(23, 2));
        let all = [a.clone(), b.clone(), c.clone()].concat();
        let framed = delivered(&[seg(1, 1, &all[0..25]), seg(3, 26, &all[25..])]).unwrap();
        let msg = |t: f64, from_speaker: bool, kind: Kind| Msg {
            t,
            stream: 7,
            from_speaker,
            kind,
        };
        let mut cap = Capture {
            msgs: vec![
                msg(1.0, true, Kind::Keepalive),
                msg(2.0, false, Kind::Keepalive),
                msg(3.0, true, Kind::Other(23)),
            ],
            msg_frames: vec![1, 2, 3],
            frame_bytes: BTreeMap::from([
                ((7, true, 1), 19),
                ((7, false, 2), 19),
                ((7, true, 3), 23),
            ]),
            decoded_bytes: BTreeMap::from([((7, true), 42), ((7, false), 19)]),
            ..Capture::default()
        };
        let short = short_frames(&cap, 7, true, &framed);
        assert_eq!(short, BTreeSet::from([3]));
        // One decoded entry per framed message is required, and a wrong
        // count changes nothing.
        let before = format!("{:?}", cap.msgs);
        assert!(replace_frames(&mut cap, 7, true, &framed, &short, vec![vec![]], vec![]).is_err());
        assert_eq!(format!("{:?}", cap.msgs), before);
        let kinds = vec![vec![Kind::Other(30)], vec![Kind::Other(23)]];
        replace_frames(&mut cap, 7, true, &framed, &short, kinds, vec![]).unwrap();
        let got: Vec<String> = cap
            .msgs
            .iter()
            .map(|m| format!("{} {} {:?}", m.t, m.from_speaker, m.kind))
            .collect();
        assert_eq!(
            got,
            [
                "1 true Keepalive",
                "2 false Keepalive",
                "3 true Other(30)",
                "3 true Other(23)"
            ]
        );
        assert_eq!(cap.msg_frames, [1, 2, 3, 3]);
        assert_eq!(cap.recovered, [3]);
        let payload = PayloadBytes::from([((7, SPEAKER_V4.to_string()), all.len() as u64)]);
        assert!(
            undecoded(&cap, &payload).is_empty(),
            "{:?}",
            undecoded(&cap, &payload)
        );
    }

    #[test]
    fn a_segment_sent_again_after_a_cut_is_no_gap() {
        let rows = [
            "0\t198.51.100.2\t1\t57\t1\tTrue\tFalse",
            "0\t198.51.100.1\t1\t0\t58\tTrue\tFalse",
            "0\t198.51.100.2\t100\t0\t1\tTrue\tFalse",
            "0\t198.51.100.2\t58\t42\t1\tTrue\tFalse",
            "0\t198.51.100.1\t1\t0\t100\tTrue\tFalse",
            "0\t198.51.100.2\t100\t0\t1\tTrue\tTrue",
            "0\t198.51.100.1\t1\t0\t101\tTrue\tTrue",
            "0\t198.51.100.2\t101\t0\t2\tTrue\tFalse",
        ];
        assert_eq!(uncaptured(&rows.join("\n")), Ok(vec![]));
        // Without the retransmission, 58..100 was never seen.
        let lost: Vec<&str> = rows
            .iter()
            .copied()
            .filter(|r| !r.contains("\t58\t42"))
            .collect();
        let g = uncaptured(&lost.join("\n")).unwrap();
        assert_eq!(g, vec!["stream 0 198.51.100.2: 58..100".to_owned()]);
        // The tail: the router acknowledged bytes the capture never saw.
        let tail = "0\t198.51.100.2\t1\t10\t1\tTrue\tFalse\n0\t198.51.100.1\t1\t0\t30\tTrue\tFalse";
        assert_eq!(uncaptured(tail).unwrap().len(), 1);
        // An ACK flag clear (a RST) carries no acknowledgement.
        let rst = "0\t198.51.100.2\t1\t10\t1\tTrue\tFalse\n0\t198.51.100.1\t1\t0\t0\tFalse\tFalse";
        assert_eq!(uncaptured(rst), Ok(vec![]));
        assert!(uncaptured("0\tx").is_err());
    }

    /// /32s from 100.64.0.0 on (RFC 6598), encoded (RFC 4271 §4.3).
    fn v4(n: usize, from: u32) -> Vec<u8> {
        let mut b = Vec::new();
        for i in 0..u32::try_from(n).unwrap() {
            b.push(32);
            b.extend_from_slice(&(0x6440_0000 + from + i).to_be_bytes());
        }
        b
    }

    /// /64s from 2001:db8:4000::/34 on (RFC 3849), encoded.
    fn v6(n: usize) -> Vec<u8> {
        let mut b = Vec::new();
        for i in 0..u32::try_from(n).unwrap() {
            b.push(64);
            b.extend_from_slice(&[0x20, 0x01, 0x0d, 0xb8, 0x40, 0x00]);
            b.extend_from_slice(&u16::try_from(i).unwrap().to_be_bytes());
        }
        b
    }

    /// The fields of an UPDATE, read by offset here (not by
    /// `split_update`): withdrawn routes, attributes, NLRI.
    fn fields(m: &[u8]) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let len = usize::from(u16::from_be_bytes([m[16], m[17]]));
        assert_eq!(len, m.len(), "the header's length is the message's");
        assert!(m.len() <= 4096, "a piece of {} octets", m.len());
        assert_eq!(&m[..16], &[0xff; 16]);
        assert_eq!(m[18], 2);
        let w = usize::from(u16::from_be_bytes([m[19], m[20]]));
        let a = usize::from(u16::from_be_bytes([m[21 + w], m[22 + w]]));
        (
            m[21..21 + w].to_vec(),
            m[23 + w..23 + w + a].to_vec(),
            m[23 + w + a..].to_vec(),
        )
    }

    fn attr(code: u8, value: &[u8]) -> Vec<u8> {
        let mut a = vec![0x90, code];
        a.extend_from_slice(&u16::try_from(value.len()).unwrap().to_be_bytes());
        a.extend_from_slice(value);
        a
    }

    /// ORIGIN IGP, AS_PATH 64496, NEXT_HOP 198.51.100.2 and one community.
    fn plain_attrs() -> Vec<u8> {
        let mut a = vec![0x40, 1, 1, 0];
        a.extend_from_slice(&[0x40, 2, 6, 2, 1, 0, 0, 0xfb, 0xf0]);
        a.extend_from_slice(&[0x40, 3, 4, 198, 51, 100, 2]);
        a.extend_from_slice(&[0xc0, 8, 4, 0xfb, 0xf0, 0x02, 0x9a]);
        a
    }

    #[test]
    fn an_oversized_withdrawal_splits_into_pieces_that_withdraw_the_same() {
        let w = v4(2737, 0);
        let m = message(&w, &[], &[]);
        assert!(m.len() > 4096);
        let pieces = split_update(&m).unwrap();
        assert!(pieces.len() >= 4);
        let mut all = Vec::new();
        for p in &pieces {
            let (pw, pa, pn) = fields(p);
            assert!(pa.is_empty() && pn.is_empty());
            all.extend(pw);
        }
        assert_eq!(all, w, "every withdrawn route, in order, once");
    }

    /// RFC 7606 §3(g): a second MP_UNREACH_NLRI or MP_REACH_NLRI makes an
    /// UPDATE malformed, so it is refused rather than split (splitting
    /// would keep one and lose the other's routes). A repeated attribute of
    /// any other type ("all the occurrences ... other than the first one
    /// SHALL be discarded") is carried unchanged into every piece, for the
    /// decoder to see.
    #[test]
    fn an_oversized_update_with_two_mp_attributes_is_refused() {
        let mut unreach = vec![0, 2, 1];
        unreach.extend_from_slice(&v6(300));
        let mut reach = vec![0, 2, 1, 16];
        reach.extend_from_slice(&[0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
        reach.push(0);
        reach.extend_from_slice(&v6(300));
        for code in [14u8, 15] {
            let value = if code == 14 { &reach } else { &unreach };
            let mut attrs = plain_attrs();
            attrs.extend(attr(code, value));
            attrs.extend(attr(code, value));
            let m = message(&[], &attrs, &[]);
            assert!(m.len() > 4096);
            let e = split_update(&m).unwrap_err();
            assert!(
                e.contains(&format!("attribute {code} appears more than once")),
                "{e}"
            );
        }
        // Two COMMUNITIES: kept, both, in each piece.
        let mut attrs = plain_attrs();
        attrs.extend_from_slice(&[0xc0, 8, 4, 0xfb, 0xf0, 0, 1]);
        let m = message(&[], &attrs, &v4(1100, 0));
        assert!(m.len() > 4096);
        for p in split_update(&m).unwrap() {
            assert_eq!(fields(&p).1, attrs);
        }
    }

    /// Announcements in NLRI and MP_REACH_NLRI and withdrawals in
    /// MP_UNREACH_NLRI, together: withdrawals first, every announcement
    /// with the same other attributes, and nothing lost or repeated, over
    /// many sizes.
    #[test]
    fn every_route_of_an_oversized_update_is_in_exactly_one_piece() {
        let mut rng = crate::judge::scenarios::Rng::new(9);
        for _ in 0..200 {
            let (nw, nn, nr, nu) = (
                rng.below(1200),
                rng.below(1200),
                rng.below(400),
                rng.below(400),
            );
            let w = v4(nw, 0);
            let nlri = v4(nn, 100_000);
            let reach_nlri = v6(nr);
            let unreach_nlri = v6(nu);
            let mut attrs = plain_attrs();
            let mut reach = vec![0, 2, 1, 16];
            reach
                .extend_from_slice(&[0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0x0, 0, 0, 0, 0, 0, 0, 0, 2]);
            reach.push(0);
            let reach_head = reach.len();
            reach.extend_from_slice(&reach_nlri);
            if nr > 0 {
                attrs.extend(attr(14, &reach));
            }
            let mut unreach = vec![0, 2, 1];
            unreach.extend_from_slice(&unreach_nlri);
            if nu > 0 {
                attrs.extend(attr(15, &unreach));
            }
            let m = message(&w, &attrs, if nn > 0 { &nlri } else { &[] });
            if m.len() <= 4096 || m.len() > 65_535 {
                continue;
            }
            let pieces = split_update(&m).unwrap();
            let (mut gw, mut gn, mut gr, mut gu) = (vec![], vec![], vec![], vec![]);
            let mut last_kind = 0;
            for p in &pieces {
                let (pw, pa, pn) = fields(p);
                // 1 withdrawn, 2 MP_UNREACH, 3 MP_REACH, 4 NLRI: never back.
                let kind = if !pw.is_empty() {
                    gw.extend(pw);
                    1
                } else if pa.len() > 1 && pa[1] == 15 {
                    gu.extend_from_slice(&pa[4 + 3..]);
                    2
                } else if !pn.is_empty() {
                    assert_eq!(pa, plain_attrs());
                    gn.extend(pn);
                    4
                } else {
                    let plain = plain_attrs();
                    assert_eq!(&pa[..plain.len()], &plain[..]);
                    let mp = &pa[plain.len()..];
                    assert_eq!(mp[1], 14);
                    assert_eq!(&mp[4..4 + reach_head], &reach[..reach_head]);
                    gr.extend_from_slice(&mp[4 + reach_head..]);
                    3
                };
                assert!(kind >= last_kind, "withdrawals before announcements");
                last_kind = kind;
            }
            assert_eq!(gw, w);
            assert_eq!(gn, if nn > 0 { nlri.clone() } else { vec![] });
            assert_eq!(gr, if nr > 0 { reach_nlri.clone() } else { vec![] });
            assert_eq!(gu, if nu > 0 { unreach_nlri.clone() } else { vec![] });
        }
    }

    #[test]
    fn oversized_messages_are_found_after_a_tail_and_beside_small_ones() {
        let big = message(&v4(1000, 0), &[], &[]);
        let small = message(&v4(3, 0), &[], &[]);
        let mut seg = vec![0x01, 0x02, 0x03];
        seg.extend_from_slice(&small);
        seg.extend_from_slice(&big);
        seg.extend_from_slice(&big);
        let found = oversized_in(&seg);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0], &big[..]);
        // A message cut short is not one.
        assert!(oversized_in(&big[..big.len() - 1]).is_empty());
        assert!(split_update(&small[..20]).is_err());
    }

    fn oversized(at: usize, from_speaker: bool) -> Oversized {
        Oversized {
            frame: 9,
            t: 5.0,
            stream: 1,
            from_speaker,
            length: 5000,
            at,
        }
    }

    fn upd(p: &str) -> Kind {
        Kind::Update {
            withdrawn: vec![Net::parse(p).unwrap()],
            announced: vec![],
        }
    }

    #[test]
    fn pieces_go_where_the_message_was_and_need_extended_message_from_the_receiver() {
        let msg = |t: f64| Msg {
            t,
            stream: 1,
            from_speaker: true,
            kind: Kind::Keepalive,
        };
        let mut cap = Capture {
            msgs: vec![msg(4.0), msg(6.0)],
            oversized: vec![oversized(1, true)],
            ..Capture::default()
        };
        cap.extended.insert((1, false));
        insert_oversized(
            &mut cap,
            vec![vec![upd("198.18.0.1/32"), upd("198.18.0.2/32")]],
        )
        .unwrap();
        let ts: Vec<f64> = cap.msgs.iter().map(|m| m.t).collect();
        assert_eq!(ts, vec![4.0, 5.0, 5.0, 6.0]);
        assert!(matches!(cap.msgs[1].kind, Kind::Update { .. }));
        // The speaker advertised Extended Message, the router did not.
        let mut cap = Capture {
            oversized: vec![oversized(0, true)],
            ..Capture::default()
        };
        cap.extended.insert((1, true));
        let e = insert_oversized(&mut cap, vec![vec![upd("198.18.0.1/32")]]).unwrap_err();
        assert!(e.contains("RFC 8654"), "{e}");
        // A piece that is not an UPDATE.
        let mut cap = Capture {
            oversized: vec![oversized(0, true)],
            ..Capture::default()
        };
        cap.extended.insert((1, false));
        assert!(insert_oversized(&mut cap, vec![vec![Kind::Keepalive]]).is_err());
        assert!(insert_oversized(&mut cap, vec![]).is_err());
    }

    /// tshark 4.6 `-T fields` output from a restart capture: both ends'
    /// FIN per stream; the earliest is the close.
    /// The closes pass with the sender and FIN fields: only the speaker's
    /// segments are kept, IPv4 or IPv6, FIN told from RST.
    #[test]
    fn the_speakers_own_fins_and_resets_are_told_apart() {
        let text = "1\t1797264220.646906000\t198.51.100.2\t\tTrue\n\
                    1\t1797264220.646751000\t198.51.100.1\t\tTrue\n\
                    2\t1797264225.483022000\t\t2001:db8:100::2\tFalse\n\
                    3\t1797264226.0\t\t2001:db8:100::1\tFalse\n";
        let c = speaker_closes(text).unwrap();
        assert_eq!(c.len(), 2, "{c:?}");
        assert_eq!((c[0].stream, c[0].fin), (1, true));
        assert_eq!((c[1].stream, c[1].fin), (2, false));
        // The older two-field form still gives `closes`, and no sender.
        assert!(speaker_closes("1\t1.0").is_err());
        assert!(closes(text).is_ok());
    }

    #[test]
    fn a_stream_closes_at_its_first_fin_or_rst() {
        let text = "1\t1797264220.646906000\n1\t1797264220.646751000\n\n2\t1797264225.483022000\n";
        let c = closes(text).unwrap();
        assert_eq!(c.len(), 2);
        assert!((c[&1] - 1_797_264_220.646_751).abs() < 1e-6);
        assert!(closes("x\t1.0").is_err());
        assert!(closes("1").is_err());
    }

    #[test]
    fn times_parse_in_both_formats() {
        assert_eq!(parse_time("1797260086.33").unwrap(), 1_797_260_086.33);
        // `date -u -d 2026-12-14T14:54:46Z +%s` = 1797260086.
        let t = parse_time("2026-12-14T14:54:46.330130000Z").unwrap();
        assert!((t - 1_797_260_086.330_13).abs() < 1e-6, "{t}");
        assert_eq!(parse_time("1970-01-01T00:00:00Z").unwrap(), 0.0);
        assert_eq!(parse_time("2000-03-01T00:00:00.5Z").unwrap(), 951_868_800.5);
        assert!(parse_time("yesterday").is_err());
    }

    /// A capture as tshark 4.6.9 printed it for the lab, trimmed to the
    /// fields the decoder reads: OPENs, two messages in one frame, IPv4 and
    /// IPv6 announcements, and both kinds of withdrawal.
    const SAMPLE: &str = include_str!("../../tests/fixtures/judge-tshark.json");

    #[test]
    fn the_sample_capture_decodes() {
        let cap = decode(SAMPLE.as_bytes()).unwrap();
        assert!(cap.problems.is_empty(), "{:?}", cap.problems);
        assert_eq!(cap.sessions().len(), 1);
        let mut ann = Vec::new();
        let mut wd = Vec::new();
        for m in &cap.msgs {
            if let Kind::Update {
                withdrawn,
                announced,
            } = &m.kind
                && m.from_speaker
            {
                wd.extend(withdrawn.iter().map(ToString::to_string));
                ann.extend(announced.iter().map(|(p, r)| (p.to_string(), r.clone())));
            }
        }
        assert_eq!(wd, vec!["198.18.0.1/32", "2001:db8:1::/48"]);
        let v4 = &ann.iter().find(|(p, _)| p == "198.18.0.1/32").unwrap().1;
        assert_eq!(v4.as_path, "64496");
        assert_eq!(v4.next_hop.to_string(), "198.51.100.2");
        assert_eq!(
            v4.communities.iter().copied().collect::<Vec<_>>(),
            vec![
                super::super::model::community(64496, 100),
                super::super::model::community(64496, 666)
            ]
        );
        let v6 = &ann.iter().find(|(p, _)| p == "2001:db8:1::/48").unwrap().1;
        assert_eq!(v6.next_hop.to_string(), "2001:db8:100::2");
        assert_eq!(
            v6.communities.iter().copied().collect::<Vec<_>>(),
            vec![super::super::model::community(64496, 5)]
        );
        assert_eq!(v6.med, None);
        assert_eq!(v6.local_pref, None);
        assert!(v6.other.is_empty());
    }

    /// MED, LOCAL_PREF and large communities, with tshark 4.6.9's field
    /// names (`tshark -G fields`), which ironbgpd does not send an eBGP peer
    /// in the lab and so the captured sample cannot show.
    #[test]
    fn med_local_pref_and_large_communities_decode() {
        let frame = serde_json::json!([{"_source": {"layers": {
            "frame": {"frame.time_epoch": "1.0"},
            "ip": {"ip.src": "198.51.100.2"},
            "tcp": {"tcp.stream": "0"},
            "bgp": {"bgp.type": "2",
                "bgp.update.path_attributes": {"bgp.update.path_attribute": [
                    {"bgp.update.path_attribute.type_code": "1", "bgp.update.path_attribute.origin": "2"},
                    {"bgp.update.path_attribute.type_code": "2"},
                    {"bgp.update.path_attribute.type_code": "3", "bgp.update.path_attribute.next_hop": "198.51.100.2"},
                    {"bgp.update.path_attribute.type_code": "4", "bgp.update.path_attribute.multi_exit_disc": "7"},
                    {"bgp.update.path_attribute.type_code": "5", "bgp.update.path_attribute.local_pref": "300"},
                    {"bgp.update.path_attribute.type_code": "32", "bgp.large_communities": {
                        "bgp.large_communities.ga": ["64496", "64496"],
                        "bgp.large_communities.ldp1": ["1", "1"],
                        "bgp.large_communities.ldp2": ["2", "3"]}}
                ]},
                "bgp.update.nlri": {"198.18.0.0/24": {}}}
        }}}]);
        let cap = decode(frame.to_string().as_bytes()).unwrap();
        let Kind::Update { announced, .. } = &cap.msgs[0].kind else {
            panic!()
        };
        let r = &announced[0].1;
        assert_eq!(
            (r.med, r.local_pref, r.origin),
            (Some(7), Some(300), Origin::Incomplete)
        );
        assert_eq!(
            r.large.iter().copied().collect::<Vec<_>>(),
            vec![[64496, 1, 2], [64496, 1, 3]]
        );
        assert!(r.other.is_empty(), "{:?}", r.other);
    }

    #[test]
    fn an_unknown_attribute_is_kept_as_a_difference() {
        let frame = serde_json::json!([{"_source": {"layers": {
            "frame": {"frame.time_epoch": "1.0"},
            "ip": {"ip.src": "198.51.100.2"},
            "tcp": {"tcp.stream": "0"},
            "bgp": {"bgp.type": "2",
                "bgp.update.path_attributes": {"bgp.update.path_attribute": [
                    {"bgp.update.path_attribute.type_code": "1", "bgp.update.path_attribute.origin": "0"},
                    {"bgp.update.path_attribute.type_code": "2"},
                    {"bgp.update.path_attribute.type_code": "3", "bgp.update.path_attribute.next_hop": "198.51.100.2"},
                    {"bgp.update.path_attribute.type_code": "6"}
                ]},
                "bgp.update.nlri": {"198.18.0.0/24": {}}}
        }}}]);
        let cap = decode(frame.to_string().as_bytes()).unwrap();
        let Kind::Update { announced, .. } = &cap.msgs[0].kind else {
            panic!()
        };
        assert_eq!(announced[0].1.other, vec!["attribute type 6".to_owned()]);
    }

    #[test]
    fn a_message_without_a_type_is_a_problem_not_a_skip() {
        let frame = serde_json::json!([{"_source": {"layers": {
            "frame": {"frame.time_epoch": "1.0"},
            "tcp": {"tcp.stream": "0"},
            "bgp": {"bgp.length": "40"}
        }}}]);
        let cap = decode(frame.to_string().as_bytes()).unwrap();
        assert_eq!(cap.problems.len(), 1);
    }

    /// tshark 4.6's fields for the speaker's capability, as captured in the
    /// lab (2026-12-15): flags and timers 0x4078 (RFC 4724 §3: R is the most
    /// significant bit, then RFC 8538's N; a Restart Time of 0x078 = 120),
    /// then IPv4 and IPv6 unicast with flags 0x80 (F, the most significant
    /// bit). One family comes as plain strings, not lists.
    #[test]
    fn the_graceful_restart_capability_is_read_as_sent() {
        let two: Value = serde_json::from_str(
            r#"{"bgp.cap.type": "64", "bgp.cap.length": "10", "bgp.cap.gr.timers": "0x4078",
                "bgp.cap.gr.timers_tree": {"bgp.cap.gr.timers.restart_flag": "0",
                  "bgp.cap.gr.timers.notification_flag": "1", "bgp.cap.gr.timers.restart_time": "120"},
                "bgp.cap.gr.afi": ["1", "2"], "bgp.cap.gr.safi": ["1", "1"],
                "bgp.cap.gr.flag": ["0x80", "0x00"]}"#,
        )
        .unwrap();
        let g = gr_cap(&two).unwrap();
        assert!(!g.restart && g.notification);
        assert_eq!(g.time, 120);
        assert_eq!(g.forwarding(Family::Ipv4), Some(true));
        assert_eq!(g.forwarding(Family::Ipv6), Some(false));
        let one: Value = serde_json::from_str(
            r#"{"bgp.cap.type": "64", "bgp.cap.gr.timers_tree": {"bgp.cap.gr.timers.restart_flag": "1",
                  "bgp.cap.gr.timers.notification_flag": "0", "bgp.cap.gr.timers.restart_time": "90"},
                "bgp.cap.gr.afi": "2", "bgp.cap.gr.safi": "1", "bgp.cap.gr.flag": "0x80"}"#,
        )
        .unwrap();
        let g = gr_cap(&one).unwrap();
        assert!(g.restart && !g.notification);
        assert_eq!(g.afs, vec![(2, 1, true)]);
        assert_eq!(g.forwarding(Family::Ipv4), None);
        // Helper mode only (RFC 4724 §4: no family), as XR sends without
        // `bgp graceful-restart`.
        let none: Value = serde_json::from_str(
            r#"{"bgp.cap.type": "64", "bgp.cap.gr.timers_tree": {"bgp.cap.gr.timers.restart_flag": "0",
                  "bgp.cap.gr.timers.notification_flag": "0", "bgp.cap.gr.timers.restart_time": "0"}}"#,
        )
        .unwrap();
        assert!(gr_cap(&none).unwrap().afs.is_empty());
        // Families that do not line up are a problem, not a guess.
        let bad: Value = serde_json::from_str(
            r#"{"bgp.cap.type": "64", "bgp.cap.gr.timers_tree": {"bgp.cap.gr.timers.restart_flag": "0",
                  "bgp.cap.gr.timers.notification_flag": "0", "bgp.cap.gr.timers.restart_time": "0"},
                "bgp.cap.gr.afi": ["1", "2"], "bgp.cap.gr.safi": "1", "bgp.cap.gr.flag": "0x80"}"#,
        )
        .unwrap();
        assert!(gr_cap(&bad).is_err());
    }

    /// RFC 4724 §2: IPv4 unicast's End-of-RIB is an UPDATE with nothing in
    /// it; another family's has only an empty MP_UNREACH_NLRI of it. tshark
    /// 4.6's fields as captured.
    #[test]
    fn end_of_rib_markers_are_told_by_family() {
        let v4: Value = serde_json::from_str(
            r#"{"bgp.length": "23", "bgp.type": "2", "bgp.update.withdrawn_routes.length": "0",
                "bgp.update.path_attributes.length": "0"}"#,
        )
        .unwrap();
        assert!(matches!(
            update_or_end_of_rib(&v4),
            Ok(Kind::EndOfRib(Family::Ipv4))
        ));
        let mp = |afi: &str, safi: &str| -> Value {
            serde_json::from_str(&format!(
                r#"{{"bgp.length": "29", "bgp.type": "2", "bgp.update.withdrawn_routes.length": "0",
                    "bgp.update.path_attributes.length": "6", "bgp.update.path_attributes": {{
                    "bgp.update.path_attribute": {{"bgp.update.path_attribute.type_code": "15",
                    "bgp.update.path_attribute.mp_unreach_nlri.afi": "{afi}",
                    "bgp.update.path_attribute.mp_unreach_nlri.safi": "{safi}",
                    "bgp.update.path_attribute.mp_unreach_nlri": ""}}}}}}"#
            ))
            .unwrap()
        };
        assert!(matches!(
            update_or_end_of_rib(&mp("2", "1")),
            Ok(Kind::EndOfRib(Family::Ipv6))
        ));
        assert!(matches!(
            update_or_end_of_rib(&mp("1", "1")),
            Ok(Kind::EndOfRib(Family::Ipv4))
        ));
        // Labeled unicast (SAFI 4), which XRd's BMP marks: not a family the
        // judge tracks, so an empty UPDATE that changes nothing.
        assert!(matches!(
            update_or_end_of_rib(&mp("1", "4")),
            Ok(Kind::Update { withdrawn, announced }) if withdrawn.is_empty() && announced.is_empty()
        ));
    }

    /// RFC 4271 §4.2: the OPEN's Hold Time, as tshark 4.6 names it
    /// (`bgp.open.holdtime`, as captured at XRd, 2026-12-15).
    #[test]
    fn the_open_hold_time_is_kept_per_side() {
        let m: Value = serde_json::from_str(
            r#"{"bgp.type": "1", "bgp.open.version": "4", "bgp.open.myas": "64496",
                "bgp.open.holdtime": "90", "bgp.open.identifier": "198.51.100.2"}"#,
        )
        .unwrap();
        let mut cap = Capture::default();
        assert!(matches!(open(&m, 3, true, &mut cap), Ok(Kind::Open(None))));
        assert_eq!(cap.hold_times.get(&(3, true)), Some(&90));
        assert_eq!(cap.hold_times.get(&(3, false)), None);
    }

    // ---- Survivors of cargo-mutants (#617). ----

    /// The path attributes of an UPDATE, walked here by their own framing
    /// (RFC 4271 §4.3: flags, type, a length of one octet, or two with the
    /// Extended Length bit 0x10), independently of `split_update`: each
    /// attribute's type and value.
    fn walk_attrs(mut a: &[u8]) -> Vec<(u8, Vec<u8>)> {
        let mut out = Vec::new();
        while !a.is_empty() {
            let (hl, vl) = if a[0] & 0x10 != 0 {
                (4, usize::from(u16::from_be_bytes([a[2], a[3]])))
            } else {
                (3, usize::from(a[2]))
            };
            out.push((a[1], a[hl..hl + vl].to_vec()));
            a = &a[hl + vl..];
        }
        out
    }

    /// `n` encoded prefixes (RFC 4271 §4.3) of random lengths up to `max`
    /// bits, with random octets.
    fn random_prefixes(rng: &mut crate::judge::scenarios::Rng, n: usize, max: usize) -> Vec<u8> {
        let mut b = Vec::new();
        for _ in 0..n {
            let bits = rng.below(max + 1);
            b.push(u8::try_from(bits).unwrap());
            for _ in 0..bits.div_ceil(8) {
                b.push(u8::try_from(rng.below(256)).unwrap());
            }
        }
        b
    }

    /// The contract of `split_update`, over random UPDATEs with every kind
    /// of route at once, prefixes of every length, next hops of 16 and 32
    /// octets (RFC 2545 §3), and other attributes of both length forms,
    /// zero-length ones included: every piece is a whole UPDATE of at most
    /// 4,096 octets that carries at least one route (an UPDATE with none is
    /// an End-of-RIB, RFC 4724 §2); withdrawn routes, MP_UNREACH_NLRI,
    /// MP_REACH_NLRI and NLRI pieces come in that order (RFC 4271 §9, RFC
    /// 7606 §5.3); each MP attribute keeps its header (AFI, SAFI, and for
    /// MP_REACH_NLRI the next hop and the reserved octet, RFC 4760 §3);
    /// announcements keep every other attribute unchanged; and the routes
    /// of each kind, in order, are exactly the original's. Counts are large
    /// enough that every kind fills more than one piece.
    #[test]
    fn split_pieces_are_whole_updates_that_say_the_same() {
        let mut rng = crate::judge::scenarios::Rng::new(617);
        let mut tested = 0;
        for _ in 0..300 {
            let counts = [
                rng.below(1500),
                rng.below(1500),
                rng.below(1200),
                rng.below(1200),
            ];
            let w = random_prefixes(&mut rng, counts[0], 32);
            let nlri = random_prefixes(&mut rng, counts[1], 32);
            let reach_routes = random_prefixes(&mut rng, counts[2], 128);
            let unreach_routes = random_prefixes(&mut rng, counts[3], 128);
            let mut others = plain_attrs();
            // An optional transitive attribute with an extended length,
            // and ATOMIC_AGGREGATE (length 0, RFC 4271 §5.1.6) last in one
            // form or the other.
            let filler = vec![0xab; rng.below(300)];
            others.extend(attr(0xff, &filler));
            match rng.below(3) {
                0 => others.extend_from_slice(&[0x40, 6, 0]),
                1 => others.extend_from_slice(&[0x50, 6, 0, 0]),
                _ => {}
            }
            let mut attrs = others.clone();
            let nh_len = if rng.below(2) == 0 { 16 } else { 32 };
            let mut reach_head = vec![0, 2, 1, u8::try_from(nh_len).unwrap()];
            reach_head.extend((0..nh_len).map(|i| u8::try_from(i).unwrap()));
            reach_head.push(0);
            if !reach_routes.is_empty() {
                let mut v = reach_head.clone();
                v.extend_from_slice(&reach_routes);
                attrs.extend(attr(14, &v));
            }
            if !unreach_routes.is_empty() {
                let mut v = vec![0, 2, 1];
                v.extend_from_slice(&unreach_routes);
                attrs.extend(attr(15, &v));
            }
            let m = message(&w, &attrs, &nlri);
            if m.len() <= 4096 || m.len() > 65_535 || attrs.len() > 65_535 {
                continue;
            }
            tested += 1;
            let pieces = split_update(&m).unwrap();
            let (mut gw, mut gu, mut gr, mut gn) = (vec![], vec![], vec![], vec![]);
            let mut last_kind = 0;
            for p in &pieces {
                let (pw, pa, pn) = fields(p);
                let list = walk_attrs(&pa);
                let kind = if !pw.is_empty() {
                    assert!(pa.is_empty() && pn.is_empty());
                    gw.extend(pw);
                    1
                } else if let [(15, v)] = list.as_slice() {
                    assert!(pn.is_empty());
                    assert_eq!(&v[..3], &[0, 2, 1]);
                    assert!(v.len() > 3, "an MP_UNREACH_NLRI piece with no route");
                    gu.extend_from_slice(&v[3..]);
                    2
                } else if !pn.is_empty() {
                    assert_eq!(pa, others);
                    gn.extend(pn);
                    4
                } else {
                    assert_eq!(&pa[..others.len()], &others[..]);
                    let mp = walk_attrs(&pa[others.len()..]);
                    let [(14, v)] = mp.as_slice() else {
                        panic!("a piece with no route: {mp:?}");
                    };
                    assert_eq!(&v[..reach_head.len()], &reach_head[..]);
                    assert!(
                        v.len() > reach_head.len(),
                        "an MP_REACH_NLRI piece with no route"
                    );
                    gr.extend_from_slice(&v[reach_head.len()..]);
                    3
                };
                assert!(kind >= last_kind, "withdrawals before announcements");
                last_kind = kind;
            }
            assert_eq!((gw, gu, gr, gn), (w, unreach_routes, reach_routes, nlri));
        }
        assert!(tested > 100, "{tested}");
    }

    /// The attributes of an announcement leave `room` octets for NLRI in a
    /// 4,096-octet piece (19 header + 2 + 2 lengths, the rest attributes):
    /// ORIGIN, AS_PATH, NEXT_HOP, a community, and an optional attribute
    /// sized to fit.
    fn leaving(room: usize) -> Vec<u8> {
        let mut a = plain_attrs();
        let fill = 4096 - 23 - room - a.len() - 4;
        a.extend(attr(0xff, &vec![0xab; fill]));
        a
    }

    /// A /32 is 5 octets of NLRI. With exactly 5 octets of room each piece
    /// is one route and exactly 4,096 octets; with 4 no piece can hold a
    /// route, and the UPDATE is refused rather than split into pieces too
    /// long, or empty.
    #[test]
    fn a_piece_fills_its_room_exactly_and_never_past_it() {
        let nlri = v4(3, 0);
        let attrs = leaving(5);
        let pieces = split_update(&message(&[], &attrs, &nlri)).unwrap();
        assert_eq!(pieces.len(), 3);
        for (i, p) in pieces.iter().enumerate() {
            assert_eq!(p.len(), 4096);
            let (_, pa, pn) = fields(p);
            assert_eq!(pa, attrs);
            assert_eq!(pn, nlri[i * 5..i * 5 + 5]);
        }
        let e = split_update(&message(&[], &leaving(4), &nlri)).unwrap_err();
        assert!(e.contains("a prefix larger than a message"), "{e}");
    }

    /// The shortest prefixes at the boundary. RFC 4271 §4.3 encodes
    /// 0.0.0.0/0 as one octet (`[0]`) and 192.0.0.0/8 as two (`[8, 192]`);
    /// §4.1 caps a message at 4,096 octets. With 2 octets of room the two
    /// prefixes (3 octets) cannot share a piece: each goes alone, and neither
    /// piece passes 4,096 octets.
    #[test]
    fn a_one_octet_prefix_and_its_neighbour_never_overfill_a_piece() {
        let nlri = [0u8, 8, 192];
        let attrs = leaving(2);
        let pieces = split_update(&message(&[], &attrs, &nlri)).unwrap();
        let got: Vec<(usize, Vec<u8>)> = pieces.iter().map(|p| (p.len(), fields(p).2)).collect();
        assert_eq!(got, vec![(4095, vec![0]), (4096, vec![8, 192])]);
    }

    /// A zero-length attribute is a whole attribute (ATOMIC_AGGREGATE,
    /// RFC 4271 §5.1.6, "length 0"), in either length form; an attribute
    /// header cut short is malformed, and refused, not read past.
    #[test]
    fn attribute_headers_are_read_to_their_last_octet_and_no_further() {
        let nlri = v4(1000, 0);
        for tail in [&[0x40u8, 6, 0][..], &[0x50, 6, 0, 0]] {
            let mut attrs = plain_attrs();
            attrs.extend_from_slice(tail);
            for p in split_update(&message(&[], &attrs, &nlri)).unwrap() {
                assert_eq!(fields(&p).1, attrs);
            }
        }
        for tail in [&[0x40u8][..], &[0x40, 6], &[0x50, 6, 0], &[0x40, 6, 1]] {
            let mut attrs = plain_attrs();
            attrs.extend_from_slice(tail);
            let e = split_update(&message(&[], &attrs, &nlri)).unwrap_err();
            assert!(e.contains("an attribute"), "{tail:?}: {e}");
        }
    }

    /// RFC 8654 §4: a BGP Extended Message may exceed 4,096 octets; one of
    /// 4,096 is an ordinary message. Both where the bytes are searched for
    /// one, and where tshark leaves a message without a type: above 4,096
    /// that is an oversized message to decode later, at 4,096 or below a
    /// problem.
    #[test]
    fn an_oversized_message_is_one_longer_than_4096_octets() {
        assert!(oversized_in(&bgp(4096, 2)).is_empty());
        assert_eq!(oversized_in(&bgp(4097, 2)).len(), 1);
        let untyped = |len: u64| {
            let frame = serde_json::json!([{"_source": {"layers": {
                "frame": {"frame.time_epoch": "1.0", "frame.number": "5"},
                "ip": {"ip.src": "198.51.100.2"},
                "tcp": {"tcp.stream": "0"},
                "bgp": {"bgp.length": len.to_string()}
            }}}]);
            decode(frame.to_string().as_bytes()).unwrap()
        };
        let cap = untyped(4097);
        assert_eq!((cap.oversized.len(), cap.problems.len()), (1, 0));
        assert_eq!(cap.oversized[0].length, 4097);
        let cap = untyped(4096);
        assert_eq!((cap.oversized.len(), cap.problems.len()), (0, 1));
    }

    /// RFC 4271 §4.1: "Length: ... The value of the Length field MUST
    /// always be at least 19 and no greater than 4096" (65,535 with RFC
    /// 8654). Bytes that end in part of a header, a length under 19, or a
    /// length past the bytes are refused, not read past.
    #[test]
    fn malformed_framing_is_refused() {
        let one = |bytes: &[u8]| delivered(&[seg(1, 1, bytes)]);
        let mut tail = bgp(19, 4);
        tail.extend_from_slice(&[0xff; 5]);
        let e = one(&tail).unwrap_err();
        assert!(e.contains("no BGP message at sequence 20"), "{e}");
        let mut short = vec![0xff; 16];
        short.extend_from_slice(&[0, 10, 4]);
        let e = one(&short).unwrap_err();
        assert!(e.contains("a 10-octet message at sequence 1"), "{e}");
        let mut long = bgp(50, 2);
        long[17] = 100;
        let e = one(&long).unwrap_err();
        assert!(e.contains("a 100-octet message at sequence 1"), "{e}");
    }

    /// A frame of which tshark read nothing, or only its NOTIFICATION, whose
    /// messages are decoded again: the NOTIFICATION keeps its codes, at the
    /// frame's time, once; another session's stays.
    #[test]
    fn a_recovered_notification_keeps_its_codes() {
        let all = [bgp(19, 4), bgp(28, 3)].concat();
        let framed = delivered(&[seg(5, 1, &all)]).unwrap();
        let t = framed[0].t;
        let notice = |t: f64, stream: u64, subcode: u8| Notice {
            t,
            stream,
            from_speaker: false,
            code: 6,
            subcode,
            inner: None,
        };
        let kinds = || vec![vec![Kind::Keepalive], vec![Kind::Notification]];
        for read in [false, true] {
            let mut cap = Capture {
                notices: vec![notice(t, 8, 2)],
                ..Capture::default()
            };
            if read {
                cap.notices.push(notice(t, 7, 1));
                cap.msgs.push(Msg {
                    t,
                    stream: 7,
                    from_speaker: false,
                    kind: Kind::Notification,
                });
                cap.msg_frames.push(5);
                cap.frame_bytes.insert((7, false, 5), 28);
                cap.decoded_bytes.insert((7, false), 28);
            }
            let short = short_frames(&cap, 7, false, &framed);
            assert_eq!(short, BTreeSet::from([5]));
            // Its codes missing is an error, and changes nothing.
            assert!(replace_frames(&mut cap, 7, false, &framed, &short, kinds(), vec![]).is_err());
            // The time and stream are those of the file it was decoded from.
            let again = vec![notice(0.0, 0, 1)];
            replace_frames(&mut cap, 7, false, &framed, &short, kinds(), again).unwrap();
            assert_eq!(cap.notices, [notice(t, 8, 2), notice(t, 7, 1)]);
        }
    }

    /// The octets `replace_frames` puts in place count as decoded however
    /// the replaced frame sits among the others: a frame after it holding
    /// another message of the same side, or none.
    #[test]
    fn replaced_octets_count_as_decoded_before_a_later_frame() {
        let (a, b, c, d) = (bgp(19, 4), bgp(30, 2), bgp(23, 2), bgp(19, 4));
        let all = [a.clone(), b, c, d].concat();
        let framed = delivered(&[
            seg(1, 1, &all[0..25]),
            seg(3, 26, &all[25..72]),
            seg(4, 73, &all[72..]),
        ])
        .unwrap();
        let msg = |t: f64, kind: Kind| Msg {
            t,
            stream: 7,
            from_speaker: true,
            kind,
        };
        let mut cap = Capture {
            msgs: vec![
                msg(1.0, Kind::Keepalive),
                msg(3.0, Kind::Other(23)),
                msg(4.0, Kind::Keepalive),
            ],
            msg_frames: vec![1, 3, 4],
            frame_bytes: BTreeMap::from([
                ((7, true, 1), 19),
                ((7, true, 3), 23),
                ((7, true, 4), 19),
            ]),
            decoded_bytes: BTreeMap::from([((7, true), 61)]),
            ..Capture::default()
        };
        let short = short_frames(&cap, 7, true, &framed);
        assert_eq!(short, BTreeSet::from([3]));
        let kinds = vec![vec![Kind::Other(30)], vec![Kind::Other(23)]];
        replace_frames(&mut cap, 7, true, &framed, &short, kinds, vec![]).unwrap();
        assert_eq!(cap.msg_frames, [1, 3, 3, 4]);
        let payload = PayloadBytes::from([((7, SPEAKER_V4.to_string()), all.len() as u64)]);
        assert_eq!(undecoded(&cap, &payload), Vec::<String>::new());

        // The last frame, of which tshark decoded nothing: its messages go
        // after every other, and count too.
        let all = [a, bgp(30, 2)].concat();
        let framed = delivered(&[seg(1, 1, &all[0..19]), seg(5, 20, &all[19..])]).unwrap();
        let mut cap = Capture {
            msgs: vec![msg(1.0, Kind::Keepalive)],
            msg_frames: vec![1],
            frame_bytes: BTreeMap::from([((7, true, 1), 19)]),
            decoded_bytes: BTreeMap::from([((7, true), 19)]),
            ..Capture::default()
        };
        let short = short_frames(&cap, 7, true, &framed);
        assert_eq!(short, BTreeSet::from([5]));
        replace_frames(
            &mut cap,
            7,
            true,
            &framed,
            &short,
            vec![vec![Kind::Other(30)]],
            vec![],
        )
        .unwrap();
        assert_eq!(cap.msg_frames, [1, 5]);
        let payload = PayloadBytes::from([((7, SPEAKER_V4.to_string()), all.len() as u64)]);
        assert_eq!(undecoded(&cap, &payload), Vec::<String>::new());
    }

    /// A ROUTE-REFRESH names its family by AFI (RFC 2918 §3: "AFI: Address
    /// Family Identifier (16 bit)"; 1 IPv4, 2 IPv6): `judge.churn` allows
    /// a re-advertisement of that family only.
    #[test]
    fn a_route_refresh_is_read_with_its_family() {
        let rr = |afi: &str| {
            let frame = serde_json::json!([{"_source": {"layers": {
                "frame": {"frame.time_epoch": "1.0"},
                "ip": {"ip.src": "198.51.100.1"},
                "tcp": {"tcp.stream": "0"},
                "bgp": {"bgp.length": "23", "bgp.type": "5", "bgp.route_refresh.afi": afi,
                        "bgp.route_refresh.safi": "1"}
            }}}]);
            decode(frame.to_string().as_bytes()).unwrap().msgs[0]
                .kind
                .clone()
        };
        assert!(matches!(rr("1"), Kind::RouteRefresh(Some(Family::Ipv4))));
        assert!(matches!(rr("2"), Kind::RouteRefresh(Some(Family::Ipv6))));
        assert!(matches!(rr("25"), Kind::RouteRefresh(None)));
    }

    /// The captured OPENs (tshark 4.6, the sample capture): capabilities
    /// come as a list, under one optional parameter (the speaker's) or one
    /// parameter each (the router's). Both advertised Extended Message
    /// (RFC 8654 §3, code 6) and Graceful Restart (RFC 4724 §3, code 64).
    /// Without code 6 an OPEN advertises no Extended Message, whatever
    /// else it carries.
    #[test]
    fn capabilities_are_found_in_lists_and_extended_message_only_by_its_code() {
        let cap = decode(SAMPLE.as_bytes()).unwrap();
        let opens: Vec<&Msg> = cap
            .msgs
            .iter()
            .filter(|m| matches!(m.kind, Kind::Open(_)))
            .collect();
        assert!(opens.iter().any(|m| m.from_speaker) && opens.iter().any(|m| !m.from_speaker));
        for m in opens {
            assert!(cap.extended.contains(&(m.stream, m.from_speaker)), "{m:?}");
            assert!(
                matches!(&m.kind, Kind::Open(Some(_))),
                "no Graceful Restart capability read: {m:?}"
            );
        }
        let m: Value = serde_json::from_str(
            r#"{"bgp.type": "1", "bgp.open.holdtime": "90", "bgp.open.opt": {"bgp.open.opt.param": {
                "bgp.cap": [{"bgp.cap.type": "1"}, {"bgp.cap.type": "2"}, {"bgp.cap.type": "65"}]}}}"#,
        )
        .unwrap();
        let mut c = Capture::default();
        assert!(matches!(open(&m, 1, true, &mut c), Ok(Kind::Open(None))));
        assert!(c.extended.is_empty());
    }

    /// Columns of a Graceful Restart capability or of a LARGE_COMMUNITY
    /// that do not line up are a problem to report, not an index to read
    /// past.
    #[test]
    fn columns_that_do_not_line_up_are_a_problem_not_a_panic() {
        let gr: Value = serde_json::from_str(
            r#"{"bgp.cap.type": "64", "bgp.cap.gr.timers_tree": {"bgp.cap.gr.timers.restart_flag": "0",
                  "bgp.cap.gr.timers.notification_flag": "0", "bgp.cap.gr.timers.restart_time": "0"},
                "bgp.cap.gr.afi": ["1", "2"], "bgp.cap.gr.safi": ["1", "1"], "bgp.cap.gr.flag": "0x80"}"#,
        )
        .unwrap();
        assert!(gr_cap(&gr).is_err());
        let large: Value = serde_json::from_str(
            r#"{"bgp.type": "2", "bgp.update.path_attributes": {"bgp.update.path_attribute": [
                {"bgp.update.path_attribute.type_code": "1", "bgp.update.path_attribute.origin": "0"},
                {"bgp.update.path_attribute.type_code": "3", "bgp.update.path_attribute.next_hop": "198.51.100.2"},
                {"bgp.update.path_attribute.type_code": "32", "bgp.large_communities": {
                    "bgp.large_communities.ga": ["64496", "64496"],
                    "bgp.large_communities.ldp1": ["1", "1"],
                    "bgp.large_communities.ldp2": "2"}}]},
                "bgp.update.nlri": {"198.18.0.0/24": {}}}"#,
        )
        .unwrap();
        let Ok(Kind::Update { announced, .. }) = update(&large) else {
            panic!()
        };
        assert!(announced[0].1.large.is_empty());
        assert_eq!(announced[0].1.other.len(), 1);
        assert!(announced[0].1.other[0].starts_with("large community"));
    }

    /// RFC 1997: a community is "the first two octets ... the AS" and "the
    /// last two octets": a value that does not fit two octets is no
    /// community of that form, and is kept visible as a difference.
    #[test]
    fn a_community_half_wider_than_two_octets_is_a_difference() {
        let with = |asn: &str, value: &str| {
            let v: Value = serde_json::from_str(&format!(
                r#"{{"bgp.type": "2", "bgp.update.path_attributes": {{"bgp.update.path_attribute": [
                    {{"bgp.update.path_attribute.type_code": "1", "bgp.update.path_attribute.origin": "0"}},
                    {{"bgp.update.path_attribute.type_code": "3", "bgp.update.path_attribute.next_hop": "198.51.100.2"}},
                    {{"bgp.update.path_attribute.type_code": "8", "bgp.update.path_attribute.communities": {{
                        "bgp.update.path_attribute.community": {{
                        "bgp.update.path_attribute.community_as": "{asn}",
                        "bgp.update.path_attribute.community_value": "{value}"}}}}}}]}},
                    "bgp.update.nlri": {{"198.18.0.0/24": {{}}}}}}"#
            ))
            .unwrap();
            let Ok(Kind::Update { announced, .. }) = update(&v) else {
                panic!()
            };
            let r = announced[0].1.clone();
            (r.communities.len(), r.other.len())
        };
        assert_eq!(with("65535", "65535"), (1, 0));
        assert_eq!(with("65536", "1"), (0, 1));
        assert_eq!(with("1", "65536"), (0, 1));
    }

    /// RFC 2545 §3: the Next Hop field holds "the global IPv6 address of
    /// the next hop, potentially followed by the link-local IPv6 address".
    /// The route's next hop is the global one; a field with a link-local
    /// address only has none.
    #[test]
    fn an_ipv6_next_hop_is_the_global_address() {
        let hop = |hops: &[&str]| {
            let v = serde_json::json!({"bgp.type": "2", "bgp.update.path_attributes": {"bgp.update.path_attribute": [
                {"bgp.update.path_attribute.type_code": "1", "bgp.update.path_attribute.origin": "0"},
                {"bgp.update.path_attribute.type_code": "14",
                 "bgp.update.path_attribute.mp_reach_nlri.afi": "2",
                 "bgp.update.path_attribute.mp_reach_nlri.next_hop_tree": {
                    "bgp.update.path_attribute.mp_reach_nlri.next_hop.ipv6": hops},
                 "bgp.update.path_attribute.mp_reach_nlri": {"2001:db8:1::/48": {}}}]}});
            update(&v).map(|k| match k {
                Kind::Update { announced, .. } => announced[0].1.next_hop.to_string(),
                other => panic!("{other:?}"),
            })
        };
        assert_eq!(
            hop(&["2001:db8:100::2", "fe80::1"]).unwrap(),
            "2001:db8:100::2"
        );
        assert_eq!(
            hop(&["fe80::1", "2001:db8:100::2"]).unwrap(),
            "2001:db8:100::2"
        );
        assert_eq!(
            hop(&["febf::1", "2001:db8:100::2"]).unwrap(),
            "2001:db8:100::2"
        );
        assert_eq!(hop(&["fec0::1"]).unwrap(), "fec0::1");
        assert!(
            hop(&["fe80::1"])
                .unwrap_err()
                .contains("without a next hop")
        );
    }

    /// Civil dates to seconds since the epoch, worked independently (`date
    /// -u -d ... +%s`): around the end of February, where the day of the
    /// year turns on March 1, in a leap year and not; and malformed text is
    /// an error, not a panic.
    #[test]
    fn dates_around_february_parse_to_their_epoch_seconds() {
        for (text, secs) in [
            ("2024-02-28T00:00:00Z", 1_709_078_400.0),
            ("2024-02-29T12:00:00Z", 1_709_208_000.0),
            ("2024-03-01T00:00:00Z", 1_709_251_200.0),
            ("2026-02-14T00:00:00Z", 1_771_027_200.0),
            ("2026-01-31T23:59:59Z", 1_769_903_999.0),
            ("2026-03-01T00:00:00.5Z", 1_772_323_200.5),
        ] {
            assert_eq!(parse_time(text).unwrap(), secs, "{text}");
        }
        for bad in [
            "2026-02T00:00:00Z",
            "2026-02-14T00:00Z",
            "2026-02-14-01T00:00:00Z",
            "2026-02-14T00:00:00:00Z",
        ] {
            assert!(parse_time(bad).is_err(), "{bad}");
        }
    }
}
