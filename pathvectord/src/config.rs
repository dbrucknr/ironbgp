use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    num::NonZeroU16,
    path::{Path, PathBuf},
    time::Duration,
};

use pathvector_policy::DefaultAction;
use pathvector_session::transport::tcp_md5::Md5Enforcement;
use pathvector_types::SpeakerAsn;
use serde::{Deserialize, Serialize};

use crate::{management::access::ClientIdentity, owner_only_file::OwnerOnlyFile};

/// Top-level daemon configuration.
///
/// ```toml
/// [daemon]
/// local_as     = 65002
/// bgp_id       = "127.0.0.2"
/// hold_time    = 90          # optional, default 90 s
/// grpc_port    = 50051       # optional, default 50051; see [daemon.management]
/// bgp_port     = 179         # optional, default 179 (use 1179+ without CAP_NET_BIND_SERVICE)
/// metrics_port = 9179        # optional; omit to disable Prometheus scrape endpoint
/// health_port  = 9180        # optional; omit to disable /livez and /readyz
/// fib_required = false       # optional; true if forwarding depends on kernel routes
///
/// [[peers]]
/// address   = "127.0.0.1"
/// port      = 179         # optional, default 179
/// remote_as = 65001
/// ```
#[derive(Deserialize)]
pub struct Config {
    pub daemon: DaemonConfig,
    #[serde(default)]
    pub peers: Vec<PeerConfig>,
    /// Path to the dynamic-peer sidecar file.  Not present in TOML — set by
    /// the caller (e.g. `main`) after parsing so the daemon can persist peers
    /// added via `add_peer` across restarts.
    #[serde(skip)]
    pub sidecar_path: Option<PathBuf>,
}

/// The two routing tables of the kernel integration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FibTables {
    /// BGP routes are installed into, and cleaned up from, this table.
    pub install: u32,
    /// Next hops are resolved against this one; 0 is all tables.
    pub next_hop: u32,
}

/// `fib_table` names a table of its own and `next_hop_table` is not set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MissingNextHopTable {
    pub fib_table: u32,
}

impl std::fmt::Display for MissingNextHopTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let table = self.fib_table;
        write!(
            f,
            "[daemon] fib_table = {table} also needs next_hop_table, the table next hops \
             are resolved against (until now it was fib_table itself). Add one of: \
             next_hop_table = 254 to resolve them with the main table and keep \
             installing into table {table}; next_hop_table = {table} to keep resolving \
             them with table {table} alone; next_hop_table = 0 to compare all tables."
        )
    }
}

impl std::error::Error for MissingNextHopTable {}

impl DaemonConfig {
    /// The tables to install into and to resolve next hops against.
    ///
    /// # Errors
    ///
    /// [`MissingNextHopTable`] when `fib_table` is neither 254 nor 0 and
    /// `next_hop_table` is unset: neither table is a safe guess.
    pub fn fib_tables(&self) -> Result<FibTables, MissingNextHopTable> {
        let install = self.fib_table;
        let next_hop = match self.next_hop_table {
            Some(table) => table,
            None if install == default_fib_table() || install == 0 => install,
            None => return Err(MissingNextHopTable { fib_table: install }),
        };
        Ok(FibTables { install, next_hop })
    }
}

