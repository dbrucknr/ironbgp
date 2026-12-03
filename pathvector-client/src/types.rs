//! Self-contained domain types returned by [`PathvectorClient`].
//!
//! These types mirror the proto schema but are independent of the BGP
//! implementation crates, so this library can be published and consumed
//! without pulling in the full stack. The one shared type is [`Md5Password`],
//! from the dependency-free `pathvector-credentials` leaf crate.
//!
//! [`PathvectorClient`]: crate::PathvectorClient

use std::net::IpAddr;

pub use pathvector_credentials::{Md5Password, Md5PasswordError};

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

// ── Enumerations ──────────────────────────────────────────────────────────────

/// What a session does with the `NEXT_HOP` of a route the daemon originated,
/// for one address family (`OriginateRoute`).
///
/// [`Rewrite`](Self::Rewrite), the default, is the conventional behaviour of
/// RFC 4271 §5.1.3: toward an eBGP peer the route carries the daemon's own
/// address on the session, whatever next hop it was originated with.
/// [`Preserve`](Self::Preserve) sends the next hop it was originated with, to
/// this peer, whatever its type and `next_hop_self`.
///
/// `Preserve` is a configured **deviation** from the §5.1.3 default toward an
/// external peer, not something the RFC authorises: a "third party" next hop is
/// allowed there only "provided that peer X shares a common subnet with this
/// address", which the daemon does not check. The `SHALL NOT` of the same
/// section still holds: a peer is never sent its own address as the next hop
/// of a route the daemon originated. Learned routes are never affected.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "lowercase"))]
#[non_exhaustive]
pub enum OriginatedNextHop {
    /// The daemon's own address toward an eBGP peer (the default).
    #[default]
    Rewrite,
    /// The next hop the route was originated with.
    Preserve,
}

impl OriginatedNextHop {
    /// The spelling the daemon's configuration and the CLI use.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rewrite => "rewrite",
            Self::Preserve => "preserve",
        }
    }
}

impl std::fmt::Display for OriginatedNextHop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Not `rewrite` or `preserve`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseOriginatedNextHopError(String);

impl std::fmt::Display for ParseOriginatedNextHopError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "'{}' is not an originated next-hop mode: use \"rewrite\" or \"preserve\"",
            self.0
        )
    }
}

impl std::error::Error for ParseOriginatedNextHopError {}

impl std::str::FromStr for OriginatedNextHop {
    type Err = ParseOriginatedNextHopError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "rewrite" => Ok(Self::Rewrite),
            "preserve" => Ok(Self::Preserve),
            other => Err(ParseOriginatedNextHopError(other.to_owned())),
        }
    }
}

/// Whether a caller of `OriginateRoute` depends on the next hop it gave.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum NextHopRequirement {
    /// The next hop is a starting point: each peer is sent what its session
    /// settings and the export policy produce, which may be another address.
    /// The call's result says which. The default.
    #[default]
    ExportPolicy,
    /// Every peer that is sent this originated route must be sent exactly
    /// this next hop. A request for which that cannot be done is rejected
    /// (`FAILED_PRECONDITION`), with nothing originated, not weakened. This
    /// route is also never sent later to a peer that would get it with
    /// another next hop.
    ///
    /// The requirement constrains exports of this locally originated route
    /// only. It does not constrain a competing learned route for the same
    /// prefix, and it does not require this route to win best-path
    /// selection: where a learned route is selected instead, peers are sent
    /// that route, with its own next hop.
    Exact,
}

/// BGP FSM session state for a configured peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum SessionState {
    /// Session is not established (Idle / Connect / Active / OpenSent /
    /// OpenConfirm).
    Idle,
    /// Session has reached the Established state.
    Established,
}

