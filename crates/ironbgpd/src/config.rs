use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    num::{NonZeroU16, NonZeroU32, NonZeroUsize},
    path::PathBuf,
    time::Duration,
};

use ironbgp_policy::DefaultAction;
pub use ironbgp_rib::next_hop::OriginatedNextHop;
use ironbgp_session::transport::tcp_md5::Md5Enforcement;
use ironbgp_session::transport::{DEFAULT_CONNECT_RETRY_TIME, IdleHoldPolicy};
use serde::{Deserialize, Serialize};

use crate::management::access::ClientIdentity;
use crate::shutdown::{ShutdownDeadline, ShutdownMessage, ShutdownMode};

/// Top-level daemon configuration.
///
/// ```toml
/// [daemon]
/// local_as     = 65002
/// bgp_id       = "127.0.0.2"  # any non-zero value (RFC 6286); never a next hop
/// hold_time    = 90          # optional, default 90 s
/// grpc_port    = 50051       # optional, default 50051; see [daemon.management]
/// bgp_port     = 179         # optional, default 179 (use 1179+ without CAP_NET_BIND_SERVICE)
/// metrics_port = 9179        # optional; omit to disable Prometheus scrape endpoint
/// metrics_address = "127.0.0.1"  # optional; where it listens (default loopback)
/// health_port  = 9180        # optional; omit to disable /livez and /readyz
/// fib_required = false       # optional; true if forwarding depends on kernel routes
///
/// [[peers]]
/// address   = "127.0.0.1"
/// port      = 179         # optional, default 179
/// remote_as = 65001
/// ```
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub daemon: DaemonConfig,
    #[serde(default)]
    pub peers: Vec<PeerConfig>,
    /// The BMP stations this daemon reports to, one `[[bmp_station]]` each.
    #[serde(default, rename = "bmp_station")]
    pub bmp_stations: Vec<BmpStationConfig>,
    /// Path to the dynamic-peer sidecar file.  Not present in TOML — set by
    /// the caller (e.g. `main`) after parsing so the daemon can persist peers
    /// added via `add_peer` across restarts.
    #[serde(skip)]
    pub sidecar_path: Option<PathBuf>,
    /// What the sidecar added. Set by `persistence::restore`.
    #[serde(skip)]
    pub(crate) restored: crate::persistence::Restored,
    /// Where a planned restart is recorded (`planned_restart.rs`). Not
    /// present in TOML: `preflight` sets it beside the configuration file.
    #[serde(skip)]
    pub(crate) planned_restart_record: Option<PathBuf>,
    /// How the previous process stopped. Set at startup, before any session,
    /// from `planned_restart_record`.
    #[serde(skip)]
    pub(crate) previous_stop: crate::planned_restart::PreviousStop,
    /// Where the restart marker is kept (#531). Not present in TOML:
    /// `preflight` sets it from `[daemon] restart_marker`.
    #[serde(skip)]
    pub(crate) restart_marker: Option<PathBuf>,
    /// Whether a previous BGP instance of this speaker ran, as the restart
    /// marker said at startup, before any session.
    #[serde(skip)]
    pub(crate) restart_detection: crate::restart_marker::Detection,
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