#[derive(Deserialize)]
pub struct DaemonConfig {
    /// This speaker's AS number. AS 0 is refused (RFC 7607).
    #[serde(deserialize_with = "speaker_as")]
    pub local_as: u32,
    pub bgp_id: Ipv4Addr,
    #[serde(default = "default_hold_time")]
    pub hold_time: u16,
    /// TCP port on which the gRPC management API listens.
    ///
    /// The address is `management.address`, loopback by default.  Set to `0`
    /// to disable the API entirely (not yet implemented — the server always
    /// starts when the daemon runs).
    #[serde(default = "default_grpc_port")]
    pub grpc_port: u16,
    /// Where the management API listens and who may use it.
    #[serde(default)]
    pub management: ManagementConfig,
    /// TCP port for the Prometheus `/metrics` scrape endpoint.
    ///
    /// When set, pathvectord binds an HTTP listener on `0.0.0.0:<metrics_port>`
    /// that serves standard Prometheus text format.  Omit (or set to `None`) to
    /// disable the endpoint entirely.
    ///
    /// The conventional port for BGP exporters is `9179`.
    ///
    /// ```toml
    /// [daemon]
    /// local_as     = 65001
    /// bgp_id       = "10.0.0.1"
    /// metrics_port = 9179
    /// ```
    #[serde(default)]
    pub metrics_port: Option<u16>,
    /// Whether this deployment forwards traffic through the kernel routes the
    /// daemon installs. When `true`, startup fails if the route writer cannot
    /// be opened, and the daemon is not ready while kernel integration is
    /// failing. Defaults to `false`, which suits a speaker that only
    /// originates or reflects routes: failures are then reported as degraded.
    ///
    /// ```toml
    /// [daemon]
    /// local_as     = 65001
    /// bgp_id       = "10.0.0.1"
    /// fib_required = true
    /// ```
    #[serde(default)]
    pub fib_required: bool,
    /// TCP port for the HTTP health endpoints, `/livez` and `/readyz`. Omit
    /// to disable them. A port that cannot be bound fails startup.
    ///
    /// ```toml
    /// [daemon]
    /// local_as    = 65001
    /// bgp_id      = "10.0.0.1"
    /// health_port = 9180
    /// ```
    #[serde(default)]
    pub health_port: Option<u16>,
    /// Address the health endpoints bind. Defaults to `127.0.0.1`; they are
    /// unauthenticated, so widen this only for probes that cannot use
    /// loopback.
    #[serde(default = "default_health_address")]
    pub health_address: IpAddr,
    /// TCP port on which pathvectord listens for inbound BGP connections.
    ///
    /// Peers that also dial out will trigger RFC 4271 §6.8 collision detection.
    /// Defaults to `179`.  Set to a non-privileged port (e.g. `1179`) for
    /// development or testing without `CAP_NET_BIND_SERVICE`.
    #[serde(default = "default_bgp_listen_port")]
    pub bgp_port: u16,
    /// Local IPv6 address used as `NEXT_HOP` when advertising IPv6 routes to
    /// eBGP peers (RFC 4760 §4.3).
    ///
    /// When absent, IPv6 routes are still received and stored in the local RIB
    /// but are only propagated to iBGP peers (where NEXT_HOP is passed through
    /// unchanged). Set this to enable full dual-stack eBGP.
    ///
    /// ```toml
    /// [daemon]
    /// local_as   = 65001
    /// bgp_id     = "10.0.0.1"
    /// local_ipv6 = "2001:db8::1"
    /// ```
    #[serde(default)]
    pub local_ipv6: Option<Ipv6Addr>,
    /// Route Reflector cluster identifier (RFC 4456).
    ///
    /// When any peer has `is_rr_client = true`, this daemon acts as a Route
    /// Reflector. The `cluster_id` is prepended to `CLUSTER_LIST` on every
    /// reflected route and used for loop detection. When omitted, defaults to
    /// the 32-bit representation of `bgp_id`.
    ///
    /// **Multi-cluster deployments:** if you run more than one independent RR
    /// cluster in the same AS, each cluster MUST have a distinct `cluster_id`.
    /// Without explicit configuration every cluster's `cluster_id` equals its
    /// RR's BGP ID — if two RRs share a BGP ID (unusual but possible), or if
    /// you rely on CLUSTER_LIST loop detection across clusters, set this field
    /// explicitly to a unique value per cluster. Using the same `cluster_id` in
    /// multiple clusters causes CLUSTER_LIST loop detection to fire incorrectly,
    /// dropping routes that should be accepted.
    ///
    /// ```toml
    /// [daemon]
    /// local_as   = 65001
    /// bgp_id     = "10.0.0.1"
    /// cluster_id = 1    # must be unique per cluster in multi-cluster setups
    /// ```
    #[serde(default)]
    pub cluster_id: Option<u32>,
    /// BGP Confederation Identifier (RFC 5065).
    ///
    /// When set, `local_as` is reinterpreted as this daemon's private
    /// Member-AS Number, and `confederation_id` becomes the AS number this
    /// speaker presents to the outside world: it is prepended into
    /// `AS_SEQUENCE` toward peers outside the confederation (instead of
    /// `local_as`), while `local_as` continues to be prepended into
    /// `AS_CONFED_SEQUENCE` toward peers marked `confederation_member = true`
    /// (see [`PeerConfig::confederation_member`]). Omit to disable
    /// confederation support entirely (the default) — existing pass-through
    /// interop with someone else's confederation is unaffected either way.
    ///
    /// ```toml
    /// [daemon]
    /// local_as         = 65001   # this router's private Member-AS Number
    /// bgp_id           = "10.0.0.1"
    /// confederation_id = 64500    # AS number advertised to the outside world
    /// ```
    #[serde(default, deserialize_with = "optional_speaker_as")]
    pub confederation_id: Option<u32>,
    /// Linux routing table into which BGP routes are installed (default: 254 = main).
    /// It does not say what next hops are resolved against; see
    /// `next_hop_table`, which is required when this is neither 254 nor 0.
    ///
    /// Set to a non-default value (e.g. 100) to keep BGP routes in a separate
    /// table and use policy routing (`ip rule`) to select them.
    ///
    /// ```toml
    /// [daemon]
    /// local_as       = 65001
    /// bgp_id         = "10.0.0.1"
    /// fib_table      = 100
    /// next_hop_table = 254
    /// ```
    #[serde(default = "default_fib_table")]
    pub fib_table: u32,
    /// Linux routing table `NEXT_HOP` is resolved against (RFC 4271 §3.2,
    /// §5.1.3): it decides which routes are selected, their IGP metric and the
    /// immediate next hop installed. `0` compares all tables as one; policy
    /// routing rules are not followed.
    ///
    /// Unset, it is 254 when `fib_table` is 254 and 0 when `fib_table` is 0.
    /// With any other `fib_table` it must be set: the daemon does not start
    /// without it.
    ///
    /// Routes installed by BGP, this daemon's or another's, never resolve a
    /// next hop. A `blackhole`, `unreachable`, `prohibit` or `throw` route
    /// makes what it covers unresolvable. Any other matching route resolves it,
    /// a default route included.
    #[serde(default)]
    pub next_hop_table: Option<u32>,
    /// Metric assigned to installed BGP routes (default: 20).
    ///
    /// Lower values are preferred. Choose a value higher than connected and
    /// static routes so BGP routes do not shadow them.
    ///
    /// ```toml
    /// [daemon]
    /// local_as   = 65001
    /// bgp_id     = "10.0.0.1"
    /// fib_metric = 200
    /// ```
    #[serde(default = "default_fib_metric")]
    pub fib_metric: u32,
    /// File recording which kernel routes are this daemon's, so that the next
    /// start removes those it left behind and no others. Unset, it is the
    /// configuration file's path with `.fib-journal` appended. It must be
    /// writable, and not shared between daemons.
    ///
    /// ```toml
    /// [daemon]
    /// local_as    = 65001
    /// bgp_id      = "10.0.0.1"
    /// fib_journal = "/var/lib/pathvectord/fib-journal"
    /// ```
    #[serde(default)]
    pub fib_journal: Option<PathBuf>,
    /// Whether routes are installed into the kernel (Linux only). `false` runs
    /// the control plane alone: next hops are still resolved against the
    /// kernel table, nothing is written to it, and no journal is needed.
    /// Cannot be `false` with `fib_required = true`.
    ///
    /// ```toml
    /// [daemon]
    /// local_as    = 65001
    /// bgp_id      = "10.0.0.1"
    /// fib_install = false
    /// ```
    #[serde(default = "default_true")]
    pub fib_install: bool,
    /// RFC 4724 §3: how long (in seconds) peers should hold our routes if our
    /// BGP session drops unexpectedly.
    ///
    /// When non-zero, pathvectord advertises the GracefulRestart capability with
    /// this restart time and the IPv4/IPv6 unicast families. The peer retains
    /// our routes for up to this many seconds after an unclean session loss,
    /// giving pathvectord time to reconnect and re-announce.
    ///
    /// Each family's Forwarding State bit (`forwarding_preserved`) is clear
    /// until this process has had an Established session with the peer, because
    /// startup removes the kernel routes of a previous run (RFC 4724 §4.1), and
    /// set afterwards. So a lost session does not flap our routes at the peer,
    /// but a restart of pathvectord does: the peer removes them when the new
    /// session establishes and learns them again.
    ///
    /// Set to `0` (the default) to list no address family.  Peers
    /// will still receive the GracefulRestart capability (required for EOR
    /// signalling) but will withdraw our routes immediately on session loss.
    ///
    /// The RFC 4724 maximum encodable value is 4095 seconds; larger values are
    /// silently clamped. Recommended range for DDoS blackhole use: 120–300.
    ///
    /// ```toml
    /// [daemon]
    /// local_as              = 65001
    /// bgp_id                = "10.0.0.1"
    /// graceful_restart_time = 120
    /// ```
    #[serde(default)]
    pub graceful_restart_time: u16,
    /// RFC 4724 §3: set the Restart State (R) bit in OPEN messages to signal
    /// that this daemon is the restarting speaker.
    ///
    /// Set this to `true` when restarting pathvectord during an active BGP
    /// session (e.g., during a planned upgrade or after a crash): peers then do
    /// not wait for our End-of-RIB before advertising to us. The bit is sent for
    /// `graceful_restart_time` seconds from startup, and not to a peer this
    /// process has already had a session with. It does not affect the Forwarding
    /// State bit. Leave `false` (the default) on normal first-time startup.
    ///
    /// Ignored when `graceful_restart_time = 0`.
    ///
    /// # Example
    ///
    /// ```toml
    /// [daemon]
    /// local_as              = 65001
    /// bgp_id                = "10.0.0.1"
    /// graceful_restart_time = 120
    /// restarting            = true   # set only when restarting; remove after
    /// ```
    #[serde(default)]
    pub restarting: bool,
    /// RFC 4724 §4.1: how long (in seconds) to defer outbound route
    /// advertisement after this daemon starts, giving peers time to
    /// re-send their full routing tables before we propagate anything
    /// based on a possibly-incomplete view.
    ///
    /// Applies the "Restarting Speaker" deferral to **outbound
    /// advertisement only** — Loc-RIB/FIB computation stays immediate, as
    /// today. This matches how BIRD implements graceful restart recovery
    /// (deferring export while tables repopulate normally), rather than
    /// the RFC's literal text of deferring route selection itself.
    ///
    /// While deferred, each address family (IPv4 unicast, IPv6 unicast)
    /// independently releases as soon as either (a) every currently- or
    /// eventually-established peer that advertises the GracefulRestart
    /// capability (and isn't itself restarting) has sent its End-of-RIB
    /// marker for that family, or (b) this timer expires — whichever
    /// comes first. Once released, a family never re-defers, even if a
    /// peer later disconnects.
    ///
    /// Unlike `restarting`, this applies on **every** startup when
    /// non-zero — it is not gated behind the `restarting` flag, since it
    /// protects against advertising based on incomplete peer state
    /// regardless of whether this restart was planned.
    ///
    /// Set to `0` (the default) to disable — outbound advertisement is
    /// never deferred.
    ///
    /// ```toml
    /// [daemon]
    /// local_as                = 65001
    /// bgp_id                  = "10.0.0.1"
    /// selection_deferral_time = 120
    /// ```
    #[serde(default)]
    pub selection_deferral_time: u16,
    /// RPKI Route Origin Validation via the RTR protocol (RFC 8210 / RFC 6810).
    ///
    /// When present, pathvectord connects to an external RPKI validator
    /// (Routinator, rpki-client, OctoRPKI, Cloudflare gortr, etc.) and
    /// maintains a live ROA validity cache. Connection failures are logged
    /// and retried in the background — they never prevent the daemon from
    /// starting or processing BGP sessions. Omit this table to disable RPKI
    /// support (the default).
    ///
    /// Phase 1: read-only cache queryable via gRPC/CLI. Does not affect
    /// route acceptance or best-path selection.
    ///
    /// ```toml
    /// [daemon.rpki]
    /// host = "127.0.0.1"
    /// port = 3323
    /// ```
    #[serde(default)]
    pub rpki: Option<RpkiConfig>,
    /// What to do when a peer has `md5_password` but this host cannot
    /// enforce TCP MD5 (kernel built without `CONFIG_TCP_MD5SIG`, a non-Linux
    /// build, or an IPv6 peer).
    ///
    /// - `"required"` (default): the session does not connect, and the
    ///   connect error is logged. RFC 5925 §8: an endpoint configured to
    ///   require TCP MD5 must sign all outgoing segments and validate all
    ///   incoming ones.
    /// - `"best-effort"`: the session connects **without authentication** and
    ///   a warning is logged on every connection attempt. Meant for
    ///   development hosts such as Docker Desktop, whose kernel lacks TCP MD5.
    ///
    /// ```toml
    /// [daemon]
    /// local_as            = 65001
    /// bgp_id              = "10.0.0.1"
    /// tcp_md5_enforcement = "best-effort"   # development only
    /// ```
    #[serde(default)]
    pub tcp_md5_enforcement: TcpMd5EnforcementConfig,
}

/// `[daemon.management]`: the gRPC management API's exposure and access control.
///
/// By default it listens on loopback only, in plaintext, with reflection off.
/// A non-loopback `address` needs either `tls` or `allow_insecure = true`.
///
/// ```toml
/// [daemon.management]
/// address = "192.0.2.10"
///
/// [daemon.management.tls]
/// certificate   = "tls/server.pem"      # relative to this file's directory
/// private_key   = "tls/server.key"
/// client_ca     = "tls/client-ca.pem"
/// read_clients  = ["dns:monitor.example"]
/// write_clients = ["uri:spiffe://example/controller"]
/// ```
#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct ManagementConfig {
    /// IP address to bind. Default `127.0.0.1`.
    #[serde(default = "default_management_address")]
    pub address: IpAddr,
    /// Serve gRPC reflection, which describes the API to any permitted client.
    /// Default `false`.
    #[serde(default)]
    pub reflection: bool,
    /// Serve a non-loopback address in plaintext without authentication: any
    /// host that can reach it can change routing. Default `false`.
    #[serde(default)]
    pub allow_insecure: bool,
    /// Mutual TLS. When present, every client needs a certificate.
    #[serde(default)]
    pub tls: Option<ManagementTlsConfig>,
}

impl Default for ManagementConfig {
    fn default() -> Self {
        Self {
            address: default_management_address(),
            reflection: false,
            allow_insecure: false,
            tls: None,
        }
    }
}

/// `[daemon.management.tls]`. All files are PEM, read once at startup.
///
/// A client is identified by a Subject Alternative Name of its certificate,
/// written `dns:<name>` or `uri:<uri>`. A certificate with no listed name is
/// denied every call.
#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct ManagementTlsConfig {
    /// The server's certificate, followed by any intermediates.
    pub certificate: PathBuf,
    /// The private key for `certificate`.
    pub private_key: PathBuf,
    /// The CA certificates that client certificates must chain to.
    pub client_ca: PathBuf,
    /// Identities that may only inspect state.
    #[serde(default)]
    pub read_clients: Vec<ClientIdentity>,
    /// Identities that may inspect and change state.
    #[serde(default)]
    pub write_clients: Vec<ClientIdentity>,
}

fn default_management_address() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

/// A configured AS number that identifies a BGP speaker: AS 0 is refused
/// (RFC 7607 §2, via [`SpeakerAsn`]), since no session could use it.
fn speaker_as<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    SpeakerAsn::try_from(u32::deserialize(d)?)
        .map(SpeakerAsn::as_u32)
        .map_err(serde::de::Error::custom)
}

/// [`speaker_as`] for an optional field.
fn optional_speaker_as<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
    speaker_as(d).map(Some)
}