/// Source classification of a BGP route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum PeerType {
    /// eBGP — route learned from a peer in a different autonomous system.
    External,
    /// iBGP — route learned from a peer in the same autonomous system.
    Internal,
    /// Locally originated — injected via the origination API.
    Local,
    /// A fellow BGP confederation Member-AS (RFC 5065) — eBGP at the wire
    /// level, but treated like `Internal` for best-path preference,
    /// LOCAL_PREF, and split-horizon purposes.
    ConfedMember,
}

/// BGP ORIGIN path attribute (RFC 4271 §4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum Origin {
    /// Interior Gateway Protocol — the route was originated inside the AS.
    Igp,
    /// Exterior Gateway Protocol — legacy, rarely seen.
    Egp,
    /// Incomplete — origin cannot be determined (e.g. redistributed).
    Incomplete,
}

/// Type of a single AS_PATH segment (RFC 4271 §4.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum AsSegmentType {
    /// Ordered list of ASes — the common case.
    Sequence,
    /// Unordered set of ASes — produced by aggregation.
    Set,
    /// Ordered confederation sequence (RFC 5065).
    ConfedSequence,
    /// Unordered confederation set (RFC 5065).
    ConfedSet,
}

// ── Compound types ────────────────────────────────────────────────────────────

/// One segment of the AS_PATH attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct AsSegment {
    /// Whether this is a sequence, set, or confederation variant.
    pub kind: AsSegmentType,
    /// The AS numbers in this segment, in order.
    pub asns: Vec<u32>,
}

/// RFC 8092 LARGE_COMMUNITY — three 4-byte unsigned integers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct LargeCommunity {
    pub global_admin: u32,
    pub local_data1: u32,
    pub local_data2: u32,
}

/// AGGREGATOR attribute — the router that created an aggregate route.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Aggregator {
    /// AS number of the aggregating router.
    pub asn: u32,
    /// BGP router-id of the aggregating router.
    pub address: IpAddr,
}

// ── Top-level domain objects ──────────────────────────────────────────────────

/// Operational state of a single BGP peer.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct PeerState {
    /// Configured peer IP address.
    pub address: IpAddr,
    /// Remote AS number from configuration.
    pub remote_as: u32,
    /// Local AS number.
    pub local_as: u32,
    /// Current BGP FSM state.
    pub session_state: SessionState,
    /// Peer relationship type; [`None`] when the session is not established.
    pub peer_type: Option<PeerType>,
    /// Negotiated hold-timer in seconds; 0 if not established.
    pub hold_time: u32,
    /// Seconds since the session reached Established; 0 if not established.
    pub uptime_seconds: u64,
    /// Routes in Adj-RIB-In (all prefixes received from this peer).
    pub prefixes_received: u32,
    /// Routes from this peer that are the current best path in Loc-RIB.
    pub prefixes_accepted: u32,
    /// Routes currently being advertised to this peer (Adj-RIB-Out size).
    pub prefixes_advertised: u32,
    /// True once we have received the peer's End-of-RIB marker for IPv4 unicast
    /// (RFC 4724 §2). False before the initial table sync is complete or if the
    /// session is not Established.
    pub eor_ipv4_received: bool,
    /// True once we have received the peer's End-of-RIB marker for IPv6 unicast
    /// (RFC 4724 §2).
    pub eor_ipv6_received: bool,
    /// The Restart Time, in seconds, from the peer's RFC 4724 Graceful Restart
    /// capability: the peer's estimate of how long it takes to re-establish the
    /// session after it restarts (RFC 4724 §3).
    ///
    /// When a non-zero value is set and the session ends in a way that allows
    /// graceful restart, this daemon keeps the routes received from the peer,
    /// marked stale, and deletes them if the session is not re-established
    /// within this time (RFC 4724 §4.2). It is a reconnection deadline, not
    /// the most a route can stay stale: once the session is back, this
    /// deadline no longer applies. Stale routes are then replaced by the
    /// peer's updates and removed at its End-of-RIB, bounded only by the
    /// separate per-peer `stale_route_time` (RFC 8538 §4.1), which can be
    /// longer or disabled. Do not use this field as a route-cleanup deadline.
    /// The value says nothing about how long the peer keeps the routes we sent
    /// it. Zero means the peer either did not advertise Graceful Restart or
    /// advertised `restart_time = 0` (EOR-only, no stale-route window).
    pub peer_gr_restart_time: u32,
    /// This peer's configured RFC 9234 BGP Role (`"provider"`, `"rs"`,
    /// `"rs_client"`, `"customer"`, or `"peer"`). [`None`] when no role is
    /// configured for this peer.
    pub configured_role: Option<String>,
    /// The peer's negotiated RFC 9234 BGP Role, from their advertised Role
    /// capability in OPEN. [`None`] if the session is not established or the
    /// peer did not advertise a Role capability.
    pub negotiated_role: Option<String>,
    /// What this peer's session does with the next hop of an originated IPv4
    /// route.
    #[cfg_attr(feature = "serde", serde(default))]
    pub originated_next_hop_v4: OriginatedNextHop,
    /// The same for an originated IPv6 route.
    #[cfg_attr(feature = "serde", serde(default))]
    pub originated_next_hop_v6: OriginatedNextHop,
}

