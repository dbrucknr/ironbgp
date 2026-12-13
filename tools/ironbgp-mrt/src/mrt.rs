//! Minimal MRT `TABLE_DUMP_V2` parser for `RIB_IPV4_UNICAST` entries.
//!
//! Spec: RFC 6396.  Only the record types needed for IPv4 unicast replay
//! are implemented; all others are silently skipped.
//!
//! Returns a `Vec<RibEntry>` — one per unique prefix in the dump.
//! When a prefix has multiple RIB entries (one per originating peer), only the
//! first is kept; the goal is prefix diversity, not per-peer attribute fidelity.

use std::{
    collections::{BTreeMap, HashMap},
    io::{self, Read},
    net::Ipv4Addr,
};

// ── MRT header constants (RFC 6396 §2) ────────────────────────────────────────

const MRT_TYPE_TABLE_DUMP_V2: u16 = 13;
const SUBTYPE_RIB_IPV4_UNICAST: u16 = 2;
// RFC 6396 §4.3: one RIB_IPV6_UNICAST record per IPv6 prefix.
const SUBTYPE_RIB_IPV6_UNICAST: u16 = 4;

// MRT header is always 12 bytes: timestamp(4) + type(2) + subtype(2) + length(4)
const MRT_HEADER_LEN: usize = 12;

// ── Public types ──────────────────────────────────────────────────────────────

/// One IPv4 unicast prefix extracted from a `TABLE_DUMP_V2` MRT file.
///
/// `attrs` contains the raw BGP path attribute bytes from the first peer entry
/// for this prefix.  They are in standard BGP UPDATE attribute wire format and
/// can be embedded directly in a BGP UPDATE message body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RibEntry {
    pub prefix: Ipv4Addr,
    pub prefix_len: u8,
    /// Raw BGP path attribute bytes (wire format, ready for UPDATE).
    pub attrs: Vec<u8>,
}

/// What a parse left out, so a caller can say what it did not replay.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ParseStats {
    /// `RIB_IPV6_UNICAST` records (one per IPv6 prefix) skipped.
    pub ipv6_unicast_prefixes: u64,
}

impl RibEntry {
    /// The prefix's network address: `prefix` with the bits beyond
    /// `prefix_len` cleared. RFC 6396 §4.3.2 stores the prefix as in an
    /// UPDATE, whose trailing bits are irrelevant (RFC 4271 §4.3), so
    /// `203.0.113.255/25` and `203.0.113.128/25` name one destination. Kept
    /// raw in `prefix` so a replay sends what the dump holds.
    #[must_use]
    pub fn network(&self) -> Ipv4Addr {
        let mask = u32::MAX
            .checked_shl(32 - u32::from(self.prefix_len.min(32)))
            .unwrap_or(0);
        Ipv4Addr::from(u32::from(self.prefix) & mask)
    }

    /// `network/len`, the destination as the management API names it.
    #[must_use]
    pub fn destination(&self) -> String {
        format!("{}/{}", self.network(), self.prefix_len)
    }
}

/// Parse an MRT `TABLE_DUMP_V2` dump from `reader`, yielding all IPv4 unicast
/// RIB entries.  The reader may wrap a [`flate2::read::GzDecoder`] for `.gz`
/// files.
///
/// # Errors
///
/// Returns an I/O error if the reader fails, and an
/// [`io::ErrorKind::UnexpectedEof`] error if the stream ends anywhere but
/// between records: inside a record's 12-octet header or inside its Message
/// (RFC 6396 §2). An empty stream is a dump with no records.
pub fn parse<R: Read>(reader: R) -> io::Result<Vec<RibEntry>> {
    parse_with_stats(reader).map(|(entries, _)| entries)
}

/// How many IPv4 unicast RIB entries each collector peer has, by Peer Index.
///
/// RFC 6396 §4.3.4: every RIB entry carries "a Peer Index from the
/// `PEER_INDEX_TABLE` MRT record", and §4.3.1: "The position of the peer in the
/// `PEER_INDEX_TABLE` is used as an index". The index identifies the collector
/// peer; an entry's position within its record does not.
///
/// # Errors
///
/// As [`parse`].
pub fn peer_entry_counts<R: Read>(reader: R, window: Window) -> io::Result<BTreeMap<u16, u64>> {
    let mut counts = BTreeMap::new();
    for_each_rib_ipv4(reader, window, |body| {
        for (peer_index, _) in rib_ipv4_entries(body, |_| true) {
            *counts.entry(peer_index).or_insert(0) += 1;
        }
    })?;
    Ok(counts)
}

