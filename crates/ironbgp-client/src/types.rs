//! Self-contained domain types returned by [`IronbgpClient`].
//!
//! These types mirror the proto schema but are independent of the BGP
//! implementation crates, so this library can be published and consumed
//! without pulling in the full stack. The one shared type is [`Md5Password`],
//! from the dependency-free `ironbgp-credentials` leaf crate.
//!
//! [`IronbgpClient`]: crate::IronbgpClient

use std::net::IpAddr;

pub use crate::prefix::{InvalidPrefix, Prefix};
pub use ironbgp_credentials::{Md5Password, Md5PasswordError};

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

/// The daemon's BGP Role on a session with an eBGP peer (RFC 9234 §4), named
/// "for the local AS": what the daemon's side is to the peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
#[non_exhaustive]
pub enum BgpRole {
    /// The daemon's AS is a transit provider of the peer's.
    Provider,
    /// The daemon is a route server, and the peer its client.
    Rs,
    /// The daemon is a client of the peer, a route server.
    RsClient,
    /// The daemon's AS is a transit customer of the peer's.
    Customer,
    /// The two ASes have a lateral peering relationship.
    Peer,
}

impl BgpRole {
    const ALL: [Self; 5] = [
        Self::Provider,
        Self::Rs,
        Self::RsClient,
        Self::Customer,
        Self::Peer,
    ];

    /// The spelling the daemon's configuration, [`PeerState::configured_role`]
    /// and the CLI use.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::Rs => "rs",
            Self::RsClient => "rs_client",
            Self::Customer => "customer",
            Self::Peer => "peer",
        }
    }
}

impl std::fmt::Display for BgpRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Not the name of a [`BgpRole`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseBgpRoleError(String);

impl std::fmt::Display for ParseBgpRoleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "'{}' is not a BGP Role: use \"provider\", \"rs\", \"rs_client\", \"customer\" or \
             \"peer\"",
            self.0
        )
    }
}

impl std::error::Error for ParseBgpRoleError {}

impl std::str::FromStr for BgpRole {
    type Err = ParseBgpRoleError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|role| role.as_str() == text)
            .ok_or_else(|| ParseBgpRoleError(text.to_owned()))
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
    /// True while the session is Established and the daemon's OPEN on it was
    /// sent without capabilities, because the peer had refused them (RFC 5492
    /// §3). It carries IPv4 unicast only and uses no capability. Always false
    /// from a daemon that predates the field.
    #[cfg_attr(feature = "serde", serde(default))]
    pub opened_without_capabilities: bool,
    /// The most prefixes a second this peer is sent in bulk, or [`None`] without
    /// such a limit. Always [`None`] from a daemon that predates the field.
    #[cfg_attr(feature = "serde", serde(default))]
    pub send_rate_limit: Option<u32>,
}

/// A BGP route as the management API reports it.
///
/// It carries the attributes below and no others: ORIGINATOR_ID,
/// CLUSTER_LIST, OTC and unrecognized attributes are not included.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Route {
    /// Advertised prefix, e.g. `"10.0.0.0/8"`.
    pub prefix: Prefix,
    /// IP address of the peer that sent this route, or [`None`] for locally
    /// originated routes (injected via the `OriginationService` gRPC API).
    pub peer_address: Option<IpAddr>,
    /// Whether the peer is iBGP, eBGP or a confederation member.
    /// [`PeerType::Local`] exactly when [`peer_address`](Self::peer_address)
    /// is [`None`].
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

/// The result of `originate_routes`.
///
/// The count only: what each peer has for each route is read with
/// `originated_routes` ([`Route::advertised_next_hops`]). A response that
/// listed it grew with routes times peers, and could pass the client's message
/// limit after the batch had been applied (ADR-061).
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct OriginateRoutesOutcome {
    /// Number of routes accepted and inserted.
    pub count: u32,
}

// ── Origination ───────────────────────────────────────────────────────────────