// Each bool is a separate TOML key an operator sets; they are not a state
// machine in disguise.
#[allow(clippy::struct_excessive_bools)]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DaemonConfig {
    /// This speaker's AS number. AS 0 and AS_TRANS are refused by
    /// [`Config::validate`] (RFC 7607 §2, RFC 6793 §3), not when the file is
    /// read, so that they are reported with every other problem.
    pub local_as: u32,
    /// This speaker's BGP Identifier. 0.0.0.0 is refused by
    /// [`Config::validate`] (RFC 6286 §2.1), not when the file is read.
    ///
    /// It identifies the speaker and is never sent as a next hop: RFC 6286
    /// §2.1 lets it be any non-zero value, a loopback one included, and a
    /// `NEXT_HOP` must be "a valid IP host address" (RFC 4271 §6.3). An IPv4
    /// route that needs our address is sent only over a session with an IPv4
    /// local address (ADR-076, #686).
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
    /// When set, ironbgpd binds an HTTP listener on `metrics_address:<metrics_port>`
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
    /// Address the `/metrics` endpoint binds. Defaults to `127.0.0.1`: the
    /// endpoint has no authentication or TLS and its series name every peer,
    /// so widen this only for a scraper that cannot use loopback, and
    /// firewall the port. It has no effect without `metrics_port`.
    #[serde(default = "default_metrics_address")]
    pub metrics_address: IpAddr,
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
    /// TCP port on which ironbgpd listens for inbound BGP connections.
    ///
    /// Peers that also dial out will trigger RFC 4271 §6.8 collision detection.
    /// Defaults to `179`.  Set to a non-privileged port (e.g. `1179`) for
    /// development or testing without `CAP_NET_BIND_SERVICE`.
    #[serde(default = "default_bgp_listen_port")]
    pub bgp_port: u16,
    /// This daemon's IPv6 next hop for a session that has no IPv6 address of
    /// its own to use: one over IPv4, or one whose local address is
    /// link-local (ADR-076).
    ///
    /// Where the daemon sends its own address as an IPv6 next hop (toward an
    /// eBGP peer, under `next_hop_self`, and for a route originated with
    /// `next_hop` `""` or `::`), a session over IPv6 is sent its own local
    /// address (RFC 4271 §5.1.3, RFC 4760 §3) and any other session this one.
    /// While it is absent, a session over IPv4 that negotiates IPv6 unicast is
    /// sent none of those routes; the daemon logs a WARN when such a session
    /// comes up and sets `ironbgpd_bgp_ipv6_next_hop_missing{peer}`. Set
    /// it to send IPv6 routes over IPv4 sessions.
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
    #[serde(default)]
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
    /// fib_journal = "/var/lib/ironbgpd/fib-journal"
    /// ```
    #[serde(default)]
    pub fib_journal: Option<PathBuf>,
    /// Whether learned routes are installed into the kernel (Linux only);
    /// originated ones never are. `false` runs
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
    /// When non-zero, ironbgpd advertises the GracefulRestart capability with
    /// this restart time and the IPv4/IPv6 unicast families. The peer retains
    /// our routes for up to this many seconds after an unclean session loss,
    /// giving ironbgpd time to reconnect and re-announce.
    ///
    /// Each family's Forwarding State bit (`forwarding_preserved`) is clear
    /// until this process has had an Established session with the peer, because
    /// startup removes the kernel routes of a previous run (RFC 4724 §4.1), and
    /// set afterwards. So a lost session does not flap our routes at the peer,
    /// but a restart of ironbgpd does: the peer removes them when the new
    /// session establishes and learns them again. After a planned restart,
    /// `forwarding_state_after_restart` sets it on the first OPEN too, and
    /// after any restart, so does `forwarding_state_after_crash` (when
    /// `CompleteReplay` came before any session).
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
    /// restart_marker        = "/var/lib/ironbgpd/restart-marker"  # required above 0
    /// ```
    #[serde(default)]
    pub graceful_restart_time: u16,
    /// Force the Restart State (R) bit on the first OPEN to each peer, on
    /// every start. Off (`false`) by default, and normally left off.
    ///
    /// RFC 4724 §4.1: "To re-establish the session with its peer, the
    /// Restarting Speaker MUST set the "Restart State" bit"; §4.2: it "MUST
    /// NOT be set unless the Receiving Speaker has restarted". The daemon
    /// tells a restart from a first start by itself, from its restart marker
    /// (see `restart_marker`): it sets R after any restart, planned or not,
    /// and clears it on a first start (#531). This setting overrides that:
    /// with it on, a first start sets R too, which §4.2 forbids. Use it only
    /// where the marker cannot be kept (state that does not survive a
    /// restart) and every start is known to be a restart.
    ///
    /// R is set on the first OPEN to each peer, until this process has had an
    /// Established session with that peer, however long that takes; after it,
    /// R is clear (RFC 4724 §4.2). It does not affect the Forwarding State
    /// bit.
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
    /// restart_marker        = "/var/lib/ironbgpd/restart-marker"
    /// restarting            = true   # only where the restart marker cannot be kept
    /// ```
    #[serde(default)]
    pub restarting: bool,
    /// Where the restart marker is kept (#531). **Required whenever
    /// `graceful_restart_time > 0`**: validation (and `ironbgpd check`)
    /// refuses such a configuration without it. There is no default. With
    /// `graceful_restart_time = 0` the capability never carries the R bit,
    /// and the setting is optional. `ironbgpd check` warns if the directory
    /// is missing or not writable. It must be a file of its own: a path that
    /// is also the configuration file, the sidecar, the FIB journal, the
    /// planned-restart record, or one of their temporary files (compared
    /// resolved, through symlinked directories) is refused.
    ///
    /// The marker says that a BGP instance of this speaker has run before:
    /// the first start creates it (written, then the file and its directory
    /// flushed) before any session can start, and nothing removes it. Every
    /// later start finds it and sets the Restart State (R) bit on the first
    /// OPEN to each peer (RFC 4724 §4.1), after a clean stop or a crash
    /// alike. Removing it makes the next start a first start, with R clear.
    ///
    /// It must be on storage that survives a restart and a reboot, in a
    /// directory the daemon's user can write; not under `/run` or another
    /// `tmpfs`; a state directory the daemon owns, such as
    /// `/var/lib/ironbgpd`. If
    /// the marker cannot be read, created or flushed, startup warns,
    /// `/readyz` reports `restart_detection_unavailable` as degraded,
    /// `ironbgpd_gr_restart_detection{state="unavailable"}` is 1, and R is
    /// clear: a fallback, not a claim that the start is a first start.
    ///
    /// ```toml
    /// [daemon]
    /// restart_marker = "/var/lib/ironbgpd/restart-marker"
    /// ```
    #[serde(default)]
    pub restart_marker: Option<PathBuf>,
    /// RFC 4724 §4.1 Selection_Deferral_Timer: how long (in seconds) after
    /// this daemon starts to defer route selection, giving peers time to
    /// re-send their full routing tables before we select, forward or
    /// advertise anything based on a possibly-incomplete view.
    ///
    /// RFC 4724 §4.1: the Restarting Speaker "MUST defer route selection for
    /// an address family until it either (a) receives the End-of-RIB marker
    /// from all its peers [...] or (b) the Selection_Deferral_Timer [...] has
    /// expired." While a family is deferred (ADR-089), what peers send goes
    /// into their Adj-RIBs-In only: it is not selected into the Loc-RIB,
    /// programmed into the FIB or advertised. Locally originated routes enter
    /// the Loc-RIB but are neither programmed nor advertised. At release the
    /// family is selected in bounded steps, the FIB follows each step, and
    /// then every peer is sent the table and End-of-RIB. (Before #546 only
    /// advertisement was deferred, after BIRD; ADR-089 retires that.)
    ///
    /// Each address family (IPv4 unicast, IPv6 unicast) releases
    /// independently as soon as either (a) every currently- or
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
    /// Set to `0` (the default) to disable — selection, forwarding and
    /// advertisement are never deferred.
    ///
    /// ```toml
    /// [daemon]
    /// local_as                = 65001
    /// bgp_id                  = "10.0.0.1"
    /// selection_deferral_time = 120
    /// ```
    #[serde(default)]
    pub selection_deferral_time: u16,
    /// Hold every BGP session at startup until a controller says it has
    /// replayed the routes it originates (the `CompleteReplay` RPC), or this
    /// many seconds pass. While holding, no session is dialled or accepted.
    ///
    /// Set to `0` (the default) to start sessions at once.
    ///
    /// This does not preserve forwarding state, and does not change the
    /// Graceful Restart capability. For peers to still hold the previous
    /// routes when the sessions open, the time the daemon was down plus this
    /// timeout must be well under `graceful_restart_time` (RFC 4724 §4.2).
    /// See `PERSISTENCE.md`.
    ///
    /// ```toml
    /// [daemon]
    /// local_as              = 65001
    /// bgp_id                = "10.0.0.1"
    /// graceful_restart_time = 300
    /// restart_marker        = "/var/lib/ironbgpd/restart-marker"
    /// replay_timeout        = 60
    /// ```
    #[serde(default)]
    pub replay_timeout: u16,
    /// Set the Forwarding State (F) bit for IPv4 and IPv6 unicast in the
    /// first OPEN to each peer after a **planned** restart, so that a peer
    /// that kept our routes across the restart keeps them until our
    /// End-of-RIB instead of removing them when the session returns (RFC 4724
    /// §4.2). Off by default. See ADR-027 and `PERSISTENCE.md`.
    ///
    /// A planned restart is one whose previous process stopped on SIGTERM or
    /// SIGINT with `shutdown_mode = "retain"` while this was on: that stop
    /// leaves a record at `planned_restart_record` (by default beside the
    /// configuration file), and the next start removes it. After a
    /// crash, a kill or any other stop there is no record and F stays clear,
    /// as without this setting (RFC 4724 §4.1: "set the Forwarding State bit
    /// to 1 after a planned restart, and to 0 in all other cases").
    ///
    /// F says the forwarding of our routes was preserved across the restart.
    /// That is true only when it does not depend on this host, so the setting
    /// is refused unless all of these hold:
    ///
    /// - `graceful_restart_time > 0` (otherwise no family is listed);
    /// - `replay_timeout > 0`, so that End-of-RIB follows the controller's
    ///   replay, and the peer's sweep at End-of-RIB removes exactly what was
    ///   not replayed;
    /// - `fib_install = false`, since startup removes the routes a previous
    ///   run installed;
    /// - `shutdown_mode = "retain"`.
    ///
    /// The operator must also check that the next hops of the advertised
    /// routes forward without this host. A route withdrawn while the daemon
    /// was down stays at the peer, stale, until our End-of-RIB.
    ///
    /// ```toml
    /// [daemon]
    /// local_as                       = 65001
    /// bgp_id                         = "10.0.0.1"
    /// fib_install                    = false
    /// graceful_restart_time          = 300
    /// restart_marker                 = "/var/lib/ironbgpd/restart-marker"
    /// replay_timeout                 = 60
    /// shutdown_mode                  = "retain"
    /// forwarding_state_after_restart = true
    /// ```
    #[serde(default)]
    pub forwarding_state_after_restart: bool,
    /// Where a planned restart is recorded for `forwarding_state_after_restart`
    /// (ADR-027). Unset, it is the configuration file's path with
    /// `.planned-restart` appended. Its directory must be writable by the
    /// daemon's user: the stop writes the file and the next start removes it.
    /// Where the configuration directory is not writable (often `/etc`), set
    /// this to a path in a state directory the daemon owns. Startup warns,
    /// and `/readyz` reports `planned_restart_record_unwritable`, if the
    /// directory cannot be written while the setting is on; every restart
    /// then clears the Forwarding State bit, as with the setting off.
    ///
    /// ```toml
    /// [daemon]
    /// local_as                       = 65001
    /// bgp_id                         = "10.0.0.1"
    /// forwarding_state_after_restart = true
    /// planned_restart_record         = "/var/lib/ironbgpd/planned-restart"
    /// ```
    #[serde(default)]
    pub planned_restart_record: Option<PathBuf>,
    /// Set the Forwarding State (F) bit for IPv4 and IPv6 unicast in the
    /// first OPEN to each peer after **any** restart, a crash included. Off
    /// (`false`) by default. `"replay"` sets it by configuration (RFC 4724
    /// §4.1, "Unless allowed via configuration"; ADR-073's amendment, option
    /// 2), provided the controller's `CompleteReplay` released the replay hold
    /// before any session started. If the replay timeout starts the sessions
    /// instead, their first OPENs have F = 0, for the rest of the process's
    /// life. Nothing is written to disk.
    ///
    /// A Graceful Restart peer then keeps the routes it retained from the
    /// previous process until our End-of-RIB, which waits for the
    /// controller's `CompleteReplay` (ADR-062), instead of removing them as
    /// soon as the session returns (RFC 4724 §4.2). For a blocking service a
    /// crash then lifts no block. The cost: a route
    /// the controller withdrew while the daemon was down stays at the peer
    /// until that End-of-RIB, or until the peer's stale timer (RFC 8538
    /// §4.1) if `CompleteReplay` never comes.
    ///
    /// The claim rests on two things a peer relies on: the
    /// whole replayed set goes before End-of-RIB, and End-of-RIB never goes
    /// without `CompleteReplay` (ADR-062), so the peer's End-of-RIB sweep
    /// removes exactly what the controller did not replay; and the peer's
    /// stale timer bounds the rest. RFC 8538 §4.1 lets a router disable that
    /// timer, so the setting is safe only where the receiving router's stale
    /// timer is enabled and finite: verify it for each deployment.
    ///
    /// `"store"` and `true`, which relied on the originated-route store an
    /// earlier version kept, are refused, as is that version's
    /// `originated_route_store` (#569).
    ///
    /// Refused unless `graceful_restart_time > 0`, `replay_timeout > 0` and
    /// below the advertised Restart Time, `fib_install = false` and
    /// `shutdown_mode = "retain"`, as for `forwarding_state_after_restart`.
    /// The operator must also check that the next hops of the advertised
    /// routes forward without this host.
    ///
    /// ```toml
    /// [daemon]
    /// local_as                    = 65001
    /// bgp_id                      = "10.0.0.1"
    /// fib_install                 = false
    /// graceful_restart_time       = 300
    /// restart_marker              = "/var/lib/ironbgpd/restart-marker"
    /// replay_timeout              = 60
    /// shutdown_mode               = "retain"
    /// forwarding_state_after_crash = "replay"
    /// ```
    #[serde(default)]
    pub forwarding_state_after_crash: CrashForwarding,
    /// The most IPv4 routes the management API may have originated at once
    /// (ADR-093). An `OriginateRoute` or `OriginateRoutes` call that would
    /// take the count past it is refused whole with `RESOURCE_EXHAUSTED`:
    /// nothing is applied and every route already originated stays.
    /// Originating a prefix that is already originated adds nothing to the
    /// count, and a withdrawal is always accepted. Unset (the default), there
    /// is no limit, and `ironbgpd check` warns. Must be at least 1.
    ///
    /// Set it below the maximum-prefix limit of every router that receives
    /// the routes, and within this host's memory: both of those remove every
    /// originated route at once when they are reached.
    ///
    /// The file is read at start only. Before lowering the limit, check that
    /// it still covers the controller's whole table: after the restart a
    /// replay is refused past it like any other change.
    ///
    /// ```toml
    /// [daemon]
    /// local_as                 = 65001
    /// bgp_id                   = "10.0.0.1"
    /// max_originated_routes_v4 = 1000000
    /// max_originated_routes_v6 = 200000
    /// ```
    #[serde(default)]
    pub max_originated_routes_v4: Option<NonZeroUsize>,
    /// The most IPv6 routes the management API may have originated at once;
    /// see `max_originated_routes_v4`. The two families are counted apart.
    #[serde(default)]
    pub max_originated_routes_v6: Option<NonZeroUsize>,
    /// `/readyz` reports `originated_routes_near_limit` (degraded, still
    /// ready) while a family has originated at least this percentage of its
    /// limit: 1 to 100, default 90. No effect without a limit.
    #[serde(default = "default_originated_routes_warn_percent")]
    pub originated_routes_warn_percent: u8,
    /// `/readyz` reports `peer_down` (degraded, still ready) for a configured
    /// peer that has had no session for this many seconds: at least 1, default
    /// 60. Sessions held at startup (`replay_timeout`) do not count until they
    /// are released.
    #[serde(default = "default_peer_down_after")]
    pub peer_down_after: NonZeroU16,
    /// RPKI Route Origin Validation via the RTR protocol (RFC 8210 / RFC 6810).
    ///
    /// When present, ironbgpd connects to an external RPKI validator
    /// (Routinator, rpki-client, OctoRPKI, Cloudflare gortr, etc.) and
    /// maintains a live ROA validity cache. Connection failures are logged
    /// and retried in the background — they never prevent the daemon from
    /// starting or processing BGP sessions. Omit this table to disable RPKI
    /// support (the default).
    ///
    /// What the daemon does with a route's validation state is the
    /// operator's choice, and `reject_invalid` must state it (RFC 8481 §5).
    /// `reject_invalid_on_export` adds validation on the way out (RFC 8893).
    ///
    /// ```toml
    /// [daemon.rpki]
    /// host = "127.0.0.1"
    /// port = 3323
    /// reject_invalid = false
    /// reject_invalid_on_export = true
    /// ```
    #[serde(default)]
    pub rpki: Option<RpkiConfig>,
    /// What to do when a peer has `md5_password` but this host cannot
    /// enforce TCP MD5 (kernel built without `CONFIG_TCP_MD5SIG`, or a
    /// non-Linux build).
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
    /// How long, in seconds, a stop requested by SIGINT or SIGTERM may take,
    /// from the signal to the exit: 1 to 300, default 5.
    ///
    /// The whole sequence is bounded by it. Sessions are closed within the
    /// first half; the rest is for removing kernel routes
    /// (`shutdown_mode = "withdraw"`), which takes time in proportion to how
    /// many there are. Routes not removed in time stay named in `fib_journal`
    /// and are removed at the next start. Keep it below the time a service
    /// manager or container runtime allows before it kills the process.
    ///
    /// ```toml
    /// [daemon]
    /// local_as          = 65001
    /// bgp_id            = "10.0.0.1"
    /// shutdown_deadline = 20
    /// ```
    #[serde(default)]
    pub shutdown_deadline: ShutdownDeadline,
    /// What a requested stop does to the routes the daemon installed in the
    /// kernel, and what peers are told:
    ///
    /// - `"withdraw"` (default): every installed route is removed, and peers
    ///   are told to drop ours too.
    /// - `"retain"`: for a planned restart. The routes stay, so traffic keeps
    ///   being forwarded while the daemon is down, and a peer that negotiated
    ///   Graceful Restart keeps ours, with or without RFC 8538. The next start
    ///   removes what is left.
    ///
    /// What each established peer is sent depends on the mode and on what its
    /// last session negotiated (ADR-026, `shutdown::policy`):
    ///
    /// - `withdraw`: a Cease NOTIFICATION, "Administrative Shutdown" (RFC 4486
    ///   §4), inside a Hard Reset (RFC 8538 §3.1) where both sides set the
    ///   "N" bit, so the peer drops our routes.
    /// - `retain`: the same Cease, not as a Hard Reset, where "N" was
    ///   exchanged (the peer keeps our routes, RFC 8538 §4); **no
    ///   NOTIFICATION**, only the TCP connection closed, to a Graceful Restart
    ///   peer without "N", because a NOTIFICATION would make it drop them
    ///   (RFC 4724 §4); and the Cease to a peer without Graceful Restart.
    ///
    /// The handbook's "Graceful Restart and End-of-RIB" page has the full
    /// table.
    ///
    /// ```toml
    /// [daemon]
    /// local_as      = 65001
    /// bgp_id        = "10.0.0.1"
    /// shutdown_mode = "retain"
    /// ```
    #[serde(default)]
    pub shutdown_mode: ShutdownMode,
    /// The reason sent to every peer that has no `shutdown_message` of its own
    /// (RFC 9003): at most 128 bytes, with no control characters. Omit it to
    /// send none.
    ///
    /// ```toml
    /// [daemon]
    /// local_as         = 65001
    /// bgp_id           = "10.0.0.1"
    /// shutdown_message = "software upgrade; back in 10 minutes"
    /// ```
    #[serde(default)]
    pub shutdown_message: Option<ShutdownMessage>,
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
    /// The most connections served at once; one more is closed, and those
    /// that are open stay. Each costs a file descriptor. Default 64, at least
    /// 1 (ADR-096).
    #[serde(default = "default_management_connections")]
    pub max_connections: NonZeroU16,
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
            max_connections: default_management_connections(),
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