/// The IPv4 unicast tables of the collector peers `peer_indices`: element `i`
/// holds every route the dump records from peer `peer_indices[i]`, in dump
/// order. A prefix that peer has no route for is absent from its table; it
/// is not filled in from another peer.
///
/// If a record lists one Peer Index more than once, which RFC 6396 does not
/// provide for, its first entry is kept.
///
/// # Errors
///
/// As [`parse`].
pub fn parse_peer_views<R: Read>(
    reader: R,
    peer_indices: &[u16],
    window: Window,
) -> io::Result<Vec<Vec<RibEntry>>> {
    let slot: HashMap<u16, usize> = peer_indices
        .iter()
        .enumerate()
        .map(|(i, p)| (*p, i))
        .collect();
    let mut views = vec![Vec::new(); peer_indices.len()];
    for_each_rib_ipv4(reader, window, |body| {
        let mut seen = vec![false; peer_indices.len()];
        for (peer_index, entry) in rib_ipv4_entries(body, |p| slot.contains_key(&p)) {
            let i = slot[&peer_index];
            if !std::mem::replace(&mut seen[i], true) {
                views[i].push(entry);
            }
        }
    })?;
    Ok(views)
}

/// The `n` collector peers with the most entries in `counts`, most first;
/// ties go to the lower Peer Index, so the choice is stable for a dump.
#[must_use]
pub fn fullest_peers(counts: &BTreeMap<u16, u64>, n: usize) -> Vec<u16> {
    let mut peers: Vec<(u16, u64)> = counts.iter().map(|(p, c)| (*p, *c)).collect();
    peers.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    peers.into_iter().take(n).map(|(p, _)| p).collect()
}

/// Which IPv4 prefixes of a dump to read: skip the first `skip`, then take
/// at most `limit` (all if `None`). Counts `RIB_IPV4_UNICAST` records with at
/// least one RIB entry, that is, prefixes in dump order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Window {
    pub skip: usize,
    pub limit: Option<usize>,
}

impl Window {
    /// Every prefix.
    pub const ALL: Self = Self {
        skip: 0,
        limit: None,
    };
}

/// Calls `f` with the body of every `TABLE_DUMP_V2` `RIB_IPV4_UNICAST` record
/// in `window`.
fn for_each_rib_ipv4<R: Read>(
    mut reader: R,
    window: Window,
    mut f: impl FnMut(&[u8]),
) -> io::Result<()> {
    let mut seen = 0usize;
    let end = window.limit.map(|l| window.skip.saturating_add(l));
    while let Some((mrt_type, subtype, body)) = next_record(&mut reader)? {
        if mrt_type == MRT_TYPE_TABLE_DUMP_V2
            && subtype == SUBTYPE_RIB_IPV4_UNICAST
            && rib_ipv4_header(&body).is_some()
        {
            if end.is_some_and(|e| seen >= e) {
                return Ok(());
            }
            if seen >= window.skip {
                f(&body);
            }
            seen += 1;
        }
    }
    Ok(())
}

/// [`parse`], also counting what was skipped.
///
/// # Errors
///
/// As [`parse`].
pub fn parse_with_stats<R: Read>(mut reader: R) -> io::Result<(Vec<RibEntry>, ParseStats)> {
    let mut entries: Vec<RibEntry> = Vec::new();
    let mut stats = ParseStats::default();

    while let Some((mrt_type, subtype, body)) = next_record(&mut reader)? {
        // Skip non-TABLE_DUMP_V2 records and all subtypes other than RIB_IPV4_UNICAST.
        // PEER_INDEX_TABLE, RIB_IPV4_MULTICAST, RIB_IPV6_*, and RIB_GENERIC are not
        // needed for IPv4 unicast replay.
        if mrt_type != MRT_TYPE_TABLE_DUMP_V2 {
            continue;
        }
        if subtype == SUBTYPE_RIB_IPV4_UNICAST
            && let Some(entry) = parse_rib_ipv4(&body)
        {
            entries.push(entry);
        } else if subtype == SUBTYPE_RIB_IPV6_UNICAST {
            stats.ipv6_unicast_prefixes += 1;
        }
    }

    Ok((entries, stats))
}

// ── Internal helpers ──────────────────────────────────────────────────────────