/// Parameters for a single locally originated route.
///
/// Pass to [`IronbgpClient::originate_route`] or collect into a `Vec` for
/// [`IronbgpClient::originate_routes`].
///
/// [`IronbgpClient::originate_route`]: crate::IronbgpClient::originate_route
/// [`IronbgpClient::originate_routes`]: crate::IronbgpClient::originate_routes
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct OriginateRouteParams {
    /// Prefix in CIDR notation, IPv4 or IPv6, e.g. `"192.0.2.0/24"` or
    /// `"2001:db8::/32"`.
    pub prefix: String,
    /// The next hop to advertise, an address of the prefix's family. The daemon
    /// does not install an originated route in its kernel, of either family, and
    /// while it is selected removes the kernel route it had added for a learned
    /// route to the same prefix. For an IPv6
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
    /// `MULTI_EXIT_DISC`; absent means unset, which is not the same as 0.
    /// Sent to every peer, eBGP peers included.
    pub med: Option<u32>,
    /// Whether `next_hop` must be what peers are sent. See
    /// [`NextHopRequirement`].
    #[cfg_attr(feature = "serde", serde(default))]
    pub next_hop_requirement: NextHopRequirement,
}

/// Identifies one `ironbgpd` process.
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
    /// The replay timeout had started them: peers have been sent the routes
    /// originated so far, without End-of-RIB. The first such call sends
    /// End-of-RIB.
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

/// One page of the locally originated routes: the answer to
/// [`DaemonClient::originated_routes_page`](crate::DaemonClient::originated_routes_page).
///
/// To read every page from one daemon process with a bounded number of routes
/// in memory, use [`OriginatedPages`](crate::OriginatedPages).
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct OriginatedRoutesPage {
    /// The process that answered. `None` from a daemon too old to say.
    pub daemon_instance_id: Option<DaemonInstanceId>,
    /// At most the page size asked for; the daemon also ends a page early by
    /// encoded size, so a page may hold fewer.
    pub routes: Vec<Route>,
    /// Where the next page starts; `None` on the last page.
    pub next_page_token: Option<String>,
}

// ── Limits on originated routes ───────────────────────────────────────────────

/// One address family's limit on originated routes, and what counts toward it.
///
/// The room left is `max_routes - originated - in_progress`, or 0 if that is
/// negative. A request that would add more routes to the family is refused whole;
/// replacing a route that is originated adds none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct OriginationLimit {
    /// The daemon's `max_originated_routes_v4` or `_v6`; `None` if the family
    /// has no limit.
    pub max_routes: Option<u64>,
    /// Routes of the family originated now.
    pub originated: u64,
    /// Places held by accepted requests that are still being applied, for the
    /// routes they may yet add. 0 for a family without a limit.
    pub in_progress: u64,
}

/// Each family's limit on originated routes and what counts toward it, all as of
/// one instant: the answer to
/// [`DaemonClient::origination_limits`](crate::DaemonClient::origination_limits).
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct OriginationLimits {
    /// The process that answered. Its limits are fixed for as long as it runs.
    pub daemon_instance_id: DaemonInstanceId,
    /// IPv4 routes.
    pub ipv4: OriginationLimit,
    /// IPv6 routes.
    pub ipv6: OriginationLimit,
}

/// A limit that a refused origination would have passed, and the numbers it
/// was judged by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ExceededOriginationLimit {
    /// The limit.
    pub max_routes: u64,
    /// Routes of the family originated then.
    pub originated: u64,
    /// Places held by other requests then.
    pub in_progress: u64,
    /// Routes the request would have added to the family.
    pub would_add: u64,
}