/// A BGP route as the management API reports it.
///
/// It carries the attributes below and no others: ORIGINATOR_ID,
/// CLUSTER_LIST, OTC and unrecognized attributes are not included.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Route {
    /// Advertised prefix in CIDR notation, e.g. `"10.0.0.0/8"`.
    pub prefix: String,
    /// IP address of the peer that sent this route, or [`None`] for locally
    /// originated routes (injected via the `OriginationService` gRPC API).
    pub peer_address: Option<IpAddr>,
    /// Whether the peer is iBGP or eBGP.
    pub peer_type: PeerType,
    /// Forwarding next-hop; [`None`] if the attribute was absent. For an IPv6
    /// next hop that also carries a link-local address, the global address.
    pub next_hop: Option<IpAddr>,
    /// `AS_PATH` segments in order; empty for locally originated routes.
    pub as_path: Vec<AsSegment>,
    /// ORIGIN attribute.
    pub origin: Origin,
    /// `LOCAL_PREF` (RFC 4271 §5.1.5); present for iBGP routes.
    pub local_pref: Option<u32>,
    /// `MULTI_EXIT_DISC` (RFC 4271 §5.1.4); absent if the peer did not send it.
    pub med: Option<u32>,
    /// Standard BGP communities (RFC 1997) as raw `u32` values.
    ///
    /// Decode as `high_16 = asn`, `low_16 = value`.
    pub communities: Vec<u32>,
    /// Large communities (RFC 8092).
    pub large_communities: Vec<LargeCommunity>,
    /// Extended communities (RFC 4360), each serialised as exactly 8 bytes.
    pub extended_communities: Vec<[u8; 8]>,
    /// Whether the `ATOMIC_AGGREGATE` attribute is present (RFC 4271 §5.1.6).
    pub atomic_aggregate: bool,
    /// AGGREGATOR attribute (RFC 4271 §5.1.7); absent if not set.
    pub aggregator: Option<Aggregator>,
    /// Locally originated routes, from `list_originated_routes`; empty
    /// otherwise. A per-prefix observation of the daemon's Adj-RIB-Out when it
    /// was read: for each peer with an entry for this prefix, that entry's
    /// `NEXT_HOP`, which may differ from [`next_hop`](Self::next_hop).
    ///
    /// It is diagnostic state, not a delivery receipt:
    ///
    /// - The entry is for whichever path is selected toward that peer. That
    ///   can be a better learned route, not this originated one.
    /// - It can be the previous advertisement while a newer one is held back
    ///   by MRAI (RFC 4271 §9.2.1.1), or a decision queued but not yet written
    ///   to the session.
    /// - It never says the peer received, accepted or installed the route.
    ///
    /// A peer that is not listed has no entry: its session is not established,
    /// export policy rejects the route, the next hop does not resolve, an
    /// exact route is withheld from it, or nothing has been advertised to it
    /// yet. These cases are not told apart.
    #[cfg_attr(feature = "serde", serde(default))]
    pub advertised_next_hops: Vec<AdvertisedNextHop>,
    /// Locally originated routes: whether it was originated with
    /// [`NextHopRequirement::Exact`].
    #[cfg_attr(feature = "serde", serde(default))]
    pub next_hop_required: bool,
}