/// RTR server connection settings for RPKI Route Origin Validation.
#[derive(Deserialize, Clone)]
pub struct RpkiConfig {
    pub host: String,
    /// TCP port of the RTR server. Defaults to `3323`, Routinator's default
    /// `--rtr` listen port (confirmed against `nlnetlabs/routinator`'s
    /// published Docker image, which exposes `3323/tcp` for RTR and
    /// `8323/tcp` for its HTTP status/metrics API — an earlier default of
    /// `8323` here was a mix-up between the two).
    #[serde(default = "default_rtr_port")]
    pub port: u16,
    /// Reject routes whose RFC 6811 validity is `Invalid` — a covering ROA
    /// exists but names a different origin AS, or the announcement is more
    /// specific than the ROA's max length allows. `Valid` and `NotFound`
    /// routes are unaffected. Matches RFC 7115 / BIRD / FRR default
    /// convention. Applied to every configured peer's import policy, IPv4
    /// and IPv6. Set to `false` to run RPKI in monitoring-only mode (cache
    /// still queryable via `pathvector rpki status`/`validate`, but nothing
    /// is filtered).
    #[serde(default = "default_true")]
    pub reject_invalid: bool,
}

fn default_rtr_port() -> u16 {
    3323
}

fn default_true() -> bool {
    true
}

fn default_fib_table() -> u32 {
    254
}

fn default_fib_metric() -> u32 {
    20
}

fn default_hold_time() -> u16 {
    90
}

fn default_health_address() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

fn default_grpc_port() -> u16 {
    50051
}

fn default_bgp_listen_port() -> u16 {
    179
}

/// TOML representation of the import policy default action for a peer.
///
/// Controls what happens to routes that do not match any import policy term.
/// When omitted, eBGP peers default to `"reject"` (RFC 8212) and iBGP peers
/// default to `"accept"`.
///
/// ```toml
/// [[peers]]
/// address        = "10.0.0.1"
/// remote_as      = 65001
/// import_default = "accept"   # explicit opt-in for an eBGP peer
/// ```
#[derive(Serialize, Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
pub enum ImportDefault {
    /// Accept routes that matched no term.
    Accept,
    /// Reject routes that matched no term.
    Reject,
}

impl From<ImportDefault> for DefaultAction {
    fn from(d: ImportDefault) -> Self {
        match d {
            ImportDefault::Accept => DefaultAction::Accept,
            ImportDefault::Reject => DefaultAction::Reject,
        }
    }
}

/// TOML representation of the export policy default action for a peer.
///
/// Controls what happens to best routes that do not match any export policy
/// term before they are advertised to this peer.  When omitted, eBGP peers
/// default to `"reject"` (RFC 8212) and iBGP peers default to `"accept"`.
///
/// ```toml
/// [[peers]]
/// address        = "10.0.0.2"
/// remote_as      = 65002
/// export_default = "accept"   # explicit opt-in for an eBGP peer
/// ```
#[derive(Serialize, Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
pub enum ExportDefault {
    /// Re-advertise routes that matched no term.
    Accept,
    /// Suppress routes that matched no term.
    Reject,
}

impl From<ExportDefault> for DefaultAction {
    fn from(d: ExportDefault) -> Self {
        match d {
            ExportDefault::Accept => DefaultAction::Accept,
            ExportDefault::Reject => DefaultAction::Reject,
        }
    }
}

/// TOML representation of a peer's RFC 9234 BGP Role.
///
/// Declares the local speaker's role *on this specific session* — not a
/// property of the AS itself. The same AS can be a `provider` on one session
/// and a `customer` on another. When set, pathvectord advertises the BGP
/// Role capability and enforces RFC 9234's `ONLY_TO_CUSTOMER` route-leak
/// prevention for this peer; when omitted, neither happens (matches the
/// RFC's own non-strict default of not requiring Role at all).
///
/// ```toml
/// [[peers]]
/// address   = "10.0.0.1"
/// remote_as = 65001
/// role      = "customer"   # this peer is our customer — we are their provider
/// ```
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PeerRole {
    /// We provide transit to this peer.
    Provider,
    /// We operate a route server (typically at an IXP) and this peer is a
    /// participant, not our route-server-client.
    #[serde(rename = "rs")]
    RouteServer,
    /// This peer is a route-server-client of ours.
    #[serde(rename = "rs_client")]
    RsClient,
    /// This peer provides transit to us.
    Customer,
    /// Lateral peering — neither side provides transit to the other.
    Peer,
}

impl From<PeerRole> for pathvector_types::Role {
    fn from(r: PeerRole) -> Self {
        match r {
            PeerRole::Provider => Self::Provider,
            PeerRole::RouteServer => Self::RouteServer,
            PeerRole::RsClient => Self::RsClient,
            PeerRole::Customer => Self::Customer,
            PeerRole::Peer => Self::Peer,
        }
    }
}

/// How long a route may stay stale under Graceful Restart: the RFC 8538 §4.1
/// "stale timer", configured in seconds.
///
/// §4.1: "an implementation MUST support a (configurable) timer, called the
/// "stale timer", that imposes this upper bound. A suggested default value for
/// the stale timer is 180 seconds. An implementation MAY provide the option to
/// disable the timer (i.e., to provide an infinite retention time) but MUST NOT
/// do so by default."
///
/// The default is therefore bounded, and only an explicit `0` disables it.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(from = "u16", into = "u16")]
pub struct StaleRouteTime(Option<NonZeroU16>);

impl StaleRouteTime {
    /// The longest a stale route is retained, or `None` if the timer is off.
    #[must_use]
    pub fn limit(self) -> Option<Duration> {
        self.0
            .map(|secs| Duration::from_secs(u64::from(secs.get())))
    }
}

impl Default for StaleRouteTime {
    /// RFC 8538 §4.1's suggested 180 seconds.
    fn default() -> Self {
        Self::from(180)
    }
}

impl From<u16> for StaleRouteTime {
    /// Seconds; `0` disables the timer.
    fn from(secs: u16) -> Self {
        Self(NonZeroU16::new(secs))
    }
}