/// Why an origination was refused for a limit on originated routes: from
/// [`ClientError::origination_limit_exceeded`](crate::error::ClientError::origination_limit_exceeded).
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct OriginationLimitExceeded {
    /// The process that refused.
    pub daemon_instance_id: DaemonInstanceId,
    /// The IPv4 limit, if the request would have passed it.
    pub ipv4: Option<ExceededOriginationLimit>,
    /// The IPv6 limit, if the request would have passed it.
    pub ipv6: Option<ExceededOriginationLimit>,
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
/// These are the settings of a `[[peers]]` entry in the daemon's config file,
/// with the same meaning and checked by the same rules; only `is_rr_client` is
/// missing, which needs the file. Nothing is taken from
/// the file's entry for the same address: a setting left out has its default.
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
/// use ironbgp_client::types::{AddPeerParams, Md5Password};
///
/// let params = AddPeerParams {
///     md5_password: Some(Md5Password::new("s3cr3t")?),
///     max_prefixes_v4: Some(1_000),
///     hold_time: Some(30),
///     // Everything else as the daemon's defaults.
///     ..AddPeerParams::new("10.0.0.3".parse()?, 65003)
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
    /// RFC 4271 §9.2.1.1 MinRouteAdvertisementInterval toward this peer, in
    /// seconds (0–600; `0` turns it off). `None` leaves the daemon's default:
    /// none, toward any peer (from ironbgpd's ADR-091; earlier daemons hold
    /// changes toward eBGP for 30 s and cannot be configured).
    #[cfg_attr(feature = "serde", serde(default))]
    pub advertisement_interval: Option<u16>,
    /// The most IPv4 prefixes this peer may send: one more and the daemon
    /// closes the session with a NOTIFICATION Cease, subcode "Maximum Number
    /// of Prefixes Reached" (RFC 4486 §4). `None`: no IPv4 limit.
    #[cfg_attr(feature = "serde", serde(default))]
    pub max_prefixes_v4: Option<u32>,
    /// The same for IPv6, checked independently.
    #[cfg_attr(feature = "serde", serde(default))]
    pub max_prefixes_v6: Option<u32>,
    /// Seconds after closing the session for a prefix limit at which the
    /// daemon starts it again. `None` or `Some(0)`: it stays down until
    /// [`start_peer`](crate::DaemonClient::start_peer).
    #[cfg_attr(feature = "serde", serde(default))]
    pub max_prefixes_restart: Option<u16>,
    /// The Hold Time the daemon proposes in its OPEN, in seconds. `None`: the
    /// daemon's own `hold_time`. `Some(0)` turns the hold timer and the
    /// daemon's KEEPALIVEs off; 1 and 2 are refused (RFC 4271 §4.2).
    #[cfg_attr(feature = "serde", serde(default))]
    pub hold_time: Option<u16>,
    /// Seconds to wait after a failed dial before the next (RFC 4271 §8). At
    /// least 1. `None`: 120.
    #[cfg_attr(feature = "serde", serde(default))]
    pub connect_retry_time: Option<u16>,
    /// The longest, in seconds, that a route kept by Graceful Restart may stay
    /// stale (RFC 8538 §4.1). `None`: 180. `Some(0)` turns this timer off.
    #[cfg_attr(feature = "serde", serde(default))]
    pub stale_route_time: Option<u16>,
    /// The daemon's BGP Role on this session (RFC 9234), eBGP only. `None`: the
    /// capability is not sent, and there is no route-leak prevention.
    #[cfg_attr(feature = "serde", serde(default))]
    pub role: Option<BgpRole>,
    /// The peer is in another Member-AS of the daemon's confederation (RFC
    /// 5065). The daemon refuses it without a `confederation_id` of its own.
    #[cfg_attr(feature = "serde", serde(default))]
    pub confederation_member: bool,
    /// The prefixes, in CIDR notation, that this peer may blackhole (RFC 7999
    /// §3.3), and anything they cover. Giving any is the agreement to honour
    /// BLACKHOLE on this session. Empty: an announcement tagged BLACKHOLE is
    /// ignored.
    #[cfg_attr(feature = "serde", serde(default))]
    pub blackhole_authorized_prefixes: Vec<String>,
    /// The IP TTL an eBGP session sends with, 1 to 255. `None`: 1, so only a
    /// directly connected peer is reached. Not together with
    /// `ttl_security_hops`.
    #[cfg_attr(feature = "serde", serde(default))]
    pub ebgp_multihop: Option<u8>,
    /// GTSM (RFC 5082): send with TTL 255, and drop what arrives from the peer
    /// with a TTL below 256 minus this. 1 (directly connected) to 254. The peer
    /// needs GTSM too. `None`: off.
    #[cfg_attr(feature = "serde", serde(default))]
    pub ttl_security_hops: Option<u8>,
    /// `import_default` for IPv6 routes. `None`: the same as `import_default`.
    #[cfg_attr(feature = "serde", serde(default))]
    pub import_default_v6: Option<bool>,
    /// Send this iBGP peer the daemon's own address as the next hop.
    #[cfg_attr(feature = "serde", serde(default))]
    pub next_hop_self: bool,
    /// The reason sent when the daemon stops (RFC 9003): at most 128 bytes, no
    /// control characters. `None`: the daemon's own `shutdown_message`.
    /// `Some("")`: no reason, whatever the daemon's is.
    #[cfg_attr(feature = "serde", serde(default))]
    pub shutdown_message: Option<String>,
    /// Seconds before a session that ended starts again by itself (RFC 4271
    /// §8.1.1). At least 1, and below the daemon's `graceful_restart_time` if
    /// that is set. `None`: 1.
    #[cfg_attr(feature = "serde", serde(default))]
    pub idle_hold_time: Option<u16>,
    /// The longest that wait may grow to while the session keeps failing.
    /// `None`: 60.
    #[cfg_attr(feature = "serde", serde(default))]
    pub max_idle_hold_time: Option<u16>,
    /// How many times in a row the session is started again for a peer that
    /// keeps refusing it, or keeps passing its prefix limit (RFC 4486 §4).
    /// `None`: 10. `Some(0)`: without bound.
    #[cfg_attr(feature = "serde", serde(default))]
    pub automatic_retry_limit: Option<u16>,
    /// The most prefixes a second the peer is sent in bulk (full tables and
    /// ordinary changes), both families together. Single and urgent changes
    /// never wait for it. At least 1. `None`: no limit.
    #[cfg_attr(feature = "serde", serde(default))]
    pub send_rate_limit: Option<u32>,
}