/// A controller, its replacement during a hand-over, monitoring and a few
/// operators, each with several connections.
fn default_management_connections() -> NonZeroU16 {
    const { NonZeroU16::new(64).unwrap() }
}

fn default_management_address() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

/// One `[[bmp_station]]`: a monitoring station the daemon connects to and
/// sends BMP (RFC 7854). Read at startup only.
///
/// ```toml
/// [[bmp_station]]
/// address = "192.0.2.10"
/// port    = 1790
/// ```
///
/// BMP has neither authentication nor encryption: whoever can read the
/// connection sees what the station is sent, and the station is whoever answers
/// at the address (RFC 7854 §11). Keep it on a trusted network.
#[derive(Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BmpStationConfig {
    pub address: IpAddr,
    /// The station's TCP port. There is no default: no port is assigned to
    /// BMP, and collectors differ.
    pub port: u16,
    /// What the station is told is this router's name (the sysName of RFC 7854
    /// §4.4). The host's name if unset.
    #[serde(default)]
    pub system_name: Option<String>,
    /// The tables it is sent. None if unset: only the sessions, which every
    /// station is told of.
    #[serde(default)]
    pub views: Vec<BmpView>,
}

/// A table a BMP station can be sent (ADR-121).
#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum BmpView {
    /// The routes selected as best, whichever peer or client they came from
    /// (RFC 9069).
    LocRib,
}

impl BmpStationConfig {
    /// The most characters a sysName may have (RFC 1213, `sysName`: "SIZE
    /// (0..255)").
    pub const MAX_SYSTEM_NAME: usize = 255;

    /// Whether `name` can be sent as a sysName: printable ASCII, not empty, and
    /// not too long.
    #[must_use]
    pub fn is_system_name(name: &str) -> bool {
        (1..=Self::MAX_SYSTEM_NAME).contains(&name.len())
            && name.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
    }