/// The `NEXT_HOP` of one peer's Adj-RIB-Out entry for a prefix; see
/// [`Route::advertised_next_hops`] for what it does and does not mean.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct AdvertisedNextHop {
    /// The peer.
    pub peer_address: IpAddr,
    /// Its `NEXT_HOP` (for an IPv6 next hop with a link-local address, the
    /// global one).
    pub next_hop: IpAddr,
}

/// The Adj-RIB-Out observation for one originated prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct OriginatedPrefix {
    /// The prefix in canonical form (host bits cleared).
    pub prefix: String,
    /// See [`Route::advertised_next_hops`].
    pub advertised_next_hops: Vec<AdvertisedNextHop>,
}

/// The result of `originate_routes`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct OriginateRoutesOutcome {
    /// Number of routes accepted and inserted.
    pub count: u32,
    /// One entry per route of the request, in order.
    pub results: Vec<OriginatedPrefix>,
}

// ── Origination ───────────────────────────────────────────────────────────────

/// Parameters for a single locally originated route.
///
/// Pass to [`PathvectorClient::originate_route`] or collect into a `Vec` for
/// [`PathvectorClient::originate_routes`].
///
/// [`PathvectorClient::originate_route`]: crate::PathvectorClient::originate_route
/// [`PathvectorClient::originate_routes`]: crate::PathvectorClient::originate_routes
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct OriginateRouteParams {
    /// Prefix in CIDR notation, e.g. `"1.2.3.4/32"`.
    pub prefix: String,
    /// Forwarding next-hop, an address of the prefix's family. For an IPv6
    /// prefix, `""` or `"::"` means the daemon itself: peers are sent its
    /// `local_ipv6`, and none is sent the route while that is unset.
    ///
    /// What a peer is sent depends on the peer unless `next_hop_requirement` is
    /// [`NextHopRequirement::Exact`]: an eBGP peer is sent the daemon's own
    /// address on the session unless it is set to
    /// [`OriginatedNextHop::Preserve`]; an iBGP peer is sent this address
    /// unless `next_hop_self` applies. The result of the call says what each
    /// peer was sent. A peer is never sent its own address.
    pub next_hop: String,
    /// ORIGIN attribute.
    pub origin: Origin,
    /// Standard BGP communities (RFC 1997) as raw `u32` values.
    pub communities: Vec<u32>,
    /// Large communities (RFC 8092).
    pub large_communities: Vec<LargeCommunity>,
    /// Extended communities (RFC 4360), each exactly 8 bytes.
    pub extended_communities: Vec<[u8; 8]>,
    /// `LOCAL_PREF`; absent means unset (not advertised to eBGP peers).
    pub local_pref: Option<u32>,
    /// `MULTI_EXIT_DISC`; absent means unset.
    pub med: Option<u32>,
    /// Whether `next_hop` must be what peers are sent. See
    /// [`NextHopRequirement`].
    #[cfg_attr(feature = "serde", serde(default))]
    pub next_hop_requirement: NextHopRequirement,
}

/// Identifies one `pathvectord` process.
///
/// A daemon makes a new value each time it starts. The value has no meaning
/// beyond equality.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct DaemonInstanceId(pub String);