impl AddPeerParams {
    /// A peer with every other setting left to the daemon's default. Fill the
    /// rest in with struct update syntax, which also keeps the code compiling
    /// when a setting is added.
    #[must_use]
    pub const fn new(address: IpAddr, remote_as: u32) -> Self {
        Self {
            address,
            remote_as,
            port: None,
            import_default: None,
            export_default: None,
            md5_password: None,
            originated_next_hop_v4: OriginatedNextHop::Rewrite,
            originated_next_hop_v6: OriginatedNextHop::Rewrite,
            advertisement_interval: None,
            max_prefixes_v4: None,
            max_prefixes_v6: None,
            max_prefixes_restart: None,
            hold_time: None,
            connect_retry_time: None,
            stale_route_time: None,
            role: None,
            confederation_member: false,
            blackhole_authorized_prefixes: Vec::new(),
            ebgp_multihop: None,
            ttl_security_hops: None,
            import_default_v6: None,
            next_hop_self: false,
            shutdown_message: None,
            idle_hold_time: None,
            max_idle_hold_time: None,
            automatic_retry_limit: None,
            send_rate_limit: None,
        }
    }

    /// The settings that a daemon without `FEATURE_PEER_SETTINGS` would ignore
    /// and add the peer without, if any is given. Taken apart field by field,
    /// so that a new setting is a compile error here until it is put on one
    /// side or the other.
    pub(crate) fn gives_peer_settings(&self) -> bool {
        let Self {
            // Always understood.
            address: _,
            remote_as: _,
            port: _,
            import_default: _,
            export_default: _,
            md5_password: _,
            // With features of their own.
            originated_next_hop_v4: _,
            originated_next_hop_v6: _,
            advertisement_interval: _,
            max_prefixes_v4: _,
            max_prefixes_v6: _,
            max_prefixes_restart: _,
            send_rate_limit: _,
            hold_time,
            connect_retry_time,
            stale_route_time,
            role,
            confederation_member,
            blackhole_authorized_prefixes,
            ebgp_multihop,
            ttl_security_hops,
            import_default_v6,
            next_hop_self,
            shutdown_message,
            idle_hold_time,
            max_idle_hold_time,
            automatic_retry_limit,
        } = self;
        [
            hold_time,
            connect_retry_time,
            stale_route_time,
            idle_hold_time,
            max_idle_hold_time,
            automatic_retry_limit,
        ]
        .into_iter()
        .any(Option::is_some)
            || ebgp_multihop.is_some()
            || ttl_security_hops.is_some()
            || role.is_some()
            || import_default_v6.is_some()
            || shutdown_message.is_some()
            || *confederation_member
            || *next_hop_self
            || !blackhole_authorized_prefixes.is_empty()
    }
}

/// The result of [`DaemonClient::add_peer`].
///
/// [`DaemonClient::add_peer`]: crate::DaemonClient::add_peer
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct AddPeerOutcome {
    /// What `ironbgpd check` warns about in a peer with these settings, each
    /// starting with the name of the setting. The peer was added all the same.
    ///
    /// Empty also from a daemon that does not list `FEATURE_PEER_SETTINGS`:
    /// it only logs them.
    pub warnings: Vec<String>,
}