    /// The configured name, or the host's. RFC 7854 §4.3 requires one, so a
    /// host whose name can't be read or sent is "ironbgpd".
    #[must_use]
    pub fn reported_name(&self) -> String {
        self.system_name
            .clone()
            .or_else(|| nix::unistd::gethostname().ok()?.into_string().ok())
            .filter(|name| Self::is_system_name(name))
            .unwrap_or_else(|| "ironbgpd".to_owned())
    }
}

/// RTR server connection settings for RPKI Route Origin Validation.
///
/// Read through [`RpkiConfigFile`], which refuses a table without
/// `reject_invalid`.
#[derive(Deserialize, Clone)]
#[serde(try_from = "RpkiConfigFile")]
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
    /// routes are unaffected. Applied to every peer's import policy, IPv4
    /// and IPv6, including peers added at run time. `false` runs RPKI in
    /// monitoring-only mode (the cache is still queryable via
    /// `ironbgp rpki status`/`validate`, but nothing is filtered).
    ///
    /// Required: RFC 8481 §5 says "Absent specific operator configuration,
    /// policy MUST NOT be applied", and configuring a cache is not choosing
    /// a policy. It defaulted to `true` before #550; it has no default now,
    /// so that no existing file silently changes what it filters.
    pub reject_invalid: bool,
    /// Withhold from every peer, in both families, a route whose RFC 6811
    /// validity is `Invalid` for the origin AS it would be announced with:
    /// the origin after this daemon's outbound changes to the AS_PATH (the
    /// AS prepended toward an external peer, confederation segments removed
    /// at the edge of the confederation), read after the peer's export
    /// policy (RFC 8893 §3–§4). Covers learned and locally originated
    /// routes; a route already sent is withdrawn when the VRPs make it
    /// Invalid, and sent again when they no longer do. Defaults to `false`
    /// (RFC 8481 §5: no policy unless the operator configures one). See
    /// ADR-090.
    pub reject_invalid_on_export: bool,
    /// The most records one answer from the cache may carry before its End of
    /// Data. An answer past it is refused: the session is dropped, nothing of
    /// that answer is used, and the data from the last completed sync stays
    /// until it expires. It bounds the memory a cache that never finishes an
    /// answer can make the daemon spend (ADR-077). Defaults to 2 000 000,
    /// about 1.9 times the global RPKI's 1.05 million VRPs in December 2026;
    /// raise it if the cache's table outgrows it. Must be at least 1.
    #[serde(default = "default_max_answer_records")]
    pub max_answer_records: NonZeroUsize,
}

/// `[daemon.rpki]` as written in the file: [`RpkiConfig`] with
/// `reject_invalid` still optional, so that its absence gets an error that
/// says what to set and why, rather than serde's bare "missing field".
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RpkiConfigFile {
    host: String,
    #[serde(default = "default_rtr_port")]
    port: u16,
    reject_invalid: Option<bool>,
    #[serde(default)]
    reject_invalid_on_export: bool,
    #[serde(default = "default_max_answer_records")]
    max_answer_records: NonZeroUsize,
}

/// The error for a `[daemon.rpki]` table without `reject_invalid`.
pub const REJECT_INVALID_REQUIRED: &str = "[daemon.rpki] needs `reject_invalid`: set it to true to \
     reject routes whose RPKI validation state is Invalid, or to false to validate and report \
     without filtering. RFC 8481 §5: \"Absent specific operator configuration, policy MUST NOT \
     be applied\", so configuring a cache does not choose one (before #550, a missing setting \
     meant true)";

impl TryFrom<RpkiConfigFile> for RpkiConfig {
    type Error = &'static str;

    fn try_from(file: RpkiConfigFile) -> Result<Self, Self::Error> {
        Ok(Self {
            host: file.host,
            port: file.port,
            reject_invalid: file.reject_invalid.ok_or(REJECT_INVALID_REQUIRED)?,
            reject_invalid_on_export: file.reject_invalid_on_export,
            max_answer_records: file.max_answer_records,
        })
    }
}

/// `[daemon] originated_routes_warn_percent` when unset.
pub(crate) const DEFAULT_ORIGINATED_ROUTES_WARN_PERCENT: u8 = 90;

fn default_originated_routes_warn_percent() -> u8 {
    DEFAULT_ORIGINATED_ROUTES_WARN_PERCENT
}

/// `[daemon] peer_down_after` when unset.
pub(crate) const DEFAULT_PEER_DOWN_AFTER: NonZeroU16 = NonZeroU16::new(60).unwrap();

fn default_peer_down_after() -> NonZeroU16 {
    DEFAULT_PEER_DOWN_AFTER
}

