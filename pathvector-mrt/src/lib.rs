//! pathvector-mrt library — MRT `TABLE_DUMP_V2` parsing and BGP UPDATE
//! construction, shared by the `pathvector-mrt` replay binary and the
//! `pathvector-loadtest` harness.

use std::path::Path;

pub mod expect;
pub mod mrt;
pub mod speaker;

use mrt::{ParseStats, RibEntry};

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

/// [`mrt::parse_views`] on a file, gzip-aware like [`read_mrt`].
///
/// # Errors
///
/// As [`read_mrt`].
pub fn read_mrt_views(
    path: &Path,
    max_views: usize,
) -> Result<Vec<Vec<RibEntry>>, Box<dyn std::error::Error>> {
    let file = std::fs::File::open(path)?;
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    if ext == "gz" {
        Ok(mrt::parse_views(
            flate2::read::GzDecoder::new(file),
            max_views,
        )?)
    } else {
        Ok(mrt::parse_views(std::io::BufReader::new(file), max_views)?)
    }
}