// ── Streaming watch events ────────────────────────────────────────────────────

/// A single event on the [`WatchRoutes`] stream.
///
/// Each variant carries exactly what the event says: a message whose payload
/// does not match its type is a [`ConvertError`](crate::error::ConvertError),
/// not an event, and ends the stream.
///
/// [`WatchRoutes`]: crate::DaemonClient::watch_routes
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
// Boxing the route would cost an allocation for nearly every event.
#[allow(clippy::large_enum_variant)]
pub enum RouteEvent {
    /// The daemon process that serves the stream: always the first event, and
    /// given once, since a stream never outlives its process. After
    /// reconnecting, another ID here means that the daemon restarted, which
    /// loses every originated route. A daemon before its ADR-100 does not say:
    /// the first event is then one of the others.
    Instance(DaemonInstanceId),
    /// Snapshot phase: the current best route for one prefix.
    Current(Route),
    /// Snapshot complete; live deltas follow.
    EndInitial,
    /// A prefix was announced or its best path changed.
    Announced(Route),
    /// A prefix was withdrawn from the Loc-RIB.
    Withdrawn(Prefix),
}

/// A single event on the [`WatchPeers`] stream.
///
/// Each variant carries exactly what the event says: a message whose payload
/// does not match its type is a [`ConvertError`](crate::error::ConvertError),
/// not an event, and ends the stream.
///
/// [`WatchPeers`]: crate::DaemonClient::watch_peers
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
// Boxing the peer would cost an allocation for nearly every event.
#[allow(clippy::large_enum_variant)]
pub enum PeerEvent {
    /// The daemon process that serves the stream: always the first event, and
    /// given once, since a stream never outlives its process. After
    /// reconnecting, another ID here means that the daemon restarted, which
    /// loses every originated route. A daemon before its ADR-100 does not say:
    /// the first event is then one of the others.
    Instance(DaemonInstanceId),
    /// Snapshot phase: the current state of one peer.
    Current(PeerState),
    /// Snapshot complete; live deltas follow.
    EndInitial,
    /// A peer's session state changed.
    Changed(PeerState),
    /// A peer was removed from the daemon (via `RemovePeer` or config reload).
    ///
    /// `address`, `remote_as` and `local_as` are the last-known values,
    /// captured before the peer was erased. Session-level fields
    /// (`session_state`, `hold_time`, `uptime_seconds`, prefix counters) are
    /// zero, so `session_state` reads as [`SessionState::Idle`] and
    /// `peer_type` as [`None`].
    Removed(PeerState),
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

// ── Export readback (ADR-066) ─────────────────────────────────────────────────

/// Where the route selected for a prefix came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum RouteSource {
    /// Originated through the API.
    Originated,
    /// Learned from this peer.
    Learned(IpAddr),
}

/// Why a peer is to hold no route for a prefix. See the proto's
/// `ExportSuppression` for each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum ExportSuppression {
    /// No route is selected (an originated route whose next hop does not
    /// resolve is not, RFC 4271 §9.1.2).
    NoSelectedRoute,
    /// Export policy, a well-known community, or RFC 9234.
    ExportPolicy,
    /// `NextHopRequirement::Exact`, and the peer would be sent another next
    /// hop ([`ExportStatus::export_next_hop`]).
    NextHopRequired,
    /// The next hop is the peer's own address (RFC 4271 §5.1.3).
    PeersOwnAddress,
    /// An IPv6 route with no next hop to send.
    NoNextHop,
    /// An IPv6 route toward an eBGP peer, with no `local_ipv6`.
    NoLocalIpv6,
    /// Learned from this peer.
    SourcePeer,
    /// Route reflection (RFC 4456 §6).
    Reflection,
    /// iBGP split horizon.
    IbgpSplitHorizon,
    /// To be reflected, and its originator is unknown.
    OriginatorUnknown,
    /// The session did not negotiate the family.
    FamilyNotNegotiated,
    /// An IPv4 route that needs our address as next hop, toward a peer whose
    /// session has no IPv4 address of ours (a session over IPv6).
    NoLocalIpv4,
}

/// Whether a peer is to hold the selected route, by the export rules as they
/// are now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum ExportEligibility {
    Eligible,
    Suppressed(ExportSuppression),
}