/// The next MRT record of `reader`: its Type, Subtype and Message, or `None`
/// at a clean end of the stream.
///
/// RFC 6396 §2: every record is a 12-byte common header (Timestamp, Type,
/// Subtype, Length) followed by Length octets of Message. The stream may
/// therefore end cleanly only where a record would start. A stream that ends
/// after 1 to 11 header octets, or inside a Message, holds an incomplete
/// record and is an [`io::ErrorKind::UnexpectedEof`] error: treating it as
/// the end would accept a damaged or partly written dump as complete (#551).
fn next_record<R: Read>(reader: &mut R) -> io::Result<Option<(u16, u16, Vec<u8>)>> {
    let mut header = [0u8; MRT_HEADER_LEN];
    let mut filled = 0;
    while filled < MRT_HEADER_LEN {
        match reader.read(&mut header[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!(
                        "MRT stream ends inside a record header: {filled} of \
                         {MRT_HEADER_LEN} octets"
                    ),
                ));
            }
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    // timestamp (4) | type (2) | subtype (2) | length (4)
    let mrt_type = u16::from_be_bytes([header[4], header[5]]);
    let subtype = u16::from_be_bytes([header[6], header[7]]);
    let body_len = u32::from_be_bytes([header[8], header[9], header[10], header[11]]) as usize;
    let mut body = vec![0u8; body_len];
    reader.read_exact(&mut body)?;
    Ok(Some((mrt_type, subtype, body)))
}

fn parse_rib_ipv4(body: &[u8]) -> Option<RibEntry> {
    let (prefix, prefix_len, pos, _) = rib_ipv4_header(body)?;
    rib_entry_at(body, pos, prefix, prefix_len).map(|(_, entry, _)| entry)
}

/// The RIB entries of a `RIB_IPV4_UNICAST` record body whose Peer Index
/// `keep` accepts, each with its Peer Index and the record's prefix. Stops at
/// the first entry that does not fit.
fn rib_ipv4_entries(body: &[u8], keep: impl Fn(u16) -> bool) -> Vec<(u16, RibEntry)> {
    let mut out = Vec::new();
    let Some((prefix, prefix_len, mut pos, entry_count)) = rib_ipv4_header(body) else {
        return out;
    };
    for _ in 0..entry_count {
        let Some((peer_index, entry, next)) = rib_entry_at(body, pos, prefix, prefix_len) else {
            break;
        };
        if keep(peer_index) {
            out.push((peer_index, entry));
        }
        pos = next;
    }
    out
}

/// The RIB entry at `pos` (RFC 6396 §4.3.4: Peer Index (2), Originated Time
/// (4), Attribute Length (2), attributes): its Peer Index, the entry, and
/// where the next one starts.
fn rib_entry_at(
    body: &[u8],
    pos: usize,
    prefix: Ipv4Addr,
    prefix_len: u8,
) -> Option<(u16, RibEntry, usize)> {
    let fixed = body.get(pos..pos + 8)?;
    let peer_index = u16::from_be_bytes([fixed[0], fixed[1]]);
    let attr_len = u16::from_be_bytes([fixed[6], fixed[7]]) as usize;
    let attrs = body.get(pos + 8..pos + 8 + attr_len)?;
    Some((
        peer_index,
        RibEntry {
            prefix,
            prefix_len,
            attrs: attrs.to_vec(),
        },
        pos + 8 + attr_len,
    ))
}

