//! ironbgp-mrt library — MRT `TABLE_DUMP_V2` parsing and BGP UPDATE
//! construction, shared by the `ironbgp-mrt` replay binary and the
//! `ironbgp-loadtest` harness.

#![forbid(unsafe_code)]

use std::path::Path;

pub mod expect;
pub mod mrt;
pub mod speaker;

use mrt::{ParseStats, RibEntry};

/// A collector peer's Peer Index (RFC 6396 §4.3.1) and its IPv4 unicast routes.
pub type PeerView = (u16, Vec<RibEntry>);

/// Read and parse an MRT file, handling optional gzip compression (chosen by
/// the `.gz` extension).
///
/// # Errors
///
/// Returns an error if the file cannot be opened or is not valid MRT.
pub fn read_mrt(path: &Path) -> Result<Vec<RibEntry>, Box<dyn std::error::Error>> {
    read_mrt_with_stats(path).map(|(entries, _)| entries)
}

/// [`read_mrt`], also returning what the parse skipped.
///
/// # Errors
///
/// As [`read_mrt`].
pub fn read_mrt_with_stats(
    path: &Path,
) -> Result<(Vec<RibEntry>, ParseStats), Box<dyn std::error::Error>> {
    let file = std::fs::File::open(path)?;
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    if ext == "gz" {
        Ok(mrt::parse_with_stats(flate2::read::GzDecoder::new(file))?)
    } else {
        Ok(mrt::parse_with_stats(std::io::BufReader::new(file))?)
    }
}

/// The IPv4 unicast tables of the `max_views` collector peers with the most
/// routes in the dump, fullest first, each holding only that peer's routes
/// (see [`mrt::parse_peer_views`]). Returns each peer's Peer Index with its
/// table, counting only the prefixes in `window`. Reads the file twice: once
/// to count, once to collect.
///
/// # Errors
///
/// As [`read_mrt`].
pub fn read_mrt_peer_views(
    path: &Path,
    max_views: usize,
    window: mrt::Window,
) -> Result<Vec<PeerView>, Box<dyn std::error::Error>> {
    let counts = mrt::peer_entry_counts(open_dump(path)?, window)?;
    let peers = mrt::fullest_peers(&counts, max_views);
    let views = mrt::parse_peer_views(open_dump(path)?, &peers, window)?;
    Ok(peers.into_iter().zip(views).collect())
}

/// `path` for reading, decompressed if it ends in `.gz`.
fn open_dump(path: &Path) -> std::io::Result<Box<dyn std::io::Read>> {
    let file = std::fs::File::open(path)?;
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    Ok(if ext == "gz" {
        Box::new(flate2::read::GzDecoder::new(file))
    } else {
        Box::new(std::io::BufReader::new(file))
    })
}
