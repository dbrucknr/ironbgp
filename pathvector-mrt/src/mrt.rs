//! Minimal MRT `TABLE_DUMP_V2` parser for `RIB_IPV4_UNICAST` entries.
//!
//! Spec: RFC 6396.  Only the record types needed for IPv4 unicast replay
//! are implemented; all others are silently skipped.
//!
//! Returns a `Vec<RibEntry>` — one per unique prefix in the dump.
//! When a prefix has multiple RIB entries (one per originating peer), only the
//! first is kept; the goal is prefix diversity, not per-peer attribute fidelity.

use std::{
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
#[derive(Debug, Clone)]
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
/// Returns an I/O error if the reader fails or the stream is truncated
/// mid-record.
pub fn parse<R: Read>(reader: R) -> io::Result<Vec<RibEntry>> {
    parse_with_stats(reader).map(|(entries, _)| entries)
}

/// Every collector peer's route for each IPv4 prefix, up to `max_views` per
/// prefix: element `i` of a prefix's list is its `i`-th RIB entry (RFC 6396
/// §4.3.2), so different indices are generally different collector peers'
/// views with different paths and attributes. Prefixes appear in dump order.
///
/// # Errors
///
/// As [`parse`].
pub fn parse_views<R: Read>(mut reader: R, max_views: usize) -> io::Result<Vec<Vec<RibEntry>>> {
    let mut prefixes = Vec::new();
    let mut header = [0u8; MRT_HEADER_LEN];
    loop {
        match reader.read_exact(&mut header) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
        let mrt_type = u16::from_be_bytes([header[4], header[5]]);
        let subtype = u16::from_be_bytes([header[6], header[7]]);
        let body_len = u32::from_be_bytes([header[8], header[9], header[10], header[11]]) as usize;
        let mut body = vec![0u8; body_len];
        reader.read_exact(&mut body)?;
        if mrt_type == MRT_TYPE_TABLE_DUMP_V2 && subtype == SUBTYPE_RIB_IPV4_UNICAST {
            let views = rib_ipv4_entries(&body, max_views);
            if !views.is_empty() {
                prefixes.push(views);
            }
        }
    }
    Ok(prefixes)
}

/// [`parse`], also counting what was skipped.
///
/// # Errors
///
/// As [`parse`].
pub fn parse_with_stats<R: Read>(mut reader: R) -> io::Result<(Vec<RibEntry>, ParseStats)> {
    let mut entries: Vec<RibEntry> = Vec::new();
    let mut stats = ParseStats::default();
    let mut header = [0u8; MRT_HEADER_LEN];

    loop {
        // Read the 12-byte MRT record header.
        match reader.read_exact(&mut header) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }

        // timestamp (4) | type (2) | subtype (2) | length (4)
        let mrt_type = u16::from_be_bytes([header[4], header[5]]);
        let subtype = u16::from_be_bytes([header[6], header[7]]);
        let body_len = u32::from_be_bytes([header[8], header[9], header[10], header[11]]) as usize;

        let mut body = vec![0u8; body_len];
        reader.read_exact(&mut body)?;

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

fn parse_rib_ipv4(body: &[u8]) -> Option<RibEntry> {
    rib_ipv4_entries(body, 1).into_iter().next()
}

/// The first `max` RIB entries of a `RIB_IPV4_UNICAST` record body, each
/// with the record's prefix. Stops at the first entry that does not fit.
fn rib_ipv4_entries(body: &[u8], max: usize) -> Vec<RibEntry> {
    let mut out = Vec::new();
    let Some((prefix, prefix_len, mut pos, entry_count)) = rib_ipv4_header(body) else {
        return out;
    };
    for _ in 0..entry_count.min(max) {
        // peer_index(2) + originated_time(4) + attribute_length(2) + attrs
        if pos + 8 > body.len() {
            break;
        }
        pos += 6;
        let attr_len = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
        pos += 2;
        let Some(attrs) = body.get(pos..pos + attr_len) else {
            break;
        };
        out.push(RibEntry {
            prefix,
            prefix_len,
            attrs: attrs.to_vec(),
        });
        pos += attr_len;
    }
    out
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

    /// A record with three RIB entries: `parse` keeps the first,
    /// `parse_views` up to the limit, each with the record's prefix.
    #[test]
    fn parse_views_returns_each_entry_up_to_the_limit() {
        let prefix = Ipv4Addr::new(203, 0, 113, 0);
        let entries: [&[u8]; 3] = [&[0x40, 1, 1, 0], &[0x40, 1, 1, 1], &[0x40, 1, 1, 2]];
        let mut body = Vec::new();
        body.extend_from_slice(&0u32.to_be_bytes()); // sequence
        body.push(24);
        body.extend_from_slice(&prefix.octets()[..3]);
        body.extend_from_slice(&3u16.to_be_bytes()); // entry_count
        for (i, attrs) in entries.iter().enumerate() {
            body.extend_from_slice(&u16::try_from(i).unwrap().to_be_bytes()); // peer_index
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

        let first = parse(data.as_slice()).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].attrs, entries[0]);

        let views = parse_views(data.as_slice(), 2).unwrap();
        assert_eq!(views.len(), 1, "one prefix");
        assert_eq!(views[0].len(), 2, "limited to two views");
        for (view, attrs) in views[0].iter().zip(entries) {
            assert_eq!((view.prefix, view.prefix_len), (prefix, 24));
            assert_eq!(view.attrs, attrs);
        }
        assert_eq!(parse_views(data.as_slice(), 9).unwrap()[0].len(), 3);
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