/// `(prefix, prefix_len, offset of the first RIB entry, entry_count)`.
fn rib_ipv4_header(body: &[u8]) -> Option<(Ipv4Addr, u8, usize, usize)> {
    let mut pos = 0;

    // sequence_number: u32
    pos += 4;

    // prefix_length: u8
    let prefix_len = *body.get(pos)?;
    pos += 1;

    // prefix bytes: only the significant octets are stored (RFC 6396 §4.3.2)
    let prefix_bytes = (prefix_len as usize).div_ceil(8);
    if pos + prefix_bytes > body.len() {
        return None;
    }
    let mut addr_bytes = [0u8; 4];
    addr_bytes[..prefix_bytes].copy_from_slice(&body[pos..pos + prefix_bytes]);
    let prefix = Ipv4Addr::from(addr_bytes);
    pos += prefix_bytes;

    // entry_count: u16
    if pos + 2 > body.len() {
        return None;
    }
    let entry_count = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
    pos += 2;

    if entry_count == 0 {
        return None;
    }
    Some((prefix, prefix_len, pos, entry_count))
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn mrt_header(mrt_type: u16, subtype: u16, body_len: u32) -> Vec<u8> {
        let mut h = vec![0u8; 12];
        // timestamp = 0
        h[4..6].copy_from_slice(&mrt_type.to_be_bytes());
        h[6..8].copy_from_slice(&subtype.to_be_bytes());
        h[8..12].copy_from_slice(&body_len.to_be_bytes());
        h
    }

    fn rib_ipv4_record(prefix: Ipv4Addr, prefix_len: u8, attrs: &[u8]) -> Vec<u8> {
        let prefix_bytes = (prefix_len as usize).div_ceil(8);
        let attr_len = u16::try_from(attrs.len()).expect("attrs too large for MRT test");

        // sequence_number(4) + prefix_len(1) + prefix_bytes + entry_count(2) +
        // peer_index(2) + originated_time(4) + attr_len(2) + attrs
        let body_len = 4 + 1 + prefix_bytes + 2 + 2 + 4 + 2 + attrs.len();
        let mut body = Vec::with_capacity(body_len);
        body.extend_from_slice(&0u32.to_be_bytes()); // sequence
        body.push(prefix_len);
        body.extend_from_slice(&prefix.octets()[..prefix_bytes]);
        body.extend_from_slice(&1u16.to_be_bytes()); // entry_count = 1
        body.extend_from_slice(&0u16.to_be_bytes()); // peer_index
        body.extend_from_slice(&0u32.to_be_bytes()); // originated_time
        body.extend_from_slice(&attr_len.to_be_bytes());
        body.extend_from_slice(attrs);
        body
    }

    #[test]
    fn parse_single_prefix() {
        let attrs = [0x40, 0x01, 0x01, 0x00]; // ORIGIN IGP
        let prefix = Ipv4Addr::new(10, 0, 0, 0);
        let body = rib_ipv4_record(prefix, 8, &attrs);

        let body_len = u32::try_from(body.len()).unwrap();
        let mut data = mrt_header(MRT_TYPE_TABLE_DUMP_V2, SUBTYPE_RIB_IPV4_UNICAST, body_len);
        data.extend_from_slice(&body);

        let entries = parse(data.as_slice()).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].prefix, prefix);
        assert_eq!(entries[0].prefix_len, 8);
        assert_eq!(entries[0].attrs, attrs);
    }

    #[test]
    fn unknown_mrt_type_skipped() {
        // Non-TABLE_DUMP_V2 record should be skipped
        let body = vec![0u8; 4];
        let mut data = mrt_header(16, 1, 4); // BGP4MP type
        data.extend_from_slice(&body);

        let entries = parse(data.as_slice()).unwrap();
        assert!(entries.is_empty());
    }

    /// A `RIB_IPV4_UNICAST` record for `prefix`/24 whose RIB entries are
    /// `(peer_index, attrs)`, in that order.
    fn rib_record(prefix: Ipv4Addr, entries: &[(u16, &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&0u32.to_be_bytes()); // sequence
        body.push(24);
        body.extend_from_slice(&prefix.octets()[..3]);
        body.extend_from_slice(&u16::try_from(entries.len()).unwrap().to_be_bytes());
        for (peer_index, attrs) in entries {
            body.extend_from_slice(&peer_index.to_be_bytes());
            body.extend_from_slice(&0u32.to_be_bytes()); // originated_time
            body.extend_from_slice(&u16::try_from(attrs.len()).unwrap().to_be_bytes());
            body.extend_from_slice(attrs);
        }
        let mut data = mrt_header(
            MRT_TYPE_TABLE_DUMP_V2,
            SUBTYPE_RIB_IPV4_UNICAST,
            u32::try_from(body.len()).unwrap(),
        );
        data.extend_from_slice(&body);
        data
    }

    const A: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 0);
    const B: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 0);
    const C: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 0);

    fn prefixes(view: &[RibEntry]) -> Vec<Ipv4Addr> {
        view.iter().map(|e| e.prefix).collect()
    }

    /// RFC 6396 §4.3.4: each RIB entry carries "a Peer Index from the
    /// `PEER_INDEX_TABLE` MRT record"; §4.3.1: "The position of the peer in
    /// the `PEER_INDEX_TABLE` is used as an index". A peer's view is the
    /// entries with its index, wherever they sit in the record, and a prefix
    /// it has no entry for is missing, not taken from another peer.
    ///
    /// Prefix A has entries from peers 0 and 1, prefix B only from peer 1
    /// (at position 0). Read by position, view 0 would be A-from-0 plus
    /// B-from-1, mixing two peers.
    #[test]
    fn peer_views_follow_the_peer_index_not_the_entry_position() {
        let mut data = rib_record(A, &[(0, &[0x40, 1, 1, 0]), (1, &[0x40, 1, 1, 1])]);
        data.extend(rib_record(B, &[(1, &[0x40, 1, 1, 2])]));

        let views = parse_peer_views(data.as_slice(), &[0, 1], Window::ALL).unwrap();
        assert_eq!(prefixes(&views[0]), [A], "peer 0 has no route for B");
        assert_eq!(views[0][0].attrs, [0x40, 1, 1, 0]);
        assert_eq!(prefixes(&views[1]), [A, B]);
        assert_eq!(views[1][0].attrs, [0x40, 1, 1, 1]);
        assert_eq!(views[1][1].attrs, [0x40, 1, 1, 2]);

        // The order of `peer_indices` picks the slot, not the dump order.
        let swapped = parse_peer_views(data.as_slice(), &[1, 0], Window::ALL).unwrap();
        assert_eq!(swapped, vec![views[1].clone(), views[0].clone()]);
    }

    /// Nothing in RFC 6396 orders a record's entries by Peer Index.
    #[test]
    fn peer_views_do_not_depend_on_entry_order_within_a_record() {
        let data = rib_record(A, &[(7, &[0x40, 1, 1, 7]), (3, &[0x40, 1, 1, 3])]);
        let views = parse_peer_views(data.as_slice(), &[3, 7], Window::ALL).unwrap();
        assert_eq!(views[0][0].attrs, [0x40, 1, 1, 3]);
        assert_eq!(views[1][0].attrs, [0x40, 1, 1, 7]);
    }

    /// RFC 6396 gives one entry per peer per prefix and says nothing about a
    /// repeated Peer Index; the reader keeps the first, so a view never
    /// holds a prefix twice.
    #[test]
    fn a_repeated_peer_index_in_one_record_keeps_its_first_entry() {
        let data = rib_record(A, &[(0, &[0x40, 1, 1, 0]), (0, &[0x40, 1, 1, 2])]);
        let views = parse_peer_views(data.as_slice(), &[0], Window::ALL).unwrap();
        assert_eq!(views[0].len(), 1);
        assert_eq!(views[0][0].attrs, [0x40, 1, 1, 0]);
    }

    /// The fullest peers come first; ties go to the lower Peer Index.
    #[test]
    fn fullest_peers_ranks_by_entry_count_then_index() {
        let mut data = rib_record(A, &[(0, &[0x40, 1, 1, 0]), (5, &[0x40, 1, 1, 0])]);
        data.extend(rib_record(
            B,
            &[(5, &[0x40, 1, 1, 0]), (2, &[0x40, 1, 1, 0])],
        ));
        data.extend(rib_record(C, &[(2, &[0x40, 1, 1, 0])]));
        let counts = peer_entry_counts(data.as_slice(), Window::ALL).unwrap();
        assert_eq!(counts, BTreeMap::from([(0, 1), (2, 2), (5, 2)]));
        assert_eq!(fullest_peers(&counts, 2), [2, 5]);
        assert_eq!(fullest_peers(&counts, 9), [2, 5, 0]);
    }

    /// A window counts prefixes in dump order, for every peer alike.
    #[test]
    fn a_window_selects_prefixes_in_dump_order() {
        let mut data = rib_record(A, &[(0, &[0x40, 1, 1, 0])]);
        data.extend(rib_record(B, &[(1, &[0x40, 1, 1, 0])]));
        data.extend(rib_record(
            C,
            &[(0, &[0x40, 1, 1, 0]), (1, &[0x40, 1, 1, 0])],
        ));
        let window = Window {
            skip: 1,
            limit: Some(1),
        };
        let views = parse_peer_views(data.as_slice(), &[0, 1], window).unwrap();
        assert_eq!(prefixes(&views[0]), [] as [Ipv4Addr; 0]);
        assert_eq!(prefixes(&views[1]), [B]);
        let counts = peer_entry_counts(data.as_slice(), window).unwrap();
        assert_eq!(counts, BTreeMap::from([(1, 1)]));
        let tail = Window {
            skip: 1,
            limit: None,
        };
        let views = parse_peer_views(data.as_slice(), &[0, 1], tail).unwrap();
        assert_eq!(prefixes(&views[0]), [C]);
        assert_eq!(prefixes(&views[1]), [B, C]);
    }

    /// `parse` still keeps the first entry of a record, whatever its peer.
    #[test]
    fn parse_keeps_the_first_entry_of_each_record() {
        let data = rib_record(A, &[(4, &[0x40, 1, 1, 2]), (0, &[0x40, 1, 1, 0])]);
        let first = parse(data.as_slice()).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].attrs, [0x40, 1, 1, 2]);
    }

    #[test]
    fn ipv6_unicast_records_are_counted_not_parsed() {
        let body = vec![0u8; 8];
        let mut data = Vec::new();
        for _ in 0..3 {
            data.extend_from_slice(&mrt_header(
                MRT_TYPE_TABLE_DUMP_V2,
                SUBTYPE_RIB_IPV6_UNICAST,
                8,
            ));
            data.extend_from_slice(&body);
        }
        let (entries, stats) = parse_with_stats(data.as_slice()).unwrap();
        assert!(entries.is_empty());
        assert_eq!(stats.ipv6_unicast_prefixes, 3);
    }

    fn entry(prefix: [u8; 4], prefix_len: u8) -> RibEntry {
        RibEntry {
            prefix: Ipv4Addr::from(prefix),
            prefix_len,
            attrs: Vec::new(),
        }
    }

    /// RFC 6396 §4.3.2 / RFC 4271 §4.3: padding bits after the prefix length
    /// do not change the destination; every encoding of one names it alike.
    #[test]
    fn destination_ignores_padding_bits() {
        assert_eq!(
            entry([203, 0, 113, 255], 25).destination(),
            "203.0.113.128/25"
        );
        assert_eq!(
            entry([203, 0, 113, 255], 25).destination(),
            entry([203, 0, 113, 128], 25).destination()
        );
        assert_eq!(entry([10, 255, 255, 255], 9).destination(), "10.128.0.0/9");
        assert_eq!(entry([192, 0, 2, 7], 32).destination(), "192.0.2.7/32");
        assert_eq!(entry([255, 1, 2, 3], 0).destination(), "0.0.0.0/0");
    }

    /// A parsed record keeps the dump's bytes; `destination` masks them.
    #[test]
    fn parse_keeps_raw_padding_and_destination_masks_it() {
        let attrs = [0x40, 0x01, 0x01, 0x00];
        let body = rib_ipv4_record(Ipv4Addr::new(203, 0, 113, 255), 25, &attrs);
        let mut data = mrt_header(
            MRT_TYPE_TABLE_DUMP_V2,
            SUBTYPE_RIB_IPV4_UNICAST,
            u32::try_from(body.len()).unwrap(),
        );
        data.extend_from_slice(&body);
        let parsed = parse(data.as_slice()).unwrap();
        assert_eq!(parsed[0].prefix, Ipv4Addr::new(203, 0, 113, 255));
        assert_eq!(parsed[0].destination(), "203.0.113.128/25");
    }

    #[test]
    fn empty_stream_returns_empty() {
        let entries = parse(&[][..]).unwrap();
        assert!(entries.is_empty());
    }

    // ── Truncation (#551) ────────────────────────────────────────────────────
    //
    // RFC 6396 §2: an MRT record is a 12-octet common header (Timestamp 4,
    // Type 2, Subtype 2, Length 4) and then Length octets of Message. A
    // stream may end cleanly only where the next record would start; one that
    // ends after part of a header or part of a Message holds an incomplete
    // record. `parse` documents an I/O error for "truncated mid-record".

    /// Every public API that reads records, run on `data`: `Ok` or the error
    /// kind, per API.
    fn every_reader(data: &[u8]) -> [Result<(), io::ErrorKind>; 4] {
        let kind = |r: io::Result<()>| r.map_err(|e| e.kind());
        [
            kind(parse(data).map(drop)),
            kind(parse_with_stats(data).map(drop)),
            kind(peer_entry_counts(data, Window::ALL).map(drop)),
            kind(parse_peer_views(data, &[0], Window::ALL).map(drop)),
        ]
    }

    const ALL_OK: [Result<(), io::ErrorKind>; 4] = [Ok(()); 4];
    const ALL_EOF: [Result<(), io::ErrorKind>; 4] = [Err(io::ErrorKind::UnexpectedEof); 4];

    /// One complete record every API accepts: a `RIB_IPV4_UNICAST` with one
    /// entry from peer 0.
    fn one_record() -> Vec<u8> {
        rib_record(A, &[(0, &[0x40, 1, 1, 0])])
    }

    #[test]
    fn an_empty_stream_and_whole_records_end_cleanly() {
        assert_eq!(every_reader(&[]), ALL_OK);
        assert_eq!(every_reader(&one_record()), ALL_OK);
    }

    /// 1 to 11 octets of a header are not a record, on their own or after a
    /// complete one. Before #551 every one of these was taken as a clean end.
    #[test]
    fn a_partial_header_is_an_error_alone_or_after_a_record() {
        let header = mrt_header(MRT_TYPE_TABLE_DUMP_V2, SUBTYPE_RIB_IPV4_UNICAST, 0);
        for len in 1..MRT_HEADER_LEN {
            let fragment = &header[..len];
            assert_eq!(every_reader(fragment), ALL_EOF, "{len} header octets alone");
            let mut data = one_record();
            data.extend_from_slice(fragment);
            assert_eq!(
                every_reader(&data),
                ALL_EOF,
                "{len} header octets after a record"
            );
        }
    }

    /// A record whose Length is 0 is complete with its 12 header octets, for
    /// a type every reader skips and for the type they read.
    #[test]
    fn a_zero_length_record_is_complete() {
        let mut data = mrt_header(16, 4, 0); // BGP4MP, skipped
        data.extend(mrt_header(MRT_TYPE_TABLE_DUMP_V2, 1, 0)); // PEER_INDEX_TABLE
        data.extend(mrt_header(
            MRT_TYPE_TABLE_DUMP_V2,
            SUBTYPE_RIB_IPV6_UNICAST,
            0,
        ));
        data.extend(mrt_header(
            MRT_TYPE_TABLE_DUMP_V2,
            SUBTYPE_RIB_IPV4_UNICAST,
            0,
        ));
        data.extend(one_record());
        assert_eq!(every_reader(&data), ALL_OK);
        let (entries, stats) = parse_with_stats(data.as_slice()).unwrap();
        assert_eq!(entries.len(), 1, "only the last record has an entry");
        assert_eq!(stats.ipv6_unicast_prefixes, 1);
    }

    /// A Message shorter than its header's Length is an incomplete record,
    /// whether the reader would skip it or read it.
    #[test]
    fn a_truncated_message_is_an_error() {
        let mut skipped = mrt_header(16, 4, 10);
        skipped.extend_from_slice(&[0; 9]);
        assert_eq!(every_reader(&skipped), ALL_EOF, "skipped type");
        let mut read = one_record();
        read.pop();
        assert_eq!(every_reader(&read), ALL_EOF, "RIB_IPV4_UNICAST");
        let mut after = one_record();
        after.extend(mrt_header(16, 4, 10));
        assert_eq!(every_reader(&after), ALL_EOF, "header with no message");
    }

    /// A reader that yields at most `chunk` octets per call and is
    /// interrupted before each, as `Read` allows: header assembly must not
    /// depend on a header arriving in one read.
    struct Trickle<'a> {
        data: &'a [u8],
        chunk: usize,
        interrupt: bool,
    }

    impl Read for Trickle<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.interrupt = !self.interrupt;
            if self.interrupt {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let n = self.chunk.min(buf.len()).min(self.data.len());
            buf[..n].copy_from_slice(&self.data[..n]);
            self.data = &self.data[n..];
            Ok(n)
        }
    }

    #[test]
    fn short_and_interrupted_reads_assemble_a_header() {
        let mut data = one_record();
        data.extend(rib_record(B, &[(0, &[0x40, 1, 1, 0])]));
        for chunk in 1..=MRT_HEADER_LEN + 1 {
            let entries = parse(Trickle {
                data: &data,
                chunk,
                interrupt: false,
            })
            .unwrap();
            assert_eq!(prefixes(&entries), [A, B], "chunk {chunk}");
            let cut = &data[..data.len() - 1];
            let err = parse(Trickle {
                data: cut,
                chunk,
                interrupt: false,
            })
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof, "chunk {chunk}");
        }
    }

    /// An I/O error other than end of stream is returned as it is, also when
    /// it comes in the middle of a header.
    #[test]
    fn a_read_error_inside_a_header_is_returned() {
        struct Fails(usize);
        impl Read for Fails {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0 == 0 {
                    return Err(io::Error::other("disk gone"));
                }
                let n = self.0.min(buf.len());
                buf[..n].fill(0);
                self.0 -= n;
                Ok(n)
            }
        }
        for before in [0, 5] {
            let err = parse(Fails(before)).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::Other, "after {before} octets");
            let err = peer_entry_counts(Fails(before), Window::ALL).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::Other, "after {before} octets");
        }
    }

    /// One record of a generated stream: either a `RIB_IPV4_UNICAST` for a
    /// /24 with one entry from peer 0, or a record of a type the readers skip
    /// with a body of the given length (possibly 0).
    #[derive(Debug, Clone)]
    enum Rec {
        Rib(u8),
        Skipped {
            mrt_type: u16,
            subtype: u16,
            len: usize,
        },
    }

    impl Rec {
        fn bytes(&self) -> Vec<u8> {
            match self {
                Self::Rib(third) => {
                    rib_record(Ipv4Addr::new(198, 51, *third, 0), &[(0, &[0x40, 1, 1, 0])])
                }
                Self::Skipped {
                    mrt_type,
                    subtype,
                    len,
                } => {
                    let mut out = mrt_header(*mrt_type, *subtype, u32::try_from(*len).unwrap());
                    out.resize(MRT_HEADER_LEN + len, 0xA5);
                    out
                }
            }
        }
    }

    fn rec() -> impl proptest::strategy::Strategy<Value = Rec> {
        use proptest::prelude::*;
        prop_oneof![
            any::<u8>().prop_map(Rec::Rib),
            (
                prop_oneof![Just(16u16), Just(17), Just(12)],
                0u16..8,
                0usize..40,
            )
                .prop_map(|(mrt_type, subtype, len)| Rec::Skipped {
                    mrt_type,
                    subtype,
                    len
                }),
            (prop_oneof![Just(1u16), Just(4)], 0usize..40).prop_map(|(subtype, len)| {
                Rec::Skipped {
                    mrt_type: MRT_TYPE_TABLE_DUMP_V2,
                    subtype,
                    len,
                }
            }),
        ]
    }

    proptest::proptest! {
        /// Cut a stream of whole records at every offset. The expected result
        /// comes from the record list, not from the parser: at an offset where
        /// a record starts every API succeeds and `parse` yields the IPv4
        /// prefixes of the records before the cut; anywhere else every API
        /// fails with `UnexpectedEof`.
        #[test]
        fn a_stream_cut_anywhere_but_a_record_boundary_is_an_error(
            recs in proptest::collection::vec(rec(), 0..6),
        ) {
            let mut data = Vec::new();
            let mut boundaries = vec![0usize];
            for r in &recs {
                data.extend(r.bytes());
                boundaries.push(data.len());
            }
            for cut in 0..=data.len() {
                let got = every_reader(&data[..cut]);
                let Some(whole) = boundaries.iter().position(|b| *b == cut) else {
                    proptest::prop_assert_eq!(got, ALL_EOF, "cut {}", cut);
                    continue;
                };
                proptest::prop_assert_eq!(got, ALL_OK, "cut {}", cut);
                let expected: Vec<Ipv4Addr> = recs[..whole]
                    .iter()
                    .filter_map(|r| match r {
                        Rec::Rib(t) => Some(Ipv4Addr::new(198, 51, *t, 0)),
                        Rec::Skipped { .. } => None,
                    })
                    .collect();
                let entries = parse(&data[..cut]).unwrap();
                proptest::prop_assert_eq!(prefixes(&entries), expected);
            }
        }
    }

    #[test]
    fn host_route_slash32() {
        let attrs = [0x40, 0x01, 0x01, 0x00];
        let prefix = Ipv4Addr::new(192, 0, 2, 1);
        let body = rib_ipv4_record(prefix, 32, &attrs);

        let body_len = u32::try_from(body.len()).unwrap();
        let mut data = mrt_header(MRT_TYPE_TABLE_DUMP_V2, SUBTYPE_RIB_IPV4_UNICAST, body_len);
        data.extend_from_slice(&body);

        let entries = parse(data.as_slice()).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].prefix, prefix);
        assert_eq!(entries[0].prefix_len, 32);
    }
}
