//! What a scenario may ask of a receiving router, normalised so that the
//! scenario carries no implementation-specific text (#290 adds BIRD and
//! `GoBGP` adapters beside [`crate::frr`]).
//!
//! Every answer comes with the raw output it was parsed from, which the
//! runner keeps as evidence. Output that cannot be parsed is an error, never
//! an empty answer.
//!
//! These types are deliberately the lab's own, not `pathvector-types`'
//! `Afi` and `Nlri` or `pathvector-client`'s `Prefix`. The lab is an
//! independent oracle (`ENGINEERING_PRINCIPLES.md`: derive expected results
//! independently of the implementation): it parses and represents the
//! *router's* view with its own code, so a bug in pathvector's prefix,
//! `AS_PATH` or community handling cannot sit on both sides of a comparison.
//! It talks to the daemon only through `pathvector-client`, as a controller
//! does. [`Family`] and [`Prefix`] are minimal value types for prefixes of
//! either family in evidence files, not substitutes for `Nlri` or `Afi`.

use std::collections::BTreeMap;
use std::future::Future;
use std::net::IpAddr;

use serde::Serialize;

/// A unicast address family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Family {
    Ipv4,
    Ipv6,
}

impl Family {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Family::Ipv4 => "ipv4",
            Family::Ipv6 => "ipv6",
        }
    }
}

/// A prefix, kept as its address and length.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Prefix {
    pub addr: IpAddr,
    pub len: u8,
}

impl Prefix {
    #[must_use]
    pub fn host(addr: IpAddr) -> Self {
        let len = if addr.is_ipv4() { 32 } else { 128 };
        Self { addr, len }
    }

    #[must_use]
    pub fn family(&self) -> Family {
        if self.addr.is_ipv4() {
            Family::Ipv4
        } else {
            Family::Ipv6
        }
    }
}

impl std::fmt::Display for Prefix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.addr, self.len)
    }
}

/// A route in the router's BGP table (its Loc-RIB view of one prefix),
/// reduced to what the assertions read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BgpRoute {
    /// AS numbers of the path, in order, flattened across segments.
    pub as_path: Vec<u32>,
    /// Whether any segment is an `AS_SET` or a confederation segment.
    pub as_path_has_non_sequence: bool,
    /// Standard communities as `asn:value`.
    pub communities: Vec<String>,
    /// Next hops after the router's import policy.
    pub next_hops: Vec<IpAddr>,
    pub valid: bool,
    pub best: bool,
    /// The neighbour the path was learned from.
    pub peer: Option<IpAddr>,
}

/// One kernel route for an exact prefix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KernelRoute {
    /// `unicast`, `blackhole`, `unreachable`, `prohibit`, ...
    pub route_type: String,
    pub protocol: Option<String>,
    pub gateway: Option<String>,
    pub dev: Option<String>,
}

impl KernelRoute {
    /// Whether this route discards what it matches.
    #[must_use]
    pub fn is_discard(&self) -> bool {
        self.route_type == "blackhole"
    }
}

/// A parsed answer and the raw text it came from.
#[derive(Debug, Clone)]
pub struct Observed<T> {
    pub value: T,
    pub raw: String,
    /// When the command that produced it returned, seconds since the epoch.
    pub at: f64,
}

/// A receiving router as the scenarios see it.
pub trait Receiver {
    /// The implementation name and the version it reports.
    fn version(&self) -> impl Future<Output = Result<Observed<String>, String>> + Send;

    /// The session state with `peer`, per family the router has the session
    /// configured for. An absent family is not configured.
    fn session(
        &self,
        peer: IpAddr,
    ) -> impl Future<Output = Result<Observed<BTreeMap<Family, String>>, String>> + Send;

    /// Whether a session state string means Established.
    fn is_established(state: &str) -> bool;

    /// The best route for exactly `prefix` in the router's BGP table.
    fn bgp_route(
        &self,
        prefix: Prefix,
    ) -> impl Future<Output = Result<Observed<Option<BgpRoute>>, String>> + Send;

    /// Kernel routes for exactly `prefix` in the router's main table.
    fn kernel_routes(
        &self,
        prefix: Prefix,
    ) -> impl Future<Output = Result<Observed<Vec<KernelRoute>>, String>> + Send;

    /// Diagnostic output kept with the evidence: (file name, contents).
    fn diagnostics(&self) -> impl Future<Output = Vec<(String, Result<String, String>)>> + Send;
}