impl std::fmt::Display for DaemonInstanceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// What a `CompleteReplay` did, on a daemon that holds its BGP sessions at
/// startup (`replay_timeout`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayOutcome {
    /// This call started the held sessions.
    Released,
    /// An earlier call had started them.
    AlreadyReleased,
    /// The replay timeout had started them: a peer may have been sent its
    /// first update before the replay was complete.
    TimedOut,
    /// The daemon holds no sessions.
    NotEnabled,
}

/// The locally originated routes, and which daemon process holds them.
///
/// Originated routes are not saved across a daemon restart. A controller that
/// reads a `daemon_instance_id` different from the one it read before must send
/// its whole desired set again.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct OriginatedRoutes {
    /// The process that answered. `None` from a daemon too old to say.
    pub daemon_instance_id: Option<DaemonInstanceId>,
    /// Every originated route of both families, as originated. An IPv6 route
    /// requested with next hop `""` or `"::"` (this speaker) has none.
    pub routes: Vec<Route>,
}

// ── Stored policy changes ─────────────────────────────────────────────────────

/// Which default policy a stored change is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum PolicyDirection {
    Import,
    Export,
}

/// A policy change the daemon saved. It overrides the peer's definition (the
/// config file's entry, or what `add_peer` gave) across restarts.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct StoredPolicy {
    pub peer: IpAddr,
    pub direction: PolicyDirection,
    /// What was set, for both address families.
    pub accept: bool,
    /// What is in force for IPv4. `None` when nothing defines the peer.
    pub in_force_ipv4: Option<bool>,
    /// What is in force for IPv6. `None` when nothing defines the peer.
    pub in_force_ipv6: Option<bool>,
    /// The definition has changed since the change was stored, so where the
    /// two disagree reject wins.
    pub definition_changed: bool,
}

// ── Dynamic peer management ───────────────────────────────────────────────────

/// Parameters for adding a new BGP peer at runtime.
///
/// Pass to [`DaemonClient::add_peer`].
///
/// # Secrets
///
/// `Debug` never prints the TCP MD5 password: [`Md5Password`] redacts itself,
/// so these parameters can be logged.
///
/// With the `serde` feature, **serializing writes the password in clear
/// text**, so that saved parameters can be loaded again. Treat that output as
/// secret. Deserializing rejects an empty or over-long password, and the error
/// never quotes the input.
///
/// # Examples
///
/// ```
/// use pathvector_client::types::{AddPeerParams, Md5Password};
///
/// let params = AddPeerParams {
///     address: "10.0.0.3".parse()?,
///     remote_as: 65003,
///     port: None,
///     import_default: None,
///     export_default: None,
///     md5_password: Some(Md5Password::new("s3cr3t")?),
///     originated_next_hop_v4: Default::default(),
///     originated_next_hop_v6: Default::default(),
/// };
/// assert!(!format!("{params:?}").contains("s3cr3t"));
///
/// // An empty password is not a way to ask for "no authentication".
/// assert!(Md5Password::new("").is_err());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// [`DaemonClient::add_peer`]: crate::DaemonClient::add_peer
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct AddPeerParams {
    /// IPv4 or IPv6 address of the new peer.
    pub address: IpAddr,
    /// Remote AS number.  Must not be 0 or 23456 (AS_TRANS, RFC 6793).
    pub remote_as: u32,
    /// TCP port to dial.  `None` defaults to 179.
    pub port: Option<u16>,
    /// Import-policy default action.  `None` means RFC 8212 default
    /// (reject for eBGP, accept for iBGP).  `Some(true)` accepts all routes;
    /// `Some(false)` rejects all routes by default.
    pub import_default: Option<bool>,
    /// Export-policy default action.  Same semantics as `import_default`.
    pub export_default: Option<bool>,
    /// RFC 2385 TCP MD5 authentication password.  `None` means no MD5.
    pub md5_password: Option<Md5Password>,
    /// What this session does with the next hop of an originated IPv4 route.
    /// See [`OriginatedNextHop`].
    #[cfg_attr(feature = "serde", serde(default))]
    pub originated_next_hop_v4: OriginatedNextHop,
    /// The same for an originated IPv6 route; the two are independent.
    #[cfg_attr(feature = "serde", serde(default))]
    pub originated_next_hop_v6: OriginatedNextHop,
}