fn default_max_answer_records() -> NonZeroUsize {
    ironbgp_rpki::DEFAULT_MAX_ANSWER_RECORDS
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

fn default_metrics_address() -> IpAddr {
    crate::metrics_endpoint::DEFAULT_ADDRESS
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

impl From<crate::persistence::Action> for ImportDefault {
    fn from(action: crate::persistence::Action) -> Self {
        match action {
            crate::persistence::Action::Accept => Self::Accept,
            crate::persistence::Action::Reject => Self::Reject,
        }
    }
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

impl From<crate::persistence::Action> for ExportDefault {
    fn from(action: crate::persistence::Action) -> Self {
        match action {
            crate::persistence::Action::Accept => Self::Accept,
            crate::persistence::Action::Reject => Self::Reject,
        }
    }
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
/// and a `customer` on another. When set, ironbgpd advertises the BGP
/// Role capability and enforces RFC 9234's `ONLY_TO_CUSTOMER` route-leak
/// prevention for this peer; when omitted, neither happens (matches the
/// RFC's own non-strict default of not requiring Role at all).
///
/// ```toml
/// [[peers]]
/// address   = "10.0.0.1"
/// remote_as = 65001
/// role      = "customer"   # we are the customer: this peer is our provider
/// ```
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PeerRole {
    /// We provide transit to this peer.
    Provider,
    /// We operate a route server (typically at an IXP) and this peer is a
    /// client of it.
    #[serde(rename = "rs")]
    RouteServer,
    /// We are a client of the route server this peer operates.
    #[serde(rename = "rs_client")]
    RsClient,
    /// This peer provides transit to us.
    Customer,
    /// Lateral peering — neither side provides transit to the other.
    Peer,
}

impl From<PeerRole> for ironbgp_types::Role {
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

/// TOML spelling of [`OriginatedNextHop`]: `"rewrite"` or `"preserve"`.
mod originated_next_hop_text {
    use ironbgp_rib::next_hop::OriginatedNextHop;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub(super) fn serialize<S: Serializer>(
        mode: &OriginatedNextHop,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(mode.as_str())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<OriginatedNextHop, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(D::Error::custom)
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct PeerConfig {
    /// The peer's address — either IPv4 or IPv6. Determines which TCP
    /// transport family the session dials/accepts over; independent of
    /// which NLRI address families (IPv4/IPv6 unicast) are actually
    /// exchanged once established (see RFC 4760).
    pub address: IpAddr,
    #[serde(default = "default_bgp_port")]
    pub port: u16,
    /// AS 0 and AS_TRANS are refused by [`Config::validate`], not when the
    /// file is read.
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
    /// When set, the kernel signs every TCP segment ironbgpd sends to this
    /// peer and drops segments from it that are unsigned or wrongly signed.
    /// The peer must be configured with the same key. Must be 1 to 80 bytes:
    /// an empty or longer value is a config error (Linux would read an empty
    /// key as "delete the key", and rejects keys over 80 bytes). Omit to
    /// disable MD5 (default).
    ///
    /// If the host cannot enforce the key (a kernel without
    /// `CONFIG_TCP_MD5SIG`, or a non-Linux build), the session does not connect
    /// unless `[daemon] tcp_md5_enforcement = "best-effort"`.
    ///
    /// Applied to outbound connections and, for the peer's address, to the
    /// BGP listening socket, so a connection the peer opens is protected too.
    ///
    /// ```toml
    /// [[peers]]
    /// address      = "198.51.100.1"
    /// remote_as    = 64496
    /// md5_password = "secret"
    /// ```
    #[serde(default)]
    pub md5_password: Option<Md5Password>,
    /// eBGP multihop: the IP TTL (IPv6 hop limit) this eBGP session sends
    /// with, for a peer up to that many router hops away. 1 to 255.
    ///
    /// **Omitted: 1 for an eBGP peer** (`remote_as` differs from `local_as`,
    /// confederation members included), so the session reaches only a
    /// directly connected peer. iBGP sessions keep the operating system's
    /// default TTL, and this key is refused on them. Nothing is checked on
    /// receipt; for that, use `ttl_security_hops` instead (the two cannot be
    /// combined). Applied to outbound and accepted connections alike
    /// (ADR-065).
    ///
    /// ```toml
    /// [[peers]]
    /// address       = "198.51.100.1"
    /// remote_as     = 64496
    /// ebgp_multihop = 2
    /// ```
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ebgp_multihop: Option<u16>,
    /// RFC 5082 GTSM ("TTL security"): send with TTL 255 and drop, in the
    /// kernel, every segment from this peer that arrives with a TTL below
    /// `256 − ttl_security_hops`. 1 to 254; `1` is a directly connected peer
    /// (only TTL 255 accepted, RFC 5082 §3). Larger values are the
    /// non-normative multi-hop form of RFC 5082 Appendix A.
    ///
    /// **Omitted: off** (RFC 5082 §3: GTSM "SHOULD NOT be enabled by
    /// default"). The peer must be configured for GTSM too. Cannot be combined
    /// with `ebgp_multihop`. Needs Linux (`IP_MINTTL`, `IPV6_MINHOPCOUNT`):
    /// elsewhere the configuration is refused. On a connection the peer opens,
    /// the check starts when its session takes the connection, so the
    /// handshake itself is not checked (ADR-065).
    ///
    /// ```toml
    /// [[peers]]
    /// address           = "198.51.100.1"
    /// remote_as         = 64496
    /// ttl_security_hops = 1
    /// ```
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_security_hops: Option<u16>,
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
    /// What this session does with the `NEXT_HOP` of an IPv4 route that this
    /// speaker originates (`OriginateRoute`): `"rewrite"` (the default) or
    /// `"preserve"`.
    ///
    /// The default is the conventional behaviour of RFC 4271 §5.1.3: toward an
    /// eBGP peer the route carries this speaker's own address on the session,
    /// whatever next hop it was originated with. `"preserve"` sends the next
    /// hop the route was originated with, to this peer, whatever its type and
    /// `next_hop_self`. Learned routes are never affected.
    ///
    /// `"preserve"` is a **configured deviation** from the §5.1.3 default
    /// toward an external peer, not something the RFC authorises: a "third
    /// party" next hop is allowed there only "provided that peer X shares a
    /// common subnet with this address", and the daemon does not check that.
    /// Use it when the peer is meant to receive the address the controller
    /// chose, for example a discard address. The `SHALL NOT` of §5.1.3 still
    /// applies: a route is never sent to a peer with that peer's own address
    /// as its next hop.
    ///
    /// ```toml
    /// [[peers]]
    /// address               = "198.51.100.1"
    /// remote_as             = 64496
    /// originated_next_hop_v4 = "preserve"
    /// ```
    #[serde(default, with = "originated_next_hop_text")]
    pub originated_next_hop_v4: OriginatedNextHop,
    /// The same for an IPv6 route that this speaker originates. The address
    /// families are independent: a peer may preserve one and rewrite the other.
    ///
    /// For IPv6 the preserved next hop is the global address the route was
    /// originated with (RFC 2545 §3); a route originated "from this speaker"
    /// (`next_hop` empty or `::`) has none to preserve and is sent our own
    /// address (the session's, else `daemon.local_ipv6`, ADR-076), whatever
    /// this setting is.
    #[serde(default, with = "originated_next_hop_text")]
    pub originated_next_hop_v6: OriginatedNextHop,
    /// Per-peer BGP hold time in seconds, overriding `daemon.hold_time`.
    ///
    /// When omitted the peer inherits the daemon-level `hold_time` (default 90 s).
    /// Setting `0` proposes no hold timer: the session then has none and no
    /// KEEPALIVEs are sent on it (RFC 4271 §4.4: "If the negotiated Hold Time
    /// interval is zero, then periodic KEEPALIVE messages MUST NOT be sent").
    /// Must be ≥ 3 or exactly 0.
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
    /// when the daemon stops (RFC 9003). Not sent when the peer is removed:
    /// that sends CEASE/PeerDeconfigured (RFC 4486 §4), and RFC 9003 §2 allows
    /// a Shutdown Communication only with Administrative Shutdown or
    /// Administrative Reset (ADR-024).
    ///
    /// At most 128 bytes of UTF-8 (RFC 9003 §3 allows up to 255 only toward a
    /// peer known to support it, which cannot be known) and no control
    /// characters (RFC 9003 §6): the same [`ShutdownMessage`] rules as
    /// `[daemon] shutdown_message`, so a value that breaks them is refused when
    /// the file is read rather than cut or sent as given (issue #341).
    /// When omitted the peer gets `[daemon] shutdown_message`, if any.
    ///
    /// ```toml
    /// [[peers]]
    /// address          = "10.0.0.2"
    /// remote_as        = 65001
    /// shutdown_message = "going down for maintenance"
    /// ```
    #[serde(default)]
    pub shutdown_message: Option<ShutdownMessage>,
    /// RFC 4271 §8.1 ConnectRetry timer in seconds.
    ///
    /// How long to wait before retrying a failed TCP connection to this peer.
    /// Defaults to 120 s per the RFC recommendation. Each wait is this less up
    /// to a quarter, at random (RFC 4271 §10 jitter), but at least 1 s. A
    /// session that ended starts again after `idle_hold_time`, not this.
    ///
    /// ```toml
    /// [[peers]]
    /// address             = "10.0.0.2"
    /// remote_as           = 65001
    /// connect_retry_time  = 5
    /// ```
    #[serde(default)]
    pub connect_retry_time: Option<u16>,
    /// RFC 4271 §9.2.1.1 MinRouteAdvertisementIntervalTimer, in seconds: the
    /// least time between two UPDATEs that announce a route to the same
    /// destination to this peer. An announcement inside the interval is held
    /// and sent when it ends, carrying the last route selected; a first
    /// announcement and a withdrawal are never held (see the operator guide,
    /// "Re-advertisement and MRAI").
    ///
    /// When omitted, or `0`: none, toward every peer, as in FRR (ADR-091).
    /// RFC 4271 §10 suggests 30 s toward eBGP and 5 s toward iBGP; set one
    /// to damp changes toward a peer. `30` is the default before ADR-091. At
    /// most 600 (the range FRR accepts).
    ///
    /// ```toml
    /// [[peers]]
    /// address                = "198.51.100.1"
    /// remote_as              = 64496
    /// advertisement_interval = 30
    /// ```
    #[serde(default)]
    pub advertisement_interval: Option<u16>,
    /// The most prefixes a second this peer is sent in bulk, both address
    /// families together, announced and withdrawn alike (ADR-123).
    ///
    /// Bulk is the full table (at the start of a session, after a ROUTE-REFRESH
    /// or a new export policy) and ordinary changes. Changes made with the
    /// single-route and urgent calls, and End-of-RIB, never wait for it. They
    /// count, but bulk always keeps a quarter of the limit, so the total can be
    /// above it. This is not a limit on how many prefixes the peer may be sent.
    ///
    /// For a router that takes routes faster than it installs them: sent a
    /// little slower, a change made meanwhile takes effect sooner. The number
    /// depends on the router and has to be measured there. A full table takes at
    /// least its size divided by this, which must fit in the time the router
    /// keeps our routes after a restart.
    ///
    /// Omitted (the default): no limit. `0` is refused.
    ///
    /// ```toml
    /// [[peers]]
    /// address         = "192.0.2.1"
    /// remote_as       = 64496
    /// send_rate_limit = 10000   # an example, not a recommendation
    /// ```
    #[serde(default)]
    pub send_rate_limit: Option<u32>,
    /// Seconds the session waits in Idle before it starts again by itself
    /// after it ends or fails to establish (RFC 4271 §8.1.1 `IdleHoldTime`).
    ///
    /// Defaults to 1. Each restart that follows a session which lasted under
    /// a minute, or never established, doubles the wait, up to
    /// `max_idle_hold_time` (`DampPeerOscillations`). A session that stays
    /// Established for a minute brings it back to this value. A dial that
    /// then fails waits `connect_retry_time` before the next one, unless the
    /// peer connects first.
    ///
    /// With `graceful_restart_time` set, keep this well under it: a peer
    /// keeps our routes only that long after a session is lost (RFC 4724
    /// §4.2). `ironbgpd check` refuses a value that is not under it.
    ///
    /// ```toml
    /// [[peers]]
    /// address        = "10.0.0.2"
    /// remote_as      = 65001
    /// idle_hold_time = 1
    /// ```
    #[serde(default)]
    pub idle_hold_time: Option<u16>,
    /// The longest `idle_hold_time` that damping doubles it to, in seconds.
    /// Defaults to 60. Must be at least `idle_hold_time`.
    ///
    /// ```toml
    /// [[peers]]
    /// address            = "10.0.0.2"
    /// remote_as          = 65001
    /// max_idle_hold_time = 60
    /// ```
    #[serde(default)]
    pub max_idle_hold_time: Option<u16>,
    /// How many consecutive automatic restarts are made for a peer that keeps
    /// refusing the session, before the daemon stops trying (RFC 4486 §4).
    ///
    /// Counts restarts after the peer ends the session with a Cease of
    /// subcode Administrative Shutdown, Peer De-configured, Connection
    /// Rejected or Out of Resources, and restarts after `max_prefixes_v4` or
    /// `max_prefixes_v6` is exceeded (with `max_prefixes_restart` set), each
    /// counted separately. A session that reaches Established clears the
    /// Cease count. The prefix-limit count is cleared by a session that stays
    /// Established for an hour, and by one that ends for any reason other than
    /// the prefix limit. Once the bound is reached the session
    /// stays down, neither dialling nor accepting, until `StartPeer` or a
    /// daemon restart.
    ///
    /// Defaults to 10. `0` retries without bound.
    ///
    /// ```toml
    /// [[peers]]
    /// address               = "10.0.0.2"
    /// remote_as             = 65001
    /// automatic_retry_limit = 10
    /// ```
    #[serde(default)]
    pub automatic_retry_limit: Option<u16>,
    /// Maximum IPv4 prefixes accepted from this peer (RFC 4486 §4).
    ///
    /// Checked against the IPv4 Adj-RIB-In size after each UPDATE.
    /// When exceeded, the session is torn down with a
    /// CEASE/MaximumNumberOfPrefixesReached NOTIFICATION. When omitted no
    /// IPv4 limit is enforced. There is no combined `max_prefixes` key: a
    /// file that sets one is refused as an unknown key (issue #438).
    ///
    /// ```toml
    /// [[peers]]
    /// address         = "10.0.0.2"
    /// remote_as       = 65001
    /// max_prefixes_v4 = 500000
    /// max_prefixes_v6 = 200000
    /// ```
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
    /// After `automatic_retry_limit` consecutive restarts the session is
    /// held down as if this were not set (RFC 4486 §4). A session that stays
    /// Established for an hour ends the run.
    ///
    /// Absent (the default) or `0` keeps the session down. It does not
    /// reconnect, and a connection from the peer does not bring it back. To
    /// clear it, keeping the peer's settings:
    ///
    /// - call `StartPeer`; or
    /// - restart the daemon, which reads this peer's limits from the config
    ///   again (the held-down state is not persisted).
    ///
    /// Removing the peer and adding it again also clears it, but the re-added
    /// peer has only the settings the request gives until the daemon restarts:
    /// it must give `max_prefixes_v4` / `_v6` / `_restart` again,
    /// since nothing is taken from this file's entry. `SoftReset` does not
    /// clear it, nor does `AddPeer` on its own. When to restart is local policy (RFC
    /// 4271 §8.1.1); no RFC defines it.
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
    /// as [`ironbgp_types::PeerType::ConfedMember`]: AS_PATH is prepended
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
    /// Has no effect unless the peer negotiates Graceful Restart.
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
    /// bits) CIDR form.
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

impl PeerConfig {
    /// RFC 4486 §4's bound on consecutive automatic restarts, from
    /// `automatic_retry_limit`: `None` for no bound.
    pub fn automatic_retry_limit(&self) -> Option<NonZeroU32> {
        match self.automatic_retry_limit {
            None => Some(IdleHoldPolicy::DEFAULT_CEASE_RETRY_LIMIT),
            Some(limit) => NonZeroU32::new(u32::from(limit)),
        }
    }

    /// How long after a failed dial the session dials again, at most:
    /// `connect_retry_time`, or its default, before jitter.
    pub fn connect_retry(&self) -> Duration {
        self.connect_retry_time
            .map_or(DEFAULT_CONNECT_RETRY_TIME, |s| {
                Duration::from_secs(u64::from(s))
            })
    }

    /// The session's automatic-restart policy, from `idle_hold_time`,
    /// `max_idle_hold_time` and `automatic_retry_limit`.
    pub fn idle_hold_policy(&self) -> IdleHoldPolicy {
        let secs = |s: u16| Duration::from_secs(u64::from(s));
        IdleHoldPolicy {
            initial: self
                .idle_hold_time
                .map_or(IdleHoldPolicy::DEFAULT_INITIAL, secs),
            max: self
                .max_idle_hold_time
                .map_or(IdleHoldPolicy::DEFAULT_MAX, secs),
            cease_retry_limit: self.automatic_retry_limit(),
        }
    }
}

fn default_bgp_port() -> u16 {
    179
}

// ── TCP MD5 ───────────────────────────────────────────────────────────────────

/// A peer's TCP MD5 password, shared with `ironbgp-client`. Validated when
/// it is parsed (1 to 80 bytes), redacted by `Debug`, and written to the
/// dynamic-peer sidecar in clear text so that it survives a restart.
pub use ironbgp_credentials::Md5Password;

/// `[daemon] forwarding_state_after_crash`: whether the first OPEN after a
/// crash may set the Forwarding State bit (ADR-073's amendment). `false` (the
/// default) or `"replay"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CrashForwarding {
    /// F after a crash is 0.
    #[default]
    Off,
    /// F = 1 by configuration (RFC 4724 §4.1), when `CompleteReplay` released
    /// the replay hold before any session started.
    Replay,
}

impl CrashForwarding {
    /// Whether the setting claims anything after a crash.
    #[must_use]
    pub fn is_on(self) -> bool {
        self != Self::Off
    }
}

/// What a file that still asks for the originated-route store is told. The
/// mode is not taken for `"replay"`: with the store, F did not depend on the
/// replay ending within `replay_timeout`, so the operator has to choose.
const STORE_MODE_REMOVED: &str = "forwarding_state_after_crash = \"store\" (or true) was removed \
    with the originated-route store. Set it to \"replay\": the first OPEN after a crash then sets \
    the Forwarding State bit if the controller calls CompleteReplay within replay_timeout, and \
    clears it otherwise. Or set it to false: peers then drop their retained routes after a crash. \
    Remove originated_route_store too, if it is set";

/// Keys an earlier version took: the table, the key, and what to do instead.
/// Refused like any unknown key, never ignored, but by name.
const REMOVED_KEYS: &[(&str, &str, &str)] = &[(
    "[daemon]",
    "originated_route_store",
    "was removed with the originated-route store, which forwarding_state_after_crash = \"replay\" \
     replaces. Remove this line. The daemon no longer reads, writes or removes the file it names; \
     delete that file by hand, and in any case before going back to an earlier version",
)];

impl<'de> Deserialize<'de> for CrashForwarding {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = CrashForwarding;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("false or \"replay\"")
            }

            fn visit_bool<E: serde::de::Error>(self, on: bool) -> Result<Self::Value, E> {
                // `true` is what `"store"` was before the setting had modes.
                if on {
                    Err(E::custom(STORE_MODE_REMOVED))
                } else {
                    Ok(CrashForwarding::Off)
                }
            }

            fn visit_str<E: serde::de::Error>(self, mode: &str) -> Result<Self::Value, E> {
                match mode {
                    "replay" => Ok(CrashForwarding::Replay),
                    "store" => Err(E::custom(STORE_MODE_REMOVED)),
                    other => Err(E::invalid_value(serde::de::Unexpected::Str(other), &self)),
                }
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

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

/// Describes a TOML error without quoting the input.
///
/// `toml::de::Error`'s `Display` prints the offending source line, which can
/// contain an `md5_password`. This returns only the parser's message and,
/// when `text` is given, the line number.
///
/// An unknown key (every table refuses one, issue #438) is also given the
/// table it is in, such as `[[peers]]`. The table is found by parsing the
/// document, and its name is printed only from a fixed list of the tables
/// this file defines ([`KNOWN_TABLES`]), never copied from the text: nothing
/// inside a value (an `md5_password` holding a line like `[secret]`) can
/// reach the message.
pub fn describe_toml_error(err: &toml::de::Error, text: Option<&str>) -> String {
    let message = err.message().trim_end();
    match (err.span(), text) {
        (Some(span), Some(text)) => {
            let line = text
                .get(..span.start)
                .map_or(0, |before| before.matches('\n').count())
                + 1;
            let message = match unknown_key_table(message, text, span.start) {
                Some((key, rest, table)) => match removed_key(key, table) {
                    Some((name, instead)) => format!("{table} {name} {instead}"),
                    None => format!("{key} in {table}{rest}"),
                },
                None => message.to_owned(),
            };
            format!("{message} (line {line})")
        }
        _ => message.to_owned(),
    }
}

/// Every table of the configuration file, by its path of keys (`[]` for an
/// element of an array of tables), with the name an error gives it.
const KNOWN_TABLES: &[(&[&str], &str)] = &[
    (&[], "the top level"),
    (&["daemon"], "[daemon]"),
    (&["daemon", "rpki"], "[daemon.rpki]"),
    (&["daemon", "management"], "[daemon.management]"),
    (&["daemon", "management", "tls"], "[daemon.management.tls]"),
    (&["peers", "[]"], "[[peers]]"),
    (&["bmp_station", "[]"], "[[bmp_station]]"),
];

/// For serde's "unknown field `k`, expected …" about the key at byte
/// `offset` of `text`: the message split after the key, and the name of the
/// table holding that key. `None` for any other message, when `text` does not
/// parse, when no key's span holds `offset`, or when the key's table is not
/// one of [`KNOWN_TABLES`].
fn unknown_key_table<'m>(
    message: &'m str,
    text: &str,
    offset: usize,
) -> Option<(&'m str, &'m str, &'static str)> {
    const PREFIX: &str = "unknown field `";
    let name_len = message.strip_prefix(PREFIX)?.find('`')?;
    let (key, rest) = message.split_at(PREFIX.len() + name_len + 1);
    let document = toml::de::DeTable::parse(text).ok()?;
    let mut path = Vec::new();
    if !key_path(document.get_ref(), offset, &mut path) {
        return None;
    }
    let (_, table) = KNOWN_TABLES
        .iter()
        .find(|(known, _)| known.iter().copied().eq(path.iter().map(String::as_str)))?;
    Some((key, rest, table))
}

/// The entry of [`REMOVED_KEYS`] for `key`, as [`unknown_key_table`] returns
/// it ("unknown field `k`"), in `table`: its name and what to do instead.
fn removed_key(key: &str, table: &str) -> Option<(&'static str, &'static str)> {
    let name = key.split('`').nth(1)?;
    REMOVED_KEYS
        .iter()
        .find(|(t, k, _)| *t == table && *k == name)
        .map(|&(_, k, instead)| (k, instead))
}

/// Finds the key whose span holds `offset` in `table` or below it, and leaves
/// in `path` the keys of the table that holds it. Only key spans are
/// compared, so a string's contents are never taken for a key or a table.
fn key_path(table: &toml::de::DeTable<'_>, offset: usize, path: &mut Vec<String>) -> bool {
    for (key, value) in table {
        if key.span().contains(&offset) {
            return true;
        }
        path.push(key.get_ref().to_string());
        if value_path(value.get_ref(), offset, path) {
            return true;
        }
        path.pop();
    }
    false
}

fn value_path(value: &toml::de::DeValue<'_>, offset: usize, path: &mut Vec<String>) -> bool {
    match value {
        toml::de::DeValue::Table(table) => key_path(table, offset, path),
        toml::de::DeValue::Array(items) => {
            path.push("[]".to_owned());
            if items
                .iter()
                .any(|item| value_path(item.get_ref(), offset, path))
            {
                return true;
            }
            path.pop();
            false
        }
        _ => false,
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

    fn daemon(settings: &str) -> Result<DaemonConfig, toml::de::Error> {
        let toml = format!("[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\n{settings}");
        toml::from_str::<Config>(&toml).map(|cfg| cfg.daemon)
    }

    proptest::proptest! {
        /// Issue #550, RFC 8481 §5: whatever else a `[daemon.rpki]` table
        /// holds, and in whatever order, it reads only when it sets
        /// `reject_invalid`, and then to exactly the value written.
        #[test]
        fn rpki_reads_only_with_reject_invalid_and_keeps_its_value(
            reject_invalid in proptest::option::of(proptest::bool::ANY),
            port in proptest::option::of(1u16..),
            max_answer_records in proptest::option::of(1usize..10_000_000),
            reversed in proptest::bool::ANY,
        ) {
            let mut lines = vec!["host = \"192.0.2.1\"".to_owned()];
            if let Some(port) = port {
                lines.push(format!("port = {port}"));
            }
            if let Some(value) = reject_invalid {
                lines.push(format!("reject_invalid = {value}"));
            }
            if let Some(records) = max_answer_records {
                lines.push(format!("max_answer_records = {records}"));
            }
            if reversed {
                lines.reverse();
            }
            let read = daemon(&format!("[daemon.rpki]\n{}\n", lines.join("\n")));
            match reject_invalid {
                None => {
                    let err = read.err().expect("refused without reject_invalid");
                    proptest::prop_assert!(
                        err.message().contains(REJECT_INVALID_REQUIRED),
                        "{}", err.message()
                    );
                }
                Some(value) => {
                    let rpki = read.expect("an explicit setting reads").rpki.unwrap();
                    proptest::prop_assert_eq!(rpki.reject_invalid, value);
                    proptest::prop_assert_eq!(rpki.port, port.unwrap_or(3323));
                }
            }
        }
    }

    /// Issue #413: the RTR answer bound defaults to the library's, can be
    /// raised, and 0 (which would refuse every answer) is refused when the file
    /// is read.
    #[test]
    fn rpki_answer_bound_defaults_and_refuses_zero() {
        let rpki = |extra: &str| {
            daemon(&format!(
                "[daemon.rpki]\nhost = \"192.0.2.1\"\nreject_invalid = false\n{extra}"
            ))
            .map(|d| d.rpki.unwrap().max_answer_records.get())
        };
        assert_eq!(
            rpki("").unwrap(),
            ironbgp_rpki::DEFAULT_MAX_ANSWER_RECORDS.get()
        );
        assert_eq!(rpki("max_answer_records = 9000000").unwrap(), 9_000_000);
        assert!(rpki("max_answer_records = 0").is_err());
    }

    /// ADR-073's amendment: `forwarding_state_after_crash` is off by default,
    /// and anything but `false` and `"replay"` is refused when the file is
    /// read, naming them.
    #[test]
    fn forwarding_state_after_crash_is_off_or_replay() {
        assert_eq!(
            daemon("").unwrap().forwarding_state_after_crash,
            CrashForwarding::Off
        );
        for (value, mode) in [
            ("false", CrashForwarding::Off),
            ("\"replay\"", CrashForwarding::Replay),
        ] {
            let parsed = daemon(&format!("forwarding_state_after_crash = {value}")).unwrap();
            assert_eq!(parsed.forwarding_state_after_crash, mode, "{value}");
        }
        for bad in ["\"Replay\"", "\"on\"", "\"\"", "1"] {
            let Err(e) = daemon(&format!("forwarding_state_after_crash = {bad}")) else {
                panic!("{bad} accepted");
            };
            assert!(
                e.to_string().contains("expected false or \"replay\""),
                "{bad}: {e}"
            );
        }
    }

    /// Issue #233: what a stop does is decided by the operator, and a value
    /// that could not work is refused when the file is read.
    #[test]
    fn shutdown_settings_default_and_refuse_what_cannot_work() {
        let default = daemon("").unwrap();
        assert_eq!(default.shutdown_deadline, ShutdownDeadline::default());
        assert_eq!(default.shutdown_mode, ShutdownMode::Withdraw);
        assert!(default.shutdown_message.is_none());

        let set = daemon(
            "shutdown_deadline = 20\nshutdown_mode = \"retain\"\nshutdown_message = \"upgrade\"",
        )
        .unwrap();
        assert_eq!(
            set.shutdown_deadline,
            ShutdownDeadline::try_from(20).unwrap()
        );
        assert_eq!(set.shutdown_mode, ShutdownMode::Retain);
        assert_eq!(set.shutdown_message.unwrap().as_str(), "upgrade");

        // No time to say anything, more than a service manager would wait.
        assert!(daemon("shutdown_deadline = 0").is_err());
        assert!(daemon("shutdown_deadline = 301").is_err());
        assert!(daemon("shutdown_mode = \"leave\"").is_err());
        // RFC 9003 §3: no more than 128 octets; §6: no line breaks.
        assert!(daemon(&format!("shutdown_message = \"{}\"", "x".repeat(129))).is_err());
        assert!(daemon("shutdown_message = \"a\\nb\"").is_err());
    }

    /// A `[[peers]] shutdown_message` parsed from TOML, or the error text a
    /// start and `ironbgpd check` would print for it.
    fn peer_message(value: &str) -> Result<Option<String>, String> {
        let text = format!(
            "[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\n\n\
             [[peers]]\naddress = \"192.0.2.1\"\nremote_as = 65002\nshutdown_message = {value}\n"
        );
        toml::from_str::<Config>(&text)
            .map(|cfg| {
                cfg.peers[0]
                    .shutdown_message
                    .as_ref()
                    .map(|m| m.as_str().to_owned())
            })
            .map_err(|e| describe_toml_error(&e, Some(&text)))
    }

    /// Issue #341: a peer's own `shutdown_message` is held to the rules of
    /// `[daemon] shutdown_message` and refused when the file is read, instead
    /// of being cut to 128 bytes or sent with a control character in it.
    ///
    /// RFC 9003 §3: "If it is known that the peer BGP speaker supports this
    /// specification, then a Shutdown Communication that is not longer than
    /// 255 octets MAY be sent. Otherwise, a Shutdown Communication MAY be
    /// sent, but it SHOULD NOT be longer than 128 octets." Nothing tells the
    /// daemon a peer supports RFC 9003, so 128 octets is the limit.
    #[test]
    fn a_peers_shutdown_message_is_at_most_128_octets() {
        let at_limit = "x".repeat(128);
        assert_eq!(peer_message(&format!("\"{at_limit}\"")), Ok(Some(at_limit)));

        let over = peer_message(&format!("\"{}\"", "x".repeat(129))).unwrap_err();
        assert!(over.contains("shutdown_message is 129 bytes"), "{over}");
        assert!(over.contains("RFC 9003 §3"), "{over}");
        assert!(
            over.contains("(line 8)"),
            "the error names the line: {over}"
        );
    }

    /// RFC 9003 §2: the Length "represents the length of the Shutdown
    /// Communication field in octets", and "when the Shutdown Communication
    /// contains multibyte characters, the number of characters will be less
    /// than the length value". So the limit counts UTF-8 octets, not
    /// characters.
    #[test]
    fn a_peers_shutdown_message_is_measured_in_utf8_octets() {
        // "é" is two octets, "€" three: 128 octets in 64 and 44 characters.
        let two_byte = "é".repeat(64);
        assert_eq!(peer_message(&format!("\"{two_byte}\"")), Ok(Some(two_byte)));
        let three_byte = format!("{}ab", "€".repeat(42));
        assert_eq!(three_byte.len(), 128);
        assert_eq!(
            peer_message(&format!("\"{three_byte}\"")),
            Ok(Some(three_byte))
        );
        // 65 characters, far under 128, but 130 octets.
        let over = peer_message(&format!("\"{}\"", "é".repeat(65))).unwrap_err();
        assert!(over.contains("shutdown_message is 130 bytes"), "{over}");
        let over = peer_message(&format!("\"{}abc\"", "€".repeat(42))).unwrap_err();
        assert!(over.contains("shutdown_message is 129 bytes"), "{over}");
    }

    /// RFC 9003 §6: "there is a risk that carefully constructed Shutdown
    /// Communication might be formatted by receiving systems in a way to make
    /// them appear as additional syslog messages." The daemon-level rule
    /// (`ShutdownMessage`) refuses every control character for that reason;
    /// a peer's message gets the same rule, line breaks first among them
    /// (U+0085 NEXT LINE is one too).
    #[test]
    fn a_peers_shutdown_message_cannot_carry_a_control_character() {
        for value in [
            r#""a\nb""#,
            r#""a\rb""#,
            r#""a\tb""#,
            r#""a\u0000b""#,
            r#""a\u001b[31mb""#,
            r#""a\u007fb""#,
            r#""a\u0085b""#,
        ] {
            let err = peer_message(value).unwrap_err();
            assert!(
                err.contains("must not contain control characters (RFC 9003 §6)"),
                "{value}: {err}"
            );
        }
    }

    /// The negative control for the three tests above: a message RFC 9003
    /// allows (its own §3 example, and non-ASCII text that is not a control
    /// character) is kept exactly, and no message at all is no message.
    #[test]
    fn a_peers_shutdown_message_that_rfc_9003_allows_is_kept_as_written() {
        for text in [
            "[TICKET-1-1438367390] software upgrade; back in 2 hours",
            "Wartung: zurück um 02:00 — 維護",
            "",
        ] {
            assert_eq!(
                peer_message(&format!("\"{text}\"")),
                Ok(Some(text.to_owned()))
            );
        }
        let text = "[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\n\n\
                    [[peers]]\naddress = \"192.0.2.1\"\nremote_as = 65002\n";
        let cfg: Config = toml::from_str(text).unwrap();
        assert!(cfg.peers[0].shutdown_message.is_none());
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
        use ironbgp_policy::DefaultAction;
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
        use ironbgp_policy::DefaultAction;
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
                    .parse::<ironbgp_types::Nlri<std::net::Ipv4Addr>>()
                    .unwrap()
            )
        );
        assert!(
            scope.covers(
                &"2001:db8:100::1/128"
                    .parse::<ironbgp_types::Nlri<std::net::Ipv6Addr>>()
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
/// never produce a session (issue #111). It is refused by [`Config::validate`],
/// not by the parser, so that it is reported together with every other
/// problem in the file.
#[cfg(test)]
mod as_zero_tests {
    use super::*;

    fn parse(daemon: &str, peer: &str) -> Result<Config, String> {
        let text = format!(
            "[daemon]\nbgp_id = \"10.0.0.1\"\n{daemon}\n\n[[peers]]\naddress = \"10.0.0.2\"\n{peer}\n"
        );
        toml::from_str::<Config>(&text).map_err(|e| describe_toml_error(&e, Some(&text)))
    }

    #[test]
    fn as_zero_is_refused_in_every_identity_field() {
        for (daemon, peer, field) in [
            ("local_as = 0", "remote_as = 65002", "local_as"),
            (
                "local_as = 65001\nconfederation_id = 0",
                "remote_as = 65002",
                "confederation_id",
            ),
            ("local_as = 65001", "remote_as = 0", "remote_as"),
        ] {
            let cfg = parse(daemon, peer).expect("AS 0 is a well-formed number");
            let errors = cfg.validate().error_lines();
            assert!(
                errors
                    .iter()
                    .any(|e| e.contains(field) && e.contains("AS 0")),
                "{field}: {errors:?}"
            );
        }
    }

    #[test]
    fn non_zero_identities_parse() {
        let cfg = parse(
            "local_as = 4294967295\nconfederation_id = 1",
            "remote_as = 131072",
        )
        .unwrap();
        assert!(cfg.validate().is_valid());
    }

    /// Only a value that is not an AS number at all stops the parse.
    #[test]
    fn a_value_that_is_not_an_as_number_does_not_parse() {
        for daemon in ["local_as = -1", "local_as = 4294967296", "local_as = \"x\""] {
            assert!(parse(daemon, "remote_as = 65002").is_err(), "{daemon}");
        }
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

#[cfg(test)]
mod originated_next_hop_tests {
    use super::*;

    fn peer(settings: &str) -> Result<PeerConfig, String> {
        let text = format!(
            "[daemon]\nlocal_as = 65001\nbgp_id = \"10.0.0.1\"\n\n\
             [[peers]]\naddress = \"10.0.0.2\"\nremote_as = 65002\n{settings}\n"
        );
        toml::from_str::<Config>(&text)
            .map(|mut c| c.peers.remove(0))
            .map_err(|e| describe_toml_error(&e, Some(&text)))
    }

    /// ADR-018 point 1: the rewrite stays the default.
    #[test]
    fn omitted_is_rewrite_for_both_families() {
        let p = peer("").unwrap();
        assert_eq!(p.originated_next_hop_v4, OriginatedNextHop::Rewrite);
        assert_eq!(p.originated_next_hop_v6, OriginatedNextHop::Rewrite);
    }

    #[test]
    fn each_family_is_set_on_its_own() {
        let p = peer("originated_next_hop_v6 = \"preserve\"").unwrap();
        assert_eq!(p.originated_next_hop_v4, OriginatedNextHop::Rewrite);
        assert_eq!(p.originated_next_hop_v6, OriginatedNextHop::Preserve);
        let p = peer("originated_next_hop_v4 = \"preserve\"\noriginated_next_hop_v6 = \"rewrite\"")
            .unwrap();
        assert_eq!(p.originated_next_hop_v4, OriginatedNextHop::Preserve);
        assert_eq!(p.originated_next_hop_v6, OriginatedNextHop::Rewrite);
    }

    /// A bool or a misspelling is not accepted as a spelling of the setting.
    #[test]
    fn anything_else_is_a_config_error_naming_the_choices() {
        for bad in ["true", "\"keep\"", "\"Preserve\"", "\"\"", "1"] {
            assert!(
                peer(&format!("originated_next_hop_v4 = {bad}")).is_err(),
                "{bad} must not be accepted"
            );
        }
        let Err(error) = peer("originated_next_hop_v4 = \"keep\"") else {
            panic!("keep must not be accepted")
        };
        assert!(error.contains("\"rewrite\" or \"preserve\""), "{error}");
    }
}

#[cfg(test)]
#[path = "config_examples_tests.rs"]
mod examples_tests;