/// Why nothing can be sent to a peer now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum ExportPending {
    /// The peer has no Established session.
    NoSession,
    /// Selection deferral after the daemon's restart (RFC 4724 §4.1).
    SelectionDeferred,
}

/// Where a queued prefix waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum ExportQueue {
    /// Held by the Minimum Route Advertisement Interval (RFC 4271 §9.2.1.1).
    Mrai,
    /// In the coalescing buffer.
    Coalescing,
    /// A change, waiting for room in the session.
    Changes,
    /// Found owed by a table walk, waiting for room in the session.
    Walked,
    /// A table walk under way has yet to reach it.
    Walk,
    /// A follow-up table walk will visit it.
    FollowUp,
}

/// A kind of table walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum ExportWalk {
    /// The initial update of a session.
    Initial,
    /// An export policy change.
    Reevaluate,
    /// A ROUTE-REFRESH (RFC 2918 §4).
    Refresh,
}

/// What a queued prefix will leave the peer with, as things are now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum ExportAction {
    Announce,
    Withdraw,
}

/// How far the daemon has got with what a peer is to hold for a prefix.
/// Never more than a local handoff: BGP has no acknowledgement of an UPDATE
/// (RFC 4271 §§3.2, 9.2.1.1). Whether the peer received or installed the
/// route has to be checked at that router.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum ExportDelivery {
    /// Nothing can be sent now.
    Pending(ExportPending),
    /// Owed to the session, not yet handed to it.
    Queued {
        queue: ExportQueue,
        action: ExportAction,
        /// The table walk that will visit the prefix and owes an UPDATE for
        /// it, if one does.
        walk: Option<ExportWalk>,
    },
    /// The route [`ExportStatus::outbound_next_hop`] describes was handed to
    /// the session's outgoing queue. Not received, not installed.
    Sent,
    /// Nothing owed and nothing held.
    NotAdvertised,
}

/// Where a session is with one family's End-of-RIB (RFC 4724 §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum EndOfRibStatus {
    NotDue,
    /// Waits for `CompleteReplay` (ADR-062).
    AwaitingReplay,
    /// Waits for what was owed before `CompleteReplay`.
    ReplayBarrier,
    /// What the initial walk found owed is not all handed over.
    InitialUpdate,
    Ready,
    Sent,
}

/// One family of one session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ExportFamilyScope {
    pub negotiated: bool,
    pub selection_deferred: bool,
    pub end_of_rib: EndOfRibStatus,
}

/// What a readback was read under. Two readbacks are of the same state only
/// if every identifier here is equal.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ExportScope {
    pub peer: IpAddr,
    pub daemon_instance_id: DaemonInstanceId,
    pub config_generation: u64,
    pub established: bool,
    /// 0 with no session.
    pub session_generation: u64,
    pub ipv4: ExportFamilyScope,
    pub ipv6: ExportFamilyScope,
    /// UPDATEs handed to the session that it has not taken to write yet.
    pub session_queue_depth: u32,
}

/// The originated route for a prefix, selected or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct OriginatedRequest {
    /// `None`: this speaker (IPv6).
    pub next_hop: Option<IpAddr>,
    pub requirement: NextHopRequirement,
    /// Whether the next hop resolves now (RFC 4271 §9.1.2); `true` while the
    /// route is selected.
    pub resolves: bool,
}

/// One prefix toward one peer.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ExportStatus {
    pub prefix: Prefix,
    /// `None`: no route is selected.
    pub selected: Option<RouteSource>,
    pub selected_next_hop: Option<IpAddr>,
    pub originated: Option<OriginatedRequest>,
    pub eligibility: ExportEligibility,
    /// Eligible: the next hop the peer is to be sent. `NextHopRequired`: the
    /// one it would be sent instead.
    pub export_next_hop: Option<IpAddr>,
    pub delivery: ExportDelivery,
    /// The next hop of what the peer's Adj-RIB-Out holds.
    pub outbound_next_hop: Option<IpAddr>,
}

/// A `GetExportStatus` answer: the scope, and one status per prefix asked
/// for, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ExportReadback {
    pub scope: ExportScope,
    pub statuses: Vec<ExportStatus>,
}

/// The scope a caller pins a readback to (`expect_*_generation`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExpectedScope {
    pub config_generation: Option<u64>,
    pub session_generation: Option<u64>,
}