// ── Streaming watch events ────────────────────────────────────────────────────

/// Discriminant for events on the [`WatchRoutes`] stream.
///
/// [`WatchRoutes`]: crate::DaemonClient::watch_routes
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum RouteEventType {
    /// Snapshot phase: the current best route for one prefix.
    Current,
    /// Snapshot complete; live deltas follow.
    EndInitial,
    /// A prefix was announced or its best-path changed.
    Announced,
    /// A prefix was withdrawn from the Loc-RIB.
    Withdrawn,
}

/// A single event on the [`WatchRoutes`] stream.
///
/// [`WatchRoutes`]: crate::DaemonClient::watch_routes
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct RouteEvent {
    pub event_type: RouteEventType,
    /// Present for [`RouteEventType::Current`] and [`RouteEventType::Announced`].
    pub route: Option<Route>,
    /// Present for [`RouteEventType::Withdrawn`].
    pub withdrawn_prefix: Option<String>,
}

/// Discriminant for events on the [`WatchPeers`] stream.
///
/// [`WatchPeers`]: crate::DaemonClient::watch_peers
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum PeerEventType {
    /// Snapshot phase: the current state of one peer.
    Current,
    /// Snapshot complete; live deltas follow.
    EndInitial,
    /// A peer's session state changed.
    Changed,
    /// A peer was removed from the daemon (via `RemovePeer` or config reload).
    ///
    /// The `peer` field on the accompanying [`PeerEvent`] carries the last
    /// known state of the removed peer (address, remote AS, etc.) so consumers
    /// can identify which peer was removed without maintaining their own index.
    Removed,
}

/// A single event on the [`WatchPeers`] stream.
///
/// [`WatchPeers`]: crate::DaemonClient::watch_peers
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct PeerEvent {
    pub event_type: PeerEventType,
    /// Present for [`PeerEventType::Current`], [`PeerEventType::Changed`], and
    /// [`PeerEventType::Removed`].
    ///
    /// For `Removed`: `address`, `remote_as`, and `local_as` are populated with
    /// the last-known values captured before the peer was erased from daemon
    /// state.  Session-level fields (`session_state`, `hold_time`, `uptime_seconds`,
    /// prefix counters) are zero — the session was already torn down before the
    /// removal event fires.
    pub peer: Option<PeerState>,
}

// ── RPKI ──────────────────────────────────────────────────────────────────────

/// RFC 6811 §2 Route Origin Validation state for a (prefix, origin AS) pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum RoaValidity {
    /// A covering ROA authorizes this exact origin AS for this prefix length.
    Valid,
    /// At least one covering ROA exists, but none authorize this origin AS
    /// and prefix length combination.
    Invalid,
    /// No ROA covers this prefix at all.
    NotFound,
}

/// RTR session state and ROA cache statistics.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct RpkiStatus {
    /// `false` when `[daemon.rpki]` is not configured on the daemon.
    pub enabled: bool,
    /// `true` when the RTR session is currently established and synced.
    pub connected: bool,
    /// Negotiated RTR protocol version: `"1"` (RFC 8210) or `"0"` (RFC 6810).
    /// Empty if never connected.
    pub rtr_version: String,
    /// Cache serial number from the last successful sync; [`None`] if never synced.
    pub serial: Option<u32>,
    /// Total ROA entry count across both address families.
    pub roa_count: u64,
    /// Unix timestamp (seconds) of the last successful sync; [`None`] if never synced.
    pub last_update_unix: Option<i64>,
    /// Human-readable description of the most recent connection error, if any.
    pub last_error: Option<String>,
}