impl From<StaleRouteTime> for u16 {
    fn from(time: StaleRouteTime) -> Self {
        time.0.map_or(0, NonZeroU16::get)
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct PeerConfig {
    /// The peer's address — either IPv4 or IPv6. Determines which TCP
    /// transport family the session dials/accepts over; independent of
    /// which NLRI address families (IPv4/IPv6 unicast) are actually
    /// exchanged once established (see RFC 4760).
    pub address: IpAddr,
    #[serde(default = "default_bgp_port")]
    pub port: u16,
    #[serde(deserialize_with = "speaker_as")]
    pub remote_as: u32,
    /// Default action when no import policy term matches for IPv4 routes.
    ///
    /// When omitted: eBGP peers default to `"reject"` (RFC 8212 compliance);
    /// iBGP peers default to `"accept"`. Set explicitly to override.
    #[serde(default)]
    pub import_default: Option<ImportDefault>,
    /// Default action when no import policy term matches for IPv6 routes.
    ///
    /// When omitted, falls back to `import_default`. This lets operators
    /// accept IPv4 routes while still applying RFC 8212 reject semantics to
    /// IPv6, or vice-versa.
    ///
    /// ```toml
    /// [[peers]]
    /// address           = "198.51.100.1"
    /// remote_as         = 64496
    /// import_default    = "accept"    # accept IPv4
    /// import_default_v6 = "reject"    # but reject IPv6 from this peer
    /// ```
    #[serde(default)]
    pub import_default_v6: Option<ImportDefault>,
    /// Default action when no export policy term matches.
    ///
    /// When omitted: eBGP peers default to `"reject"` (RFC 8212 compliance);
    /// iBGP peers default to `"accept"`. Set explicitly to override.
    #[serde(default)]
    pub export_default: Option<ExportDefault>,
    /// RFC 2385 TCP MD5 authentication key shared with this peer.
    ///
    /// When set, the kernel signs every TCP segment pathvectord sends to this
    /// peer and drops segments from it that are unsigned or wrongly signed.
    /// The peer must be configured with the same key. Must be 1 to 80 bytes:
    /// an empty or longer value is a config error (Linux would read an empty
    /// key as "delete the key", and rejects keys over 80 bytes). Omit to
    /// disable MD5 (default).
    ///
    /// If the host cannot enforce the key (a kernel without
    /// `CONFIG_TCP_MD5SIG`, a non-Linux build, or an IPv6 peer), the session
    /// does not connect unless `[daemon] tcp_md5_enforcement = "best-effort"`.
    ///
    /// Currently applied to outbound connections only; inbound listener keys
    /// are tracked in issue #66.
    ///
    /// ```toml
    /// [[peers]]
    /// address      = "198.51.100.1"
    /// remote_as    = 64496
    /// md5_password = "secret"
    /// ```
    #[serde(default)]
    pub md5_password: Option<Md5Password>,
    /// Whether this peer is a Route Reflector client (RFC 4456).
    ///
    /// When `true`, the daemon acts as a Route Reflector for this peer:
    /// routes received from this client are reflected to all other clients and
    /// to non-client iBGP peers (with `ORIGINATOR_ID` and `CLUSTER_LIST`
    /// attributes set). Routes from non-client iBGP peers are reflected to
    /// this client. Defaults to `false`.
    ///
    /// The `daemon.cluster_id` setting must also be set (or defaults to
    /// `bgp_id`) for the reflector to operate correctly.
    ///
    /// ```toml
    /// [[peers]]
    /// address      = "10.0.0.2"
    /// remote_as    = 65001
    /// is_rr_client = true
    /// ```
    #[serde(default)]
    pub is_rr_client: bool,
    /// Force the NEXT_HOP attribute to the local router address when
    /// advertising routes to this peer over iBGP.
    ///
    /// Required when the route reflector is also an eBGP border router and
    /// its iBGP clients cannot reach the eBGP next-hop directly.  Has no
    /// effect on eBGP peers (NEXT_HOP is always rewritten for eBGP).
    ///
    /// ```toml
    /// [[peers]]
    /// address       = "10.0.0.2"
    /// remote_as     = 65001
    /// next_hop_self = true
    /// ```
    #[serde(default)]
    pub next_hop_self: bool,
    /// Per-peer BGP hold time in seconds, overriding `daemon.hold_time`.
    ///
    /// When omitted the peer inherits the daemon-level `hold_time` (default 90 s).
    /// Setting `0` disables the hold timer for this peer (keepalives are still
    /// sent but expiry is not checked). Must be ≥ 3 or exactly 0.
    ///
    /// ```toml
    /// [[peers]]
    /// address   = "10.0.0.2"
    /// remote_as = 65001
    /// hold_time = 30
    /// ```
    #[serde(default)]
    pub hold_time: Option<u16>,
    /// UTF-8 reason string sent in the CEASE/AdministrativeShutdown NOTIFICATION
    /// when this peer is administratively removed (RFC 9003).
    ///
    /// At the wire layer, a longer string is cut to the whole characters that
    /// fit in 128 bytes (RFC 9003 §2, §3).
    /// When omitted the CEASE carries no diagnostic payload.
    ///
    /// ```toml
    /// [[peers]]
    /// address          = "10.0.0.2"
    /// remote_as        = 65001
    /// shutdown_message = "going down for maintenance"
    /// ```
    #[serde(default)]
    pub shutdown_message: Option<String>,
    /// RFC 4271 §8.1 ConnectRetry timer in seconds.
    ///
    /// How long to wait before retrying a failed TCP connection to this peer.
    /// Defaults to 120 s per the RFC recommendation. Reduce for
    /// latency-sensitive deployments or test environments.
    ///
    /// ```toml
    /// [[peers]]
    /// address             = "10.0.0.2"
    /// remote_as           = 65001
    /// connect_retry_time  = 5
    /// ```
    #[serde(default)]
    pub connect_retry_time: Option<u16>,
    /// Maximum number of prefixes (IPv4 + IPv6 combined) accepted from this
    /// peer before the session is torn down with a CEASE/MaximumNumberOfPrefixes
    /// NOTIFICATION (RFC 4486 §4).
    ///
    /// When omitted no prefix limit is enforced. Setting this protects against
    /// misconfigured or misbehaving peers flooding the RIB.
    ///
    /// ```toml
    /// [[peers]]
    /// address      = "10.0.0.2"
    /// remote_as    = 65001
    /// max_prefixes = 500000
    /// ```
    /// Maximum IPv4 prefixes accepted from this peer (RFC 4486 §4).
    ///
    /// Checked against the IPv4 Adj-RIB-In size after each UPDATE.
    /// When exceeded, the session is torn down with a
    /// CEASE/MaximumNumberOfPrefixesReached NOTIFICATION.
    #[serde(default)]
    pub max_prefixes_v4: Option<u32>,
    /// Maximum IPv6 prefixes accepted from this peer (RFC 4486 §4).
    ///
    /// Checked independently of `max_prefixes_v4`. Either limit firing
    /// causes the session to be torn down.
    #[serde(default)]
    pub max_prefixes_v6: Option<u32>,
    /// Seconds after a max-prefix CEASE at which the session is started again.
    ///
    /// Applies when either `max_prefixes_v4` or `max_prefixes_v6` is exceeded.
    /// With a positive value the session stays down for that long, neither
    /// dialling nor accepting a connection, and is then started again,
    /// independently of `connect_retry_time`.
    ///
    /// Absent (the default) or `0` keeps the session down. It does not
    /// reconnect, and a connection from the peer does not bring it back. To
    /// clear it:
    ///
    /// - restart the daemon, which reads this peer's limits from the config
    ///   again (the held-down state is not persisted); or
    /// - remove the peer and add it again (`RemovePeer`, then `AddPeer` once
    ///   it has left `ListPeers`). The re-added peer has only the settings
    ///   `AddPeer` carries, which do not include a prefix limit, until the
    ///   daemon restarts.
    ///
    /// `SoftReset` does not clear it, nor does `AddPeer` on its own. When to
    /// restart is local policy (RFC 4271 §8.1.1); no RFC defines it.
    ///
    /// ```toml
    /// [[peers]]
    /// address                = "10.0.0.2"
    /// remote_as              = 65001
    /// max_prefixes_v4        = 500000
    /// max_prefixes_v6        = 100000
    /// max_prefixes_restart   = 300
    /// ```
    #[serde(default)]
    pub max_prefixes_restart: Option<u16>,
    /// RFC 9234 BGP Role for this session. Omit to disable Role capability
    /// negotiation and OTC-based route-leak prevention entirely for this
    /// peer (the RFC's own non-strict default).
    ///
    /// ```toml
    /// [[peers]]
    /// address   = "10.0.0.1"
    /// remote_as = 65001
    /// role      = "customer"
    /// ```
    #[serde(default)]
    pub role: Option<PeerRole>,
    /// Whether this peer is a fellow Member-AS within the same BGP
    /// confederation (RFC 5065), rather than a genuine external peer.
    ///
    /// Requires `daemon.confederation_id` to also be set — a peer with
    /// `confederation_member = true` under an unconfigured confederation is
    /// treated as a plain eBGP peer (with a warning), the same
    /// graceful-degradation pattern used by [`PeerConfig::role`] for
    /// iBGP-configured Role. When both are set, this session is classified
    /// as [`pathvector_types::PeerType::ConfedMember`]: AS_PATH is prepended
    /// into `AS_CONFED_SEQUENCE` (not `AS_SEQUENCE`), LOCAL_PREF and MED are
    /// passed through unchanged, and best-path preference matches `Internal`.
    ///
    /// ```toml
    /// [[peers]]
    /// address              = "10.0.0.2"
    /// remote_as            = 64501
    /// confederation_member = true
    /// ```
    #[serde(default)]
    pub confederation_member: bool,
    /// RFC 8538 §4.1 "stale timer": the longest, in seconds, that a route kept
    /// by Graceful Restart may stay stale. See [`StaleRouteTime`].
    ///
    /// **Omitted: 180 s**, the RFC's suggested default. `0` disables the timer,
    /// so a stale route is then bounded only by the peer's Restart Time (until
    /// the session is back) and its End-of-RIB (after).
    ///
    /// The time runs from the session loss that made a route stale.
    /// Reconnecting does not restart it, and neither does losing the session
    /// again before the peer has re-announced the route. A value shorter than
    /// the peer's Restart Time removes its routes before that time is up.
    ///
    /// Has no effect unless the peer negotiates Graceful Restart. Dynamic peers
    /// added over gRPC use the default.
    ///
    /// ```toml
    /// [[peers]]
    /// address          = "10.0.0.2"
    /// remote_as        = 65001
    /// stale_route_time = 360
    /// ```
    #[serde(default)]
    pub stale_route_time: StaleRouteTime,
    /// RFC 7999 BLACKHOLE: the prefixes this peer is authorized to blackhole
    /// on this session. **Setting it is the agreement to honor BLACKHOLE here.**
    ///
    /// RFC 7999 §3.3: "BGP speakers in a bilateral peering relationship using
    /// the BLACKHOLE community MUST only accept and honor BGP announcements
    /// carrying the BLACKHOLE community under the two following conditions:
    /// the announced prefix is covered by an equal or shorter prefix that the
    /// neighboring network is authorized to advertise; the receiving party
    /// agreed to honor the BLACKHOLE community on the particular BGP session."
    ///
    /// **Omitted (the default): denied.** RFC 7999 §4: without an explicit
    /// directive "network elements SHOULD NOT discard traffic destined towards
    /// IP prefixes that are tagged with the BLACKHOLE community." A
    /// BLACKHOLE-tagged announcement on a denied session is ignored — no null
    /// route, no Loc-RIB entry, nothing exported — whatever the import
    /// defaults say.
    ///
    /// When set, a BLACKHOLE-tagged announcement whose prefix is covered by one
    /// of these (equal or shorter; `/32` and `/128` host routes inside an
    /// authorized `/24` or `/48` are covered) programs a kernel null route. It
    /// is honored **instead of** the session's import policy, so origin
    /// validation (RFC 6811) and `import_default = "reject"` cannot block it
    /// (RFC 7999 §3.3: "An operator MUST ensure that origin validation
    /// techniques … do not inadvertently block legitimate announcements
    /// carrying the BLACKHOLE community"). An RFC 9234 route leak is still
    /// rejected. Authorized blackholes are never added to the Loc-RIB and so
    /// are never advertised to other peers (RFC 7999 §3.2).
    ///
    /// Must be a non-empty list of IPv4/IPv6 prefixes in canonical (no host
    /// bits) CIDR form. Dynamic peers added over gRPC have no blackhole
    /// agreement.
    ///
    /// ```toml
    /// [[peers]]
    /// address                       = "198.51.100.1"
    /// remote_as                     = 64496
    /// blackhole_authorized_prefixes = ["192.0.2.0/24", "2001:db8:100::/40"]
    /// ```
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blackhole_authorized_prefixes: Option<crate::blackhole::BlackholeScope>,
}

fn default_bgp_port() -> u16 {
    179
}

// ── TCP MD5 ───────────────────────────────────────────────────────────────────

/// A peer's TCP MD5 password, shared with `pathvector-client`. Validated when
/// it is parsed (1 to 80 bytes), redacted by `Debug`, and written to the
/// dynamic-peer sidecar in clear text so that it survives a restart.
pub use pathvector_credentials::Md5Password;

/// `[daemon] tcp_md5_enforcement`: `"required"` (default) or `"best-effort"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TcpMd5EnforcementConfig {
    /// Refuse to connect when a configured key cannot be enforced.
    #[default]
    Required,
    /// Connect unauthenticated, with a warning, when a configured key cannot
    /// be enforced.
    BestEffort,
}

impl From<TcpMd5EnforcementConfig> for Md5Enforcement {
    fn from(c: TcpMd5EnforcementConfig) -> Self {
        match c {
            TcpMd5EnforcementConfig::Required => Self::Required,
            TcpMd5EnforcementConfig::BestEffort => Self::BestEffort,
        }
    }
}

// ── Dynamic peer persistence ──────────────────────────────────────────────────

/// Internal sidecar file format: a flat `[[peers]]` list, kept as raw TOML
/// tables so one entry that fails validation cannot take the others with it.
#[derive(Serialize, Deserialize, Default)]
struct SidecarFile {
    #[serde(default)]
    peers: Vec<toml::Table>,
}

/// A sidecar read from disk: the entries that are valid peers, and the raw
/// entries that are not (kept so a write never discards them).
#[derive(Default)]
struct LoadedSidecar {
    peers: Vec<PeerConfig>,
    rejected: Vec<toml::Table>,
}

/// Why the sidecar could not be read at all. Holds a description that never
/// quotes the file (see [`describe_toml_error`]).
struct SidecarUnreadable(String);

/// Persists dynamically-added peers to a TOML sidecar file so they survive
/// daemon restarts.
///
/// The sidecar lives next to the static config file (or at an explicit path)
/// and uses the same `[[peers]]` format, making it easy to inspect or edit
/// manually.  Writes are atomic: the new content is written to a `.tmp` file
/// then `rename`d over the target, so a crash mid-write never corrupts the
/// sidecar.
///
/// An entry that is not a valid peer (for example an `md5_password` that is
/// empty or longer than 80 bytes, which older versions accepted) is logged,
/// skipped at load, and written back unchanged, so the operator can fix it.
/// A file that cannot be read or parsed as TOML at all is never overwritten:
/// writes are refused (and logged) until it is fixed or removed.
///
/// The file holds TCP MD5 passwords in clear text, so it is an
/// [`OwnerOnlyFile`]: every write produces a new file with mode 0600, and
/// [`load`](Self::load) removes group and other access from an existing one.
pub struct DynamicPeerStore {
    file: OwnerOnlyFile,
}

impl DynamicPeerStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            file: OwnerOnlyFile::new(path),
        }
    }

    /// Load all valid persisted dynamic peers.  Returns an empty vec if the
    /// sidecar does not exist yet (first run) or cannot be parsed (logged).
    ///
    /// Also removes any group and other access from the file, which older
    /// versions created with the process umask.
    pub fn load(&self) -> Vec<PeerConfig> {
        let peers = match Self::load_sync(self.file.path()) {
            Ok(loaded) => loaded.peers,
            Err(SidecarUnreadable(why)) => {
                tracing::error!(
                    path = %self.file.path().display(),
                    "dynamic peer sidecar unreadable, no dynamic peers loaded \
                     and the file will not be modified: {why}"
                );
                vec![]
            }
        };
        // After the read, so that it can never be the cause of a failed one.
        self.restrict_access();
        peers
    }

    fn restrict_access(&self) {
        let path = self.file.path().display();
        match self.file.restrict() {
            Ok(None) => {}
            Ok(Some(change)) => tracing::warn!(
                %path,
                "dynamic peer sidecar was accessible to other users; its mode \
                 is changed from {} to {}",
                change.from,
                change.to
            ),
            Err(e) => tracing::warn!(
                %path,
                "dynamic peer sidecar may be readable by other users and its \
                 mode could not be changed: {e}"
            ),
        }
    }

    /// Upsert a peer into the sidecar (replace by address if already present).
    pub async fn upsert(&self, peer: PeerConfig) {
        let file = self.file.clone();
        tokio::task::spawn_blocking(move || {
            Self::modify_sync(&file, |s| {
                s.peers.retain(|p| p.address != peer.address);
                s.rejected
                    .retain(|t| raw_address(t) != Some(peer.address.to_string()));
                s.peers.push(peer);
            });
        })
        .await
        .ok();
    }

    /// Remove a peer from the sidecar by address.
    pub async fn remove(&self, address: IpAddr) {
        let file = self.file.clone();
        tokio::task::spawn_blocking(move || {
            Self::modify_sync(&file, |s| s.peers.retain(|p| p.address != address));
        })
        .await
        .ok();
    }

    /// Loads, applies `change`, and writes back — unless the file could not
    /// be read, in which case nothing is written.
    fn modify_sync(file: &OwnerOnlyFile, change: impl FnOnce(&mut LoadedSidecar)) {
        match Self::load_sync(file.path()) {
            Ok(mut loaded) => {
                change(&mut loaded);
                Self::write_sync(file, &loaded);
            }
            Err(SidecarUnreadable(why)) => tracing::error!(
                path = %file.path().display(),
                "not persisting dynamic peer change: the sidecar is unreadable \
                 and will not be overwritten ({why}); fix or remove the file"
            ),
        }
    }

    fn load_sync(path: &Path) -> Result<LoadedSidecar, SidecarUnreadable> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(LoadedSidecar::default());
            }
            Err(e) => return Err(SidecarUnreadable(e.to_string())),
        };
        let file: SidecarFile = toml::from_str(&text)
            .map_err(|e| SidecarUnreadable(describe_toml_error(&e, Some(&text))))?;

        let mut loaded = LoadedSidecar::default();
        for table in file.peers {
            match toml::Value::Table(table.clone()).try_into::<PeerConfig>() {
                Ok(peer) => loaded.peers.push(peer),
                Err(e) => {
                    tracing::error!(
                        path = %path.display(),
                        peer = raw_address(&table).as_deref().unwrap_or("<no address>"),
                        "skipping invalid dynamic peer (kept in the file): {}",
                        describe_toml_error(&e, None)
                    );
                    loaded.rejected.push(table);
                }
            }
        }
        Ok(loaded)
    }

    fn write_sync(file: &OwnerOnlyFile, sidecar: &LoadedSidecar) {
        let mut peers = Vec::with_capacity(sidecar.peers.len() + sidecar.rejected.len());
        for peer in &sidecar.peers {
            match toml::Table::try_from(peer) {
                Ok(table) => peers.push(table),
                Err(e) => {
                    tracing::warn!("failed to serialise dynamic peers: {e}");
                    return;
                }
            }
        }
        peers.extend(sidecar.rejected.iter().cloned());
        let text = match toml::to_string(&SidecarFile { peers }) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!("failed to serialise dynamic peers: {e}");
                return;
            }
        };
        if let Err(e) = file.replace(text.as_bytes()) {
            tracing::warn!(path = %file.path().display(), "failed to persist dynamic peers: {e}");
        }
    }
}

/// The `address` of a raw sidecar entry, for logs and de-duplication.
fn raw_address(table: &toml::Table) -> Option<String> {
    table.get("address")?.as_str().map(str::to_owned)
}

/// Describes a TOML error without quoting the input.
///
/// `toml::de::Error`'s `Display` prints the offending source line, which can
/// contain an `md5_password`. This returns only the parser's message and,
/// when `text` is given, the line number.
pub fn describe_toml_error(err: &toml::de::Error, text: Option<&str>) -> String {
    let message = err.message().trim_end();
    match (err.span(), text) {
        (Some(span), Some(text)) => {
            let line = text
                .get(..span.start)
                .map_or(0, |before| before.matches('\n').count())
                + 1;
            format!("{message} (line {line})")
        }
        _ => message.to_owned(),
    }
}

#[cfg(test)]
mod sidecar_tests {
    use std::net::Ipv4Addr;

    use super::*;

    fn peer(octet: u8, remote_as: u32) -> PeerConfig {
        PeerConfig {
            address: IpAddr::V4(Ipv4Addr::new(10, 0, 0, octet)),
            port: 179,
            remote_as,
            import_default: None,
            import_default_v6: None,
            export_default: None,
            md5_password: None,
            is_rr_client: false,
            next_hop_self: false,
            hold_time: None,
            shutdown_message: None,
            connect_retry_time: None,
            max_prefixes_v4: None,
            max_prefixes_v6: None,
            max_prefixes_restart: None,
            role: None,
            confederation_member: false,
            stale_route_time: Default::default(),
            blackhole_authorized_prefixes: None,
        }
    }

    /// Runs `body` as the test `name` in a child process of its own: the
    /// test binary is run again, filtered to that one test, and must pass.
    ///
    /// For the tests that check what `tracing` logs. tracing-core caches
    /// each callsite's interest process-wide, and while only one scoped
    /// subscriber is alive it registers a callsite against the default of
    /// whichever thread reaches it first, without a lock. A test running
    /// in parallel with no subscriber (`invalid_entry_does_not_drop_valid_peers`
    /// logs through the same callsite) can then cache it as never enabled,
    /// and the capturing test sees no output. In the child, nothing else
    /// runs.
    fn in_own_process(name: &str, body: impl FnOnce()) {
        const CHILD: &str = "PATHVECTORD_ISOLATED_TEST";
        let module = module_path!();
        let module = module.split_once("::").map_or(module, |(_, m)| m);
        let test = format!("{module}::{name}");
        if std::env::var(CHILD).is_ok_and(|v| v == test) {
            body();
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([test.as_str(), "--exact", "--test-threads=1"])
            .env(CHILD, &test)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "{test} failed in its own process:\n{stdout}\n{stderr}"
        );
        assert!(
            stdout.contains("1 passed"),
            "{test} did not run in its own process:\n{stdout}\n{stderr}"
        );
    }

    /// Captures what `f` logs through `tracing`, as plain text. Call it only
    /// inside [`in_own_process`].
    fn capture_logs<R>(f: impl FnOnce() -> R) -> (R, String) {
        #[derive(Clone, Default)]
        struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buf {
            type Writer = Buf;
            fn make_writer(&'a self) -> Buf {
                self.clone()
            }
        }
        let buf = Buf::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .finish();
        let out = tracing::subscriber::with_default(subscriber, f);
        let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        (out, text)
    }

    const SECRET: &str = "review-valid-secret";

    /// PR #124 review: `toml::de::Error`'s `Display` quotes the offending
    /// source line, so logging it would print a password that sits next to
    /// a syntax error. Diagnostics must not echo the file.
    #[test]
    fn unparseable_sidecar_log_does_not_reveal_passwords() {
        in_own_process("unparseable_sidecar_log_does_not_reveal_passwords", || {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("dynamic_peers.toml");
            std::fs::write(
                &path,
                format!(
                    "[[peers]]\naddress = \"10.0.0.1\"\nremote_as = 65001\nmd5_password = \"{SECRET}\" oops\n"
                ),
            )
            .unwrap();

            let (peers, logs) = capture_logs(|| DynamicPeerStore::new(path).load());
            assert!(peers.is_empty());
            assert!(!logs.is_empty(), "the failure must still be logged");
            assert!(!logs.contains(SECRET), "password leaked into logs: {logs}");
        });
    }

    /// Same for a password the validator rejects (over 80 bytes): the
    /// rejection is logged, the password is not.
    #[test]
    fn rejected_sidecar_password_is_not_logged() {
        in_own_process("rejected_sidecar_password_is_not_logged", || {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("dynamic_peers.toml");
            let long = format!("{SECRET}-{}", "x".repeat(80));
            std::fs::write(
                &path,
                format!(
                    "[[peers]]\naddress = \"10.0.0.1\"\nremote_as = 65001\nmd5_password = \"{long}\"\n"
                ),
            )
            .unwrap();

            let (_, logs) = capture_logs(|| DynamicPeerStore::new(path).load());
            assert!(
                logs.contains("too long"),
                "rejection must be logged: {logs}"
            );
            assert!(!logs.contains(SECRET), "password leaked into logs: {logs}");
        });
    }

    /// PR #124 review: a sidecar written before passwords were validated can
    /// hold an entry that no longer parses. That entry must not take the
    /// valid peers down with it, at load or at the next write.
    #[tokio::test]
    async fn invalid_entry_does_not_drop_valid_peers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dynamic_peers.toml");
        std::fs::write(
            &path,
            "[[peers]]\naddress = \"10.0.0.1\"\nremote_as = 65001\n\n\
             [[peers]]\naddress = \"10.0.0.2\"\nremote_as = 65002\nmd5_password = \"\"\n",
        )
        .unwrap();
        let store = DynamicPeerStore::new(path.clone());

        let loaded = store.load();
        assert_eq!(loaded.len(), 1, "the valid peer must still load");
        assert_eq!(loaded[0].address, IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)));

        store.upsert(peer(3, 65003)).await;

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("10.0.0.1"),
            "valid peer lost on write:\n{text}"
        );
        assert!(
            text.contains("10.0.0.2"),
            "rejected entry must be kept for the operator:\n{text}"
        );
        assert!(
            text.contains("10.0.0.3"),
            "new peer must be written:\n{text}"
        );
        let addrs: Vec<IpAddr> = store.load().iter().map(|p| p.address).collect();
        assert_eq!(
            addrs,
            vec![
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, 3)),
            ]
        );
    }

    /// A sidecar that is not valid TOML at all cannot be split into entries,
    /// so writes must leave it untouched rather than replace it.
    #[tokio::test]
    async fn unparseable_sidecar_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dynamic_peers.toml");
        let original = "[[peers]]\naddress = \"10.0.0.1\"\nremote_as = 65001 garbage\n";
        std::fs::write(&path, original).unwrap();
        let store = DynamicPeerStore::new(path.clone());

        store.upsert(peer(3, 65003)).await;
        store.remove(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))).await;

        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[tokio::test]
    async fn load_returns_empty_when_file_absent() {
        let dir = tempfile::tempdir().unwrap();
        let store = DynamicPeerStore::new(dir.path().join("dynamic_peers.toml"));
        assert!(store.load().is_empty());
    }

    #[tokio::test]
    async fn upsert_persists_peer() {
        let dir = tempfile::tempdir().unwrap();
        let store = DynamicPeerStore::new(dir.path().join("dynamic_peers.toml"));

        store.upsert(peer(1, 65001)).await;

        let loaded = store.load();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].address, Ipv4Addr::new(10, 0, 0, 1));
        assert_eq!(loaded[0].remote_as, 65001);
    }

    #[tokio::test]
    async fn upsert_is_idempotent_by_address() {
        let dir = tempfile::tempdir().unwrap();
        let store = DynamicPeerStore::new(dir.path().join("dynamic_peers.toml"));

        store.upsert(peer(1, 65001)).await;
        store.upsert(peer(1, 65002)).await; // same address, different AS

        let loaded = store.load();
        assert_eq!(loaded.len(), 1, "upsert must replace, not append");
        assert_eq!(loaded[0].remote_as, 65002, "latest value must win");
    }

    #[tokio::test]
    async fn remove_deletes_peer() {
        let dir = tempfile::tempdir().unwrap();
        let store = DynamicPeerStore::new(dir.path().join("dynamic_peers.toml"));

        store.upsert(peer(1, 65001)).await;
        store.upsert(peer(2, 65002)).await;
        store.remove(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))).await;

        let loaded = store.load();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].address, Ipv4Addr::new(10, 0, 0, 2));
    }

    #[tokio::test]
    async fn remove_unknown_address_is_noop() {
        let dir = tempfile::tempdir().unwrap();
        let store = DynamicPeerStore::new(dir.path().join("dynamic_peers.toml"));

        store.upsert(peer(1, 65001)).await;
        store.remove(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 99))).await; // not in sidecar

        assert_eq!(store.load().len(), 1);
    }

    #[tokio::test]
    async fn sidecar_round_trips_all_fields() {
        let dir = tempfile::tempdir().unwrap();
        let store = DynamicPeerStore::new(dir.path().join("dynamic_peers.toml"));

        let full_peer = PeerConfig {
            address: "10.0.0.1".parse().unwrap(),
            port: 1179,
            remote_as: 65001,
            import_default: Some(ImportDefault::Accept),
            import_default_v6: Some(ImportDefault::Reject),
            export_default: Some(ExportDefault::Accept),
            md5_password: Some("s3cr3t".parse().unwrap()),
            is_rr_client: true,
            next_hop_self: false,
            hold_time: Some(60),
            shutdown_message: Some("planned maintenance".into()),
            connect_retry_time: Some(5),
            max_prefixes_v4: Some(500_000),
            max_prefixes_v6: Some(100_000),
            max_prefixes_restart: Some(300),
            role: Some(PeerRole::Provider),
            confederation_member: true,
            stale_route_time: StaleRouteTime::from(0),
            blackhole_authorized_prefixes: Some(
                crate::blackhole::BlackholeScope::new(["192.0.2.0/24", "2001:db8:100::/40"])
                    .unwrap(),
            ),
        };
        store.upsert(full_peer.clone()).await;

        let loaded = store.load();
        let got = &loaded[0];
        assert_eq!(got.port, 1179);
        assert!(matches!(got.import_default, Some(ImportDefault::Accept)));
        assert!(matches!(got.import_default_v6, Some(ImportDefault::Reject)));
        assert!(matches!(got.export_default, Some(ExportDefault::Accept)));
        assert_eq!(got.md5_password, Some("s3cr3t".parse().unwrap()));
        assert!(got.is_rr_client);
        assert_eq!(got.hold_time, Some(60));
        assert_eq!(got.shutdown_message.as_deref(), Some("planned maintenance"));
        assert_eq!(
            got.max_prefixes_v4,
            Some(500_000),
            "max_prefixes_v4 must round-trip"
        );
        assert_eq!(
            got.max_prefixes_v6,
            Some(100_000),
            "max_prefixes_v6 must round-trip"
        );
        assert_eq!(
            got.max_prefixes_restart,
            Some(300),
            "max_prefixes_restart must round-trip"
        );
        assert_eq!(got.role, Some(PeerRole::Provider), "role must round-trip");
        assert_eq!(
            got.stale_route_time,
            StaleRouteTime::from(0),
            "a disabled stale timer must round-trip, not come back enabled"
        );
        assert!(
            got.confederation_member,
            "confederation_member must round-trip"
        );
        assert_eq!(
            got.blackhole_authorized_prefixes, full_peer.blackhole_authorized_prefixes,
            "blackhole_authorized_prefixes must round-trip"
        );
    }

    #[tokio::test]
    async fn write_is_atomic_tmp_file_cleaned_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dynamic_peers.toml");
        let store = DynamicPeerStore::new(path.clone());

        store.upsert(peer(1, 65001)).await;

        // After a successful write, no .tmp file should remain.
        let tmp = path.with_extension("tmp");
        assert!(
            !tmp.exists(),
            ".tmp file must be cleaned up after atomic rename"
        );
        assert!(path.exists(), "sidecar file must exist after upsert");
    }

    // ── File permissions (the sidecar holds md5_password in clear text) ──

    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    fn peer_with_password(octet: u8) -> PeerConfig {
        PeerConfig {
            md5_password: Some(SECRET.parse().unwrap()),
            ..peer(octet, 65000 + u32::from(octet))
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn new_sidecar_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dynamic_peers.toml");
        let store = DynamicPeerStore::new(path.clone());

        store.upsert(peer_with_password(1)).await;

        assert_eq!(mode_of(&path), 0o600);
    }

    /// A `.tmp` left by an interrupted write keeps its mode when it is
    /// truncated and reused, and the rename would carry that mode over to the
    /// sidecar. Unlike the other tests here, this one does not depend on the
    /// umask of whoever runs it.
    #[cfg(unix)]
    #[tokio::test]
    async fn stale_tmp_with_looser_mode_does_not_loosen_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dynamic_peers.toml");
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, "left over").unwrap();
        set_mode(&tmp, 0o666);
        let store = DynamicPeerStore::new(path.clone());

        store.upsert(peer_with_password(1)).await;

        assert_eq!(mode_of(&path), 0o600);
        assert!(!tmp.exists());
        assert_eq!(store.load().len(), 1);
    }

    /// A symlink at the `.tmp` path must be replaced, not written through.
    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_at_tmp_path_is_not_written_through() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dynamic_peers.toml");
        let elsewhere = dir.path().join("elsewhere");
        std::fs::write(&elsewhere, "untouched").unwrap();
        std::os::unix::fs::symlink(&elsewhere, path.with_extension("tmp")).unwrap();
        let store = DynamicPeerStore::new(path.clone());

        store.upsert(peer_with_password(1)).await;

        assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "untouched");
        assert!(std::fs::symlink_metadata(&path).unwrap().is_file());
        assert_eq!(mode_of(&path), 0o600);
    }

    /// A rewrite replaces the file, so a mode the operator chose is not kept,
    /// whether it was looser or stricter than 0600.
    #[cfg(unix)]
    #[tokio::test]
    async fn rewrite_replaces_operator_mode_with_owner_only() {
        for chosen in [0o640, 0o644, 0o400] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("dynamic_peers.toml");
            let store = DynamicPeerStore::new(path.clone());
            store.upsert(peer_with_password(1)).await;

            set_mode(&path, chosen);
            store.upsert(peer_with_password(2)).await;
            assert_eq!(mode_of(&path), 0o600, "upsert over mode {chosen:o}");

            set_mode(&path, chosen);
            store.remove(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))).await;
            assert_eq!(mode_of(&path), 0o600, "remove over mode {chosen:o}");
        }
    }

    /// A sidecar written by an older version is typically 0644. Loading it at
    /// startup removes group and other access without waiting for the next
    /// AddPeer, and never adds any access.
    #[cfg(unix)]
    #[test]
    fn load_removes_group_and_other_access() {
        for (before, after) in [(0o644, 0o600), (0o660, 0o600), (0o444, 0o400)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("dynamic_peers.toml");
            let text = "[[peers]]\naddress = \"10.0.0.1\"\nremote_as = 65001\n";
            std::fs::write(&path, text).unwrap();
            set_mode(&path, before);

            let peers = DynamicPeerStore::new(path.clone()).load();

            assert_eq!(peers.len(), 1);
            assert_eq!(mode_of(&path), after, "loading a {before:o} sidecar");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
    }

    /// An unparseable sidecar can still hold passwords: its access is
    /// restricted too, and its content is left alone.
    #[cfg(unix)]
    #[test]
    fn load_restricts_unparseable_sidecar_without_rewriting_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dynamic_peers.toml");
        let text = format!("[[peers]]\nmd5_password = \"{SECRET}\" garbage\n");
        std::fs::write(&path, &text).unwrap();
        set_mode(&path, 0o644);

        assert!(DynamicPeerStore::new(path.clone()).load().is_empty());

        assert_eq!(mode_of(&path), 0o600);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    /// Only a regular file is restricted: if the sidecar path leads to
    /// something else (a directory here, `/dev/null` in practice), its mode
    /// is not the daemon's to change.
    #[cfg(unix)]
    #[test]
    fn load_does_not_change_mode_of_non_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a-directory");
        std::fs::create_dir(&target).unwrap();
        set_mode(&target, 0o755);
        let path = dir.path().join("dynamic_peers.toml");
        std::os::unix::fs::symlink(&target, &path).unwrap();

        assert!(DynamicPeerStore::new(path).load().is_empty());

        assert_eq!(mode_of(&target), 0o755);
    }

    /// The tightening at load is reported, so the operator knows the
    /// passwords were exposed.
    #[cfg(unix)]
    #[test]
    fn load_logs_the_mode_change_without_passwords() {
        in_own_process("load_logs_the_mode_change_without_passwords", || {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("dynamic_peers.toml");
            std::fs::write(
                &path,
                format!(
                    "[[peers]]\naddress = \"10.0.0.1\"\nremote_as = 65001\nmd5_password = \"{SECRET}\"\n"
                ),
            )
            .unwrap();
            set_mode(&path, 0o644);

            let (_, logs) = capture_logs(|| DynamicPeerStore::new(path.clone()).load());
            assert!(logs.contains("WARN"), "{logs}");
            assert!(logs.contains("0644"), "{logs}");
            assert!(logs.contains("0600"), "{logs}");
            assert!(!logs.contains(SECRET), "password leaked into logs: {logs}");

            let (_, logs) = capture_logs(|| DynamicPeerStore::new(path).load());
            assert!(logs.is_empty(), "nothing to report the second time: {logs}");
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tables(settings: &str) -> Result<FibTables, MissingNextHopTable> {
        let toml = format!("[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\n{settings}");
        let cfg: Config = toml::from_str(&toml).unwrap();
        cfg.daemon.fib_tables()
    }

    /// Issue #300. RFC 4271 §3.2 resolves next hops with the Routing Table;
    /// which kernel table BGP routes go into is local policy, so a table of
    /// their own says nothing about where to resolve.
    #[test]
    fn next_hop_table_defaults_only_where_the_install_table_settles_it() {
        let both = |install, next_hop| Ok(FibTables { install, next_hop });
        assert_eq!(tables(""), both(254, 254));
        assert_eq!(tables("fib_table = 254"), both(254, 254));
        assert_eq!(tables("fib_table = 0"), both(0, 0));
        for table in [1, 100, 253, 255, 4242] {
            assert_eq!(
                tables(&format!("fib_table = {table}")),
                Err(MissingNextHopTable { fib_table: table })
            );
        }
        assert_eq!(
            tables("fib_table = 100\nnext_hop_table = 254"),
            both(100, 254)
        );
        assert_eq!(
            tables("fib_table = 100\nnext_hop_table = 100"),
            both(100, 100)
        );
        assert_eq!(tables("fib_table = 100\nnext_hop_table = 0"), both(100, 0));
        // It can be set apart from a default install table too.
        assert_eq!(tables("next_hop_table = 10"), both(254, 10));
    }

    #[test]
    fn a_missing_next_hop_table_names_the_choices() {
        let message = tables("fib_table = 100").unwrap_err().to_string();
        for expected in [
            "fib_table = 100",
            "next_hop_table = 254",
            "next_hop_table = 100",
            "next_hop_table = 0",
        ] {
            assert!(message.contains(expected), "{message}");
        }
    }

    #[test]
    fn test_config_grpc_port_defaults_to_50051() {
        let toml = r#"
[daemon]
local_as = 65001
bgp_id = "10.0.0.1"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.daemon.grpc_port, 50051);
    }

    #[test]
    fn test_config_health_endpoint_is_off_and_loopback_by_default() {
        let toml = r#"
[daemon]
local_as = 65001
bgp_id = "10.0.0.1"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.daemon.health_port, None);
        assert!(cfg.daemon.health_address.is_loopback());
        assert!(!cfg.daemon.fib_required);

        let cfg: Config = toml::from_str(&format!(
            "{toml}health_port = 9180\nhealth_address = \"0.0.0.0\"\n"
        ))
        .unwrap();
        assert_eq!(cfg.daemon.health_port, Some(9180));
        assert!(cfg.daemon.health_address.is_unspecified());
    }

    #[test]
    fn test_config_grpc_port_explicit() {
        let toml = r#"
[daemon]
local_as = 65001
bgp_id = "10.0.0.1"
grpc_port = 9090
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.daemon.grpc_port, 9090);
    }

    #[test]
    fn test_config_defaults_hold_time_and_port() {
        let toml = r#"
[daemon]
local_as = 65001
bgp_id = "10.0.0.1"

[[peers]]
address = "10.0.0.2"
remote_as = 65002
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.daemon.hold_time, 90);
        assert_eq!(cfg.peers[0].port, 179);
    }

    #[test]
    fn test_config_explicit_hold_time_and_port() {
        let toml = r#"
[daemon]
local_as = 65001
bgp_id = "10.0.0.1"
hold_time = 180

[[peers]]
address = "10.0.0.2"
port = 1179
remote_as = 65002
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.daemon.hold_time, 180);
        assert_eq!(cfg.peers[0].port, 1179);
    }

    #[test]
    fn test_config_no_peers_defaults_to_empty() {
        let toml = r#"
[daemon]
local_as = 65001
bgp_id = "10.0.0.1"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert!(cfg.peers.is_empty());
    }

    #[test]
    fn test_config_import_default_omitted_is_none() {
        let toml = r#"
[daemon]
local_as = 65001
bgp_id = "10.0.0.1"

[[peers]]
address = "10.0.0.2"
remote_as = 65002
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert!(cfg.peers[0].import_default.is_none());
    }

    #[test]
    fn test_config_import_default_reject() {
        let toml = r#"
[daemon]
local_as = 65001
bgp_id = "10.0.0.1"

[[peers]]
address = "10.0.0.2"
remote_as = 65002
import_default = "reject"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert!(matches!(
            cfg.peers[0].import_default,
            Some(ImportDefault::Reject)
        ));
    }

    #[test]
    fn test_config_import_default_explicit_accept() {
        let toml = r#"
[daemon]
local_as = 65001
bgp_id = "10.0.0.1"

[[peers]]
address = "10.0.0.2"
remote_as = 65002
import_default = "accept"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert!(matches!(
            cfg.peers[0].import_default,
            Some(ImportDefault::Accept)
        ));
    }

    #[test]
    fn test_import_default_converts_to_default_action() {
        use pathvector_policy::DefaultAction;
        assert!(matches!(
            DefaultAction::from(ImportDefault::Accept),
            DefaultAction::Accept
        ));
        assert!(matches!(
            DefaultAction::from(ImportDefault::Reject),
            DefaultAction::Reject
        ));
    }

    #[test]
    fn test_export_default_omitted_is_none() {
        let toml = r#"
[daemon]
local_as = 65001
bgp_id = "10.0.0.1"

[[peers]]
address = "10.0.0.2"
remote_as = 65002
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert!(cfg.peers[0].export_default.is_none());
    }

    #[test]
    fn test_export_default_reject() {
        let toml = r#"
[daemon]
local_as = 65001
bgp_id = "10.0.0.1"

[[peers]]
address = "10.0.0.2"
remote_as = 65002
export_default = "reject"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert!(matches!(
            cfg.peers[0].export_default,
            Some(ExportDefault::Reject)
        ));
    }

    #[test]
    fn test_export_default_explicit_accept() {
        let toml = r#"
[daemon]
local_as = 65001
bgp_id = "10.0.0.1"

[[peers]]
address = "10.0.0.2"
remote_as = 65002
export_default = "accept"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert!(matches!(
            cfg.peers[0].export_default,
            Some(ExportDefault::Accept)
        ));
    }

    #[test]
    fn test_md5_password_omitted_is_none() {
        let toml = r#"
[daemon]
local_as = 65001
bgp_id = "10.0.0.1"

[[peers]]
address = "10.0.0.2"
remote_as = 65002
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert!(cfg.peers[0].md5_password.is_none());
    }

    #[test]
    fn test_md5_password_explicit() {
        let toml = r#"
[daemon]
local_as = 65001
bgp_id = "10.0.0.1"

[[peers]]
address = "10.0.0.2"
remote_as = 65002
md5_password = "s3cr3t"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.peers[0].md5_password, Some("s3cr3t".parse().unwrap()));
    }

    fn peer_with_md5(value: &str) -> String {
        format!(
            r#"
[daemon]
local_as = 65001
bgp_id = "10.0.0.1"

[[peers]]
address = "10.0.0.2"
remote_as = 65002
md5_password = "{value}"
"#
        )
    }

    /// Linux `tcp_v4_parse_md5_keys` reads a zero key length as "delete the
    /// key" (`tcp_md5_do_del`), so `md5_password = ""` would silently mean
    /// "no authentication". It must be a config error instead.
    #[test]
    fn test_md5_password_empty_is_rejected() {
        let err = toml::from_str::<Config>(&peer_with_md5(""))
            .err()
            .expect("must fail");
        assert!(err.to_string().contains("must not be empty"), "{err}");
    }

    /// `TCP_MD5SIG_MAXKEYLEN` is 80 (`include/uapi/linux/tcp.h`); the kernel
    /// returns `EINVAL` for longer keys, so reject them when parsing.
    #[test]
    fn test_md5_password_over_80_bytes_is_rejected() {
        let err = toml::from_str::<Config>(&peer_with_md5(&"x".repeat(81)))
            .err()
            .expect("must fail");
        assert!(err.to_string().contains("too long"), "{err}");
        let ok: Config = toml::from_str(&peer_with_md5(&"x".repeat(80))).unwrap();
        assert!(ok.peers[0].md5_password.is_some());
    }

    /// PR #124 review: startup config errors must not print the password.
    /// `toml::de::Error`'s `Display` quotes the source line;
    /// `describe_toml_error` (used by `main`) must not, whether the problem
    /// is a syntax error next to the password, an over-length password, or
    /// a password written as a bare (non-string) value.
    #[test]
    fn test_config_errors_do_not_reveal_md5_password() {
        let syntax =
            peer_with_md5("hunter2-secret").replace("hunter2-secret\"", "hunter2-secret\" x");
        let long = peer_with_md5(&format!("hunter2-secret{}", "x".repeat(80)));
        let bare = peer_with_md5("x").replace("\"x\"", "73556120071");
        for (text, secret) in [
            (syntax, "hunter2-secret"),
            (long, "hunter2-secret"),
            (bare, "73556120071"),
        ] {
            let err = toml::from_str::<Config>(&text).err().expect("must fail");
            let shown = describe_toml_error(&err, Some(&text));
            assert!(!shown.contains(secret), "password leaked: {shown}");
            assert!(shown.contains("(line "), "location expected: {shown}");
        }
    }

    #[test]
    fn test_md5_password_debug_is_redacted() {
        let p: Md5Password = "hunter2".parse().unwrap();
        assert_eq!(format!("{p:?}"), "Md5Password(<redacted>)");
    }

    /// Fail closed by default: without an explicit setting, a key the host
    /// cannot enforce stops the session.
    #[test]
    fn test_tcp_md5_enforcement_defaults_to_required() {
        let cfg: Config = toml::from_str(&peer_with_md5("k")).unwrap();
        assert_eq!(
            cfg.daemon.tcp_md5_enforcement,
            TcpMd5EnforcementConfig::Required
        );
        assert_eq!(
            Md5Enforcement::from(cfg.daemon.tcp_md5_enforcement),
            Md5Enforcement::Required
        );
    }

    #[test]
    fn test_tcp_md5_enforcement_values() {
        let parse = |v: &str| {
            toml::from_str::<Config>(&format!(
                "[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\ntcp_md5_enforcement = \"{v}\"\n"
            ))
            .map(|c| c.daemon.tcp_md5_enforcement)
        };
        assert_eq!(
            parse("required").unwrap(),
            TcpMd5EnforcementConfig::Required
        );
        assert_eq!(
            parse("best-effort").unwrap(),
            TcpMd5EnforcementConfig::BestEffort
        );
        assert!(parse("off").is_err(), "unknown values must not parse");
    }

    #[test]
    fn test_config_import_default_v6_omitted_is_none() {
        let toml = r#"
[daemon]
local_as = 65001
bgp_id = "10.0.0.1"

[[peers]]
address = "10.0.0.2"
remote_as = 65002
import_default = "accept"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert!(cfg.peers[0].import_default_v6.is_none());
    }

    #[test]
    fn test_config_import_default_v6_accept() {
        let toml = r#"
[daemon]
local_as = 65001
bgp_id = "10.0.0.1"

[[peers]]
address = "10.0.0.2"
remote_as = 65002
import_default    = "reject"
import_default_v6 = "accept"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert!(matches!(
            cfg.peers[0].import_default_v6,
            Some(ImportDefault::Accept)
        ));
    }

    #[test]
    fn test_config_import_default_v6_reject() {
        let toml = r#"
[daemon]
local_as = 65001
bgp_id = "10.0.0.1"

[[peers]]
address = "10.0.0.2"
remote_as = 65002
import_default    = "accept"
import_default_v6 = "reject"
"#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert!(matches!(
            cfg.peers[0].import_default_v6,
            Some(ImportDefault::Reject)
        ));
    }

    #[test]
    fn test_export_default_converts_to_default_action() {
        use pathvector_policy::DefaultAction;
        assert!(matches!(
            DefaultAction::from(ExportDefault::Accept),
            DefaultAction::Accept
        ));
        assert!(matches!(
            DefaultAction::from(ExportDefault::Reject),
            DefaultAction::Reject
        ));
    }

    // ── blackhole_authorized_prefixes (RFC 7999 §3.3) ────────────────────────

    fn peer_with_blackhole(line: &str) -> String {
        format!(
            r#"
[daemon]
local_as = 65002
bgp_id   = "10.0.0.2"

[[peers]]
address   = "10.0.0.1"
remote_as = 65001
{line}
"#
        )
    }

    /// RFC 7999 §4: no directive, no discard. Omitting the setting is the
    /// denied default.
    #[test]
    fn blackhole_agreement_defaults_to_denied() {
        let cfg: Config = toml::from_str(&peer_with_blackhole("")).unwrap();
        assert!(cfg.peers[0].blackhole_authorized_prefixes.is_none());
    }

    #[test]
    fn blackhole_authorized_prefixes_parse_both_families() {
        let cfg: Config = toml::from_str(&peer_with_blackhole(
            r#"blackhole_authorized_prefixes = ["192.0.2.0/24", "2001:db8:100::/40"]"#,
        ))
        .unwrap();
        let scope = cfg.peers[0].blackhole_authorized_prefixes.as_ref().unwrap();
        assert!(
            scope.covers(
                &"192.0.2.9/32"
                    .parse::<pathvector_types::Nlri<std::net::Ipv4Addr>>()
                    .unwrap()
            )
        );
        assert!(
            scope.covers(
                &"2001:db8:100::1/128"
                    .parse::<pathvector_types::Nlri<std::net::Ipv6Addr>>()
                    .unwrap()
            )
        );
    }

    /// Invalid agreements are config errors, never silently-empty scopes: an
    /// empty list, a host-bits prefix, and non-prefix text.
    #[test]
    fn invalid_blackhole_scopes_are_config_errors() {
        for bad in [
            "blackhole_authorized_prefixes = []",
            r#"blackhole_authorized_prefixes = ["192.0.2.5/24"]"#,
            r#"blackhole_authorized_prefixes = ["not-a-prefix"]"#,
            r#"blackhole_authorized_prefixes = "192.0.2.0/24""#,
        ] {
            assert!(
                toml::from_str::<Config>(&peer_with_blackhole(bad)).is_err(),
                "{bad} must be rejected"
            );
        }
    }
}

/// RFC 7607 §2: "A router MUST NOT initiate a connection claiming to be AS 0",
/// and AS 0 as a peer AS is Bad Peer AS — so AS 0 in a configuration could
/// never produce a session. It is refused when the file is read (issue #111).
#[cfg(test)]
mod as_zero_tests {
    use super::*;

    fn parse(daemon: &str, peer: &str) -> Result<(), String> {
        let text = format!(
            "[daemon]\nbgp_id = \"10.0.0.1\"\n{daemon}\n\n[[peers]]\naddress = \"10.0.0.2\"\n{peer}\n"
        );
        toml::from_str::<Config>(&text)
            .map(|_| ())
            .map_err(|e| describe_toml_error(&e, Some(&text)))
    }

    #[test]
    fn as_zero_is_refused_in_every_identity_field() {
        for (daemon, peer) in [
            ("local_as = 0", "remote_as = 65002"),
            (
                "local_as = 65001\nconfederation_id = 0",
                "remote_as = 65002",
            ),
            ("local_as = 65001", "remote_as = 0"),
        ] {
            let err = parse(daemon, peer).expect_err(daemon);
            assert!(err.contains("AS 0"), "{err}");
        }
    }

    #[test]
    fn non_zero_identities_parse() {
        parse(
            "local_as = 4294967295\nconfederation_id = 1",
            "remote_as = 131072",
        )
        .unwrap();
    }

    /// A persisted dynamic peer with AS 0 is not loaded, and the others are.
    #[test]
    fn sidecar_entry_with_as_zero_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dynamic_peers.toml");
        std::fs::write(
            &path,
            "[[peers]]\naddress = \"10.0.0.2\"\nremote_as = 0\n\n\
             [[peers]]\naddress = \"10.0.0.3\"\nremote_as = 65003\n",
        )
        .unwrap();
        let loaded = DynamicPeerStore::new(path).load();
        let addresses: Vec<_> = loaded.iter().map(|p| p.address.to_string()).collect();
        assert_eq!(addresses, ["10.0.0.3"]);
    }

    /// RFC 8538 §4.1: the stale timer is configurable, and disabling it "MUST
    /// NOT" be the default; the suggested value is 180 seconds.
    #[test]
    fn stale_route_time_is_bounded_unless_explicitly_disabled() {
        let time = |line: &str| {
            let toml = format!(
                "[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\n\n\
                 [[peers]]\naddress = \"10.0.0.2\"\nremote_as = 65002\n{line}\n"
            );
            toml::from_str::<Config>(&toml).map(|c| c.peers[0].stale_route_time.limit())
        };
        let secs = |n| Some(Duration::from_secs(n));
        assert_eq!(time("").unwrap(), secs(180));
        assert_eq!(time("stale_route_time = 0").unwrap(), None);
        assert_eq!(time("stale_route_time = 1").unwrap(), secs(1));
        assert_eq!(time("stale_route_time = 65535").unwrap(), secs(65535));
        assert!(time("stale_route_time = 65536").is_err());
        assert!(time("stale_route_time = -1").is_err());
    }
}
