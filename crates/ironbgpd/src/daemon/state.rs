//! [`DaemonState`]: the routing state the daemon's use cases operate on.
//!
//! Construction lives here. The behaviour is in sibling modules, one
//! `impl DaemonState` block per concern (session lifecycle, route processing,
//! policy changes, origination, Graceful Restart, FIB notifications).

use super::{OriginatedNextHops, originated_next_hops};

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    num::NonZeroU32,
    sync::Arc,
    time::Instant,
};

/// A map keyed by a peer's address, hashed with `ahash` rather than the
/// standard SipHash (#522, ADR-092). Only for keys that come from
/// configuration: the file, or a peer added through the authenticated
/// management API. A connection from an address that is not a configured peer
/// is closed before any of these maps holds it (`route_inbound`). A map whose
/// keys a peer or the network chooses (a prefix, a path, an inbound source
/// address) keeps the standard hasher, which resists chosen-key flooding.
/// `ahash::RandomState` is still keyed at random for each process.
pub(crate) type PeerMap<V> = std::collections::HashMap<IpAddr, V, ahash::RandomState>;
/// A set of peers' addresses; see [`PeerMap`].
pub(crate) type PeerSet = std::collections::HashSet<IpAddr, ahash::RandomState>;

use ironbgp_policy::Policy;
use ironbgp_rib::{
    AdjRibIn, AdjRibOut, LocRib, PeerId, RareAttrsInterner, RecordTable, Route,
    oracle::{AlwaysReachable, NextHopOracle},
};
use ironbgp_session::message::{Capability, UpdateMessage};
use ironbgp_session::transport::CloseDrains;
use ironbgp_types::{Asn, PeerType, Role};
use tokio::sync::{broadcast, mpsc, watch};

use crate::persistence::{DaemonInstanceId, DynamicPeerStore, PeerPersistence, PolicyLedger};
use crate::shutdown::ShutdownMessage;

use super::{
    RibSnapshot,
    blackhole::{BlackholeBooks, PeerBlackhole},
    closing::ClosingSessions,
    deferral::SelectionDeferral,
    gr::GracefulRestartState,
    gr_local::EstablishedPeers,
    mrai::MraiTracker,
    outbound_queue::{HoldLimits, PeerQueue},
    peering::{
        base_export_policy, config_peer_type, effective_role, import_policy_pair,
        install_rov_export_term, install_rov_import_term, make_adj_ribs_out_pair, peer_blackhole,
        policy_defaults,
    },
    pump::RoomRequests,
    startup_gate::StartupGate,
};
use crate::config::StaleRouteTime;
use crate::outbound::{PrefixDecision, PrefixDecisionV6};
use crate::{config, fib as crate_fib, proto};
use crate_fib::ApplyFibChange;

/// Holds all per-peer routing state and applies BGP event semantics.
///
/// Constructed once at startup from config; `run()` feeds it `SessionEvent`s.
/// The struct owns no I/O — callers hold the session handles and event channel,
/// making the routing logic fully unit-testable without real TCP connections.
///
/// Read-heavy fields live in `Arc<RibSnapshot>`; gRPC handlers clone the `Arc`
/// and release the lock immediately so reads never contend with BGP writes.
pub(crate) struct DaemonState {
    /// Read-heavy routing state; cloned cheaply by gRPC handlers.
    pub(crate) rib: Arc<RibSnapshot>,
    /// One shared `RareAttrs` per distinct value among locally originated
    /// routes, both families (ADR-025). Kept out of [`RibSnapshot`], which
    /// readers clone: the interner frees a set once it holds the only
    /// reference, and a clone would hold another.
    pub(crate) originated_attrs: RareAttrsInterner,
    /// One stored record per distinct set of attributes among them, counted
    /// by route, so that it is freed with the last (ADR-113). What the
    /// local-origin candidates of both Loc-RIBs read.
    pub(crate) originated_records: RecordTable,
    /// `originated_attrs` for received routes: one shared `RareAttrs` per distinct
    /// value among every peer's routes, both families (ADR-104). Told of
    /// every route an UPDATE names, and of the routes a session's end, a
    /// family flush or a Graceful Restart sweep deletes; swept after each
    /// UPDATE.
    pub(crate) received_attrs: RareAttrsInterner,
    /// What the API changed in the originated routes since the last summary
    /// line (ADR-080).
    pub(crate) route_activity: crate::route_log::RouteActivity,
    /// How many routes the API may originate, and what requests in flight
    /// have claimed of it (ADR-093).
    pub(crate) originated_limit: Arc<super::originated_limit::OriginatedLimit>,
    /// What is wrong with each configured peer, for health reporting
    /// (ADR-124). Read without the lock on this struct.
    pub(crate) peer_conditions: Arc<super::peer_conditions::PeerConditions>,
    /// The prefixes last originated as urgent: what a new session is sent
    /// first (#789).
    pub(crate) recent_urgent: super::recent_urgent::RecentUrgent<Ipv4Addr>,
    pub(crate) recent_urgent_v6: super::recent_urgent::RecentUrgent<Ipv6Addr>,
    /// The prefixes last withdrawn as urgent, for sessions that start later.
    pub(crate) recent_withdrawn: super::recent_urgent::RecentUrgent<Ipv4Addr>,
    pub(crate) recent_withdrawn_v6: super::recent_urgent::RecentUrgent<Ipv6Addr>,
    /// The BMP stations, told of each session as it comes and goes (ADR-121).
    pub(crate) bmp: Arc<crate::bmp::Stations>,
    pub(crate) import_policies: PeerMap<Policy<Route<Ipv4Addr>>>,
    pub(crate) import_policies_v6: PeerMap<Policy<Route<Ipv6Addr>>>,
    pub(crate) export_policies: PeerMap<Policy<Route<Ipv4Addr>>>,
    pub(crate) export_policies_v6: PeerMap<Policy<Route<Ipv6Addr>>>,
    pub(crate) adj_ribs_in: PeerMap<AdjRibIn<Ipv4Addr>>,
    pub(crate) adj_ribs_out: PeerMap<AdjRibOut<Ipv4Addr>>,
    pub(crate) adj_ribs_in_v6: PeerMap<AdjRibIn<Ipv6Addr>>,
    pub(crate) adj_ribs_out_v6: PeerMap<AdjRibOut<Ipv6Addr>>,
    /// Static peer type derived from config; used to reset `AdjRibOut` on reconnect.
    pub(crate) peer_config_types: PeerMap<PeerType>,
    pub(crate) update_senders: PeerMap<mpsc::Sender<UpdateMessage>>,
    /// Local capabilities advertised in OPEN messages.
    pub(crate) config_capabilities: Vec<Capability>,
    /// Largest BGP message that may be sent to each established peer, from the
    /// peer's capabilities (RFC 8654 §4); see
    /// [`MessageSizeLimit`](ironbgp_session::message::MessageSizeLimit).
    /// Removed when the peer transitions out of Established.
    pub(crate) negotiated_max_len: PeerMap<usize>,
    /// Established peers with which IPv4 unicast is negotiated: the peer's OPEN
    /// listed the Multiprotocol capability for <1, 1>, or listed no
    /// Multiprotocol capability at all (ADR-055, `negotiates_ipv4_unicast`).
    ///
    /// Only these peers receive IPv4 UPDATEs and the IPv4 End-of-RIB
    /// (RFC 4760 §8, RFC 5492 §3; #426). Same lifecycle as
    /// `ipv6_capable_peers`.
    pub(crate) ipv4_capable_peers: PeerSet,
    /// Peers that negotiated the IPv6 unicast Multi-Protocol capability (RFC 4760).
    ///
    /// Only these peers receive IPv6 MP_REACH_NLRI / MP_UNREACH_NLRI.
    pub(crate) ipv6_capable_peers: PeerSet,
    /// The log rate limit for routes discarded because their family was not
    /// negotiated (ADR-057). Forgotten per peer at each `on_established`, so
    /// each session logs its first discard of a family.
    pub(crate) unnegotiated_log: super::family_gate::DiscardLog,
    /// The same rate limit, with the same lifecycle, for announced prefixes
    /// ignored as semantically incorrect (RFC 4271 §6.3, `IgnoredNlri`).
    pub(crate) ignored_nlri_log: super::family_gate::DiscardLog,
    /// The same rate limit for announced routes refused for a fault of the
    /// UPDATE's (#651). Kept until the peer is removed, not per session, so a
    /// peer gets no new lines by reconnecting. In a mutex of its own because
    /// the heartbeat takes the summaries that are due under the read lock.
    pub(crate) refused_log:
        std::sync::Mutex<super::family_gate::DiscardLog<super::refused_routes::Reason>>,
    /// The same rate limit for the messages a peer may repeat, ROUTE-REFRESH
    /// among them (#651). Not reset by a new session either.
    pub(crate) message_log:
        std::sync::Mutex<super::family_gate::DiscardLog<super::repeated_messages::Message>>,
    /// Each configured peer's Adj-RIB gauges, made at its first count and
    /// dropped when it is removed (`sync_received`, #522).
    pub(crate) rib_gauges: PeerMap<crate::metrics::PeerRibGauges>,
    /// Peers that negotiated RFC 6793 `FourByteAsn` capability.
    ///
    /// AS_PATH is sent unchanged to these peers. For absent peers, AS_PATH is
    /// downgraded (4-byte ASNs replaced with AS_TRANS) and AS4_PATH is added.
    pub(crate) four_byte_peers: PeerSet,
    /// Peers that negotiated RFC 2918 `RouteRefresh` capability.
    ///
    /// `SoftReset` (gRPC) may only send a ROUTE-REFRESH message to peers in
    /// this set. RFC 2918 §4: a router MUST NOT send ROUTE-REFRESH without
    /// having received the corresponding capability from the peer.
    pub(crate) route_refresh_peers: PeerSet,
    /// RFC 4271 §9.2.1.1 Minimum Route Advertisement Interval state for IPv4
    /// unicast toward eBGP peers. See [`MraiTracker`].
    pub(crate) mrai: MraiTracker<Ipv4Addr>,
    /// RFC 4271 §9.2.1.1 MRAI state for IPv6 unicast toward eBGP peers.
    pub(crate) mrai_v6: MraiTracker<Ipv6Addr>,
    /// Wakes the event loop when a hold made outside it (a management call)
    /// ends sooner than the wake-up the loop is waiting for, so that the
    /// release is made when the interval ends, not when the loop next wakes
    /// for something else (#512).
    pub(crate) mrai_wake: Arc<tokio::sync::Notify>,
    /// Sessions the daemon has decided to end, whose UPDATEs are ignored until
    /// they are over.
    pub(super) closing: ClosingSessions,
    /// What each Established session still owes its peer (see
    /// `outbound_queue`), by peer. Made by `on_established`, dropped when the
    /// session ends.
    pub(crate) outbound: PeerMap<PeerQueue>,
    /// The last [`PeerQueue::generation`] handed out.
    pub(super) outbound_generation: u64,
    /// Each configured peer's export configuration generation: a number no
    /// earlier export configuration of any peer had, given when the peer is
    /// defined (`new`, `add_peer`) and again whenever its export policy
    /// changes (`set_export_defaults`). Nothing else changes what a peer's
    /// export depends on (its type, next-hop settings, reflection and
    /// role are fixed from definition to removal). The export readback
    /// scopes each observation by it (ADR-066).
    pub(crate) export_config_generations: PeerMap<u64>,
    /// The last export configuration generation handed out.
    pub(super) export_config_generation: u64,
    /// Sessions whose queue filled with work still owed, for the event loop to
    /// wait on (see `pump`).
    pub(crate) room: Arc<RoomRequests>,
    /// How much one pump, walk steps included, may do under the lock (see
    /// `outbound_queue`).
    pub(crate) hold_limits: HoldLimits,
    /// The most withdrawals of stale routes a session's family owes at once
    /// (#703): [`STALE_WITHDRAWALS_MOST`](super::stale_window::STALE_WITHDRAWALS_MOST),
    /// smaller in tests that drive past it.
    pub(crate) stale_withdrawals_most: usize,
    /// Hold-down stops decided but not yet queued to their session; see
    /// `unqueued_stops.rs` for the ordering contract `StartPeer` relies on.
    pub(crate) unqueued_stops: super::unqueued_stops::UnqueuedStops,
    /// Per-peer coalescing buffers for outbound IPv4 prefix decisions, in the
    /// order the decisions were made.
    ///
    /// `on_route_update` accumulates decisions here. The event loop calls
    /// `flush_pending` when the event channel drains (natural quiescence),
    /// which marks the prefixes owed to the peer's session and pumps (see
    /// `pump`), so that the decisions of one burst are packed together. Paths
    /// that must send at once go through `send_decisions`, which drains this
    /// buffer with them.
    pub(crate) pending_decisions: PeerMap<Vec<PrefixDecision>>,
    /// Per-peer coalescing buffers for outbound IPv6 prefix decisions.
    pub(crate) pending_decisions_v6: PeerMap<Vec<PrefixDecisionV6>>,
    /// Peers that have been removed via [`DaemonCommand::RemovePeer`](super::DaemonCommand::RemovePeer) but whose
    /// session has not yet sent `Retired`.
    ///
    /// While a peer is in this set, `Terminated` opens no restart window and
    /// `AddPeer` for its address is ignored. When `Retired` arrives, the event
    /// loop calls [`DaemonState::remove_peer`] to erase all per-peer state.
    pub(crate) pending_removal: PeerSet,
    /// Configured peers whose session task has died, for health reporting.
    /// A watch channel so that reading it needs no lock on this struct.
    pub(crate) dead_sessions: watch::Sender<BTreeSet<IpAddr>>,
    /// Dead session tasks and when each is replaced (GH #223, ADR-032).
    pub(crate) session_restarts: super::session_restarts::SessionRestarts,
    /// The configuration each peer's session was spawned from, to spawn a
    /// replacement for one whose task died. Set with the peer, removed with
    /// it; nothing changes a peer's session settings in between.
    pub(super) session_peers: HashMap<IpAddr, config::PeerConfig>,
    /// Peers in `pending_removal` that `Terminated` has already torn down, so
    /// that `Retired` does not do it again.
    pub(super) removal_torn_down: HashSet<IpAddr>,
    /// Peers a session has been Established with since the process started,
    /// for the Graceful Restart bits of later OPENs to them.
    pub(super) established_peers: EstablishedPeers,
    /// Each peer's configured RFC 8538 §4.1 stale time. A peer with no entry
    /// has the default.
    pub(super) stale_route_times: HashMap<IpAddr, StaleRouteTime>,
    /// Each peer's configured `advertisement_interval`, in seconds (RFC 4271
    /// §9.2.1.1). A peer with no entry has none
    /// ([`effective_interval`](super::mrai::effective_interval)).
    pub(super) advertisement_intervals: PeerMap<u16>,
    /// RFC 4724 §4.2 GR state: active windows, stale-NLRI snapshots, peer families.
    ///
    /// See [`GracefulRestartState`] for field-level documentation.
    pub(crate) gr: GracefulRestartState,
    /// RFC 4724 §4.1 Restarting-Speaker outbound-advertisement deferral.
    ///
    /// `SelectionDeferral::disabled()` until `run_with` wires the real
    /// `daemon_start`/`selection_deferral_time` post-construction — mirrors
    /// `install_rpki_import_terms`'s pattern to avoid touching this
    /// struct's ~30 existing `DaemonState::new()` test call sites.
    pub(crate) selection_deferral: SelectionDeferral,
    /// Whether BGP sessions are held until the controller has replayed, and
    /// whether End-of-RIB waits for it (ADR-062).
    /// `NotEnabled` until `build_daemon` reads `replay_timeout`.
    pub(crate) startup_gate: StartupGate,
    /// When the replay timeout started the sessions, while End-of-RIB still
    /// waits for `CompleteReplay`: `None` otherwise. For health reporting, a
    /// watch channel so that reading it needs no lock on this struct.
    pub(crate) replay_timed_out: watch::Sender<Option<tokio::time::Instant>>,
    /// The connections retired sessions are still closing, shared by every
    /// session the daemon spawns (`SpawnConfig::close_drains`): a removed
    /// peer's drain outlives its entry here. Shutdown holds every drain, and
    /// waits for them, until a grace before its deadline (ADR-058, ADR-075).
    pub(crate) close_drains: CloseDrains,
    /// RFC 9003 shutdown reason strings, keyed by peer address.
    ///
    /// Populated when a peer is added (static or dynamic) and has a
    /// `shutdown_message` configured. Used by the coordinated shutdown, whose
    /// CEASE/AdministrativeShutdown NOTIFICATION carries the reason. Not used
    /// by `RemovePeer`, which sends CEASE/PeerDeconfigured, a subcode RFC 9003
    /// §2 gives no Shutdown Communication (ADR-024).
    pub(crate) shutdown_messages: PeerMap<ShutdownMessage>,
    /// Per-peer IPv4 prefix limit for RFC 4486 §4 enforcement.
    ///
    /// When a peer's `adj_rib_in.len()` (IPv4 only) exceeds this value after
    /// processing an UPDATE, the session is torn down with a
    /// CEASE/MaximumNumberOfPrefixesReached NOTIFICATION.
    ///
    /// Absent when no `max_prefixes_v4` was configured for the peer.
    pub(crate) peer_max_prefixes_v4: PeerMap<u32>,
    /// Per-peer IPv6 prefix limit for RFC 4486 §4 enforcement.
    ///
    /// Mirrors `peer_max_prefixes_v4` but checked against `adj_rib_in_v6.len()`.
    /// Either limit firing causes the session to be torn down.
    pub(crate) peer_max_prefixes_v6: PeerMap<u32>,
    /// Idle-hold duration (seconds) after a max-prefix CEASE.
    ///
    /// When non-zero, the session is started again this many seconds after the
    /// CEASE. A peer with no entry (`max_prefixes_restart` absent or `0`)
    /// stays down: see `max_prefix_latched`.
    pub(crate) peer_max_prefixes_restart: PeerMap<u16>,
    /// Active max-prefix idle-hold deadlines, keyed by peer address.
    ///
    /// Inserted when a max-prefix CEASE is sent and `max_prefixes_restart > 0`.
    /// The session stays stopped until the deadline, when the event loop sends
    /// it [`SessionCommand::Start`](ironbgp_session::transport::SessionCommand::Start) (RFC 4271 §8.1.3 `IdleHoldTimer_Expires`).
    pub(crate) max_prefix_idle: PeerMap<Instant>,
    /// Peers stopped by a max-prefix CEASE with no `max_prefixes_restart`, or
    /// past their `automatic_retry_limit` (see `prefix_restarts`).
    ///
    /// Nothing starts these sessions again by itself; `StartPeer`, removing
    /// the peer or restarting the daemon clears the entry. Held in memory
    /// only.
    pub(crate) max_prefix_latched: PeerSet,
    /// RFC 4486 §4: consecutive restarts after a max-prefix CEASE, and their
    /// bound.
    pub(crate) prefix_restarts: super::prefix_restarts::PrefixRestarts,
    /// `WatchRoutes` subscribers: each Loc-RIB change marks its prefixes
    /// for each of them, and each is sent the prefixes' state when it has
    /// read what came before (`route_watch`, #462, ADR-083). A slow
    /// subscriber is never disconnected and slows no one else.
    pub(crate) route_watchers: super::route_watch::RouteWatchers,
    /// Broadcast channel for peer session state changes.
    ///
    /// `WatchPeers` gRPC handlers subscribe at call time. A `Changed` here
    /// says only that some peer may have changed: each handler compares the
    /// peers with what it last sent (#625).
    ///
    /// Send under the write lock, with the change it reports.
    pub(crate) peer_tx: broadcast::Sender<proto::PeerEvent>,
    /// Which peer changes are saved across a restart.
    pub(crate) peer_persistence: PeerPersistence,
    /// Where they are saved, with policy changes; `None` saves nothing.
    pub(crate) sidecar: Option<DynamicPeerStore>,
    /// Where a management handler that panics is reported; the supervisor
    /// watches it as a required task (ADR-087).
    pub(crate) handler_panics: crate::management::HandlerPanics,
    /// Whether an OPEN to a peer this process has not yet had a session with
    /// may set the Forwarding State bit (ADR-027, ADR-073): only then can such
    /// a peer still hold routes of an earlier process stale (RFC 4724 §4.2),
    /// and is that session's window for their withdrawals opened (#703).
    pub(crate) first_open_may_preserve: bool,
    /// Peers' definitions and the stored policy changes.
    pub(crate) policy_ledger: PolicyLedger,
    /// This process, for clients that must notice a restart.
    pub(crate) instance_id: DaemonInstanceId,
    /// FIB manager: installs / removes kernel routes on best-path changes.
    ///
    /// `None` when no kernel FIB integration is configured (e.g. tests).
    pub(crate) fib_manager: Option<Arc<dyn ApplyFibChange>>,
    /// Learned routes that originated ones displace from the kernel (#323).
    pub(crate) displacements: super::displaced::Displacements,
    /// RPKI RTR client handle. `None` when `[daemon.rpki]` is not configured.
    /// Cheap to clone (Arc-backed); gRPC handlers clone it per-request like
    /// `fib_manager`.
    pub(crate) rpki: Option<ironbgp_rpki::RtrHandle>,
    /// Set when import policy rejects RPKI-Invalid routes
    /// (`reject_invalid = true`), so `add_peer` gives a new peer the same term.
    /// `None` in monitoring-only mode, even though `rpki` is set then.
    pub(super) rov_reject: Option<ironbgp_rpki::RtrHandle>,
    /// Set when export policy withholds RPKI-Invalid routes
    /// (`reject_invalid_on_export = true`, RFC 8893), so `add_peer` gives a
    /// new peer the same term. `None` otherwise.
    pub(super) rov_reject_export: Option<ironbgp_rpki::RtrHandle>,
    /// RFC 7999 §3.3: each session's BLACKHOLE agreement and authorized prefix
    /// scope. A peer without an entry, or whose entry is denied (the default),
    /// has every BLACKHOLE-tagged announcement refused with no FIB effect.
    pub(crate) blackhole_sessions: PeerMap<PeerBlackhole>,
    /// RFC 7999: which peers hold an authorized blackhole for which prefix —
    /// the single record of the kernel null routes this daemon asked for.
    pub(crate) blackholes: BlackholeBooks,
    /// Next-hop oracle consulted on every IPv4 best-path recompute (RFC 4271 §9.1
    /// steps 1 & 8). Defaults to `AlwaysReachable`; replaced with `DaemonOracle`
    /// once `KernelFib` is initialised at startup.
    pub(super) oracle_v4: Arc<dyn NextHopOracle + Send + Sync>,
    /// Next-hop oracle for IPv6 best-path recompute.
    pub(super) oracle_v6: Arc<dyn NextHopOracle + Send + Sync>,
    /// The host's own addresses, which no received route may have as its next
    /// hop (RFC 4271 §6.3 (a)).
    pub(super) own_addresses: super::own_addresses::OwnAddressWatch,
    /// What a peer added at run time is validated against: the same rules the
    /// configuration file's peers pass at startup.
    pub(crate) peer_context: crate::validation::PeerContext,
}

impl DaemonState {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        local_as: u32,
        local_bgp_id: Ipv4Addr,
        local_ipv6: Option<Ipv6Addr>,
        cluster_id: Option<u32>,
        confederation_id: Option<u32>,
        peers: &[config::PeerConfig],
        update_senders: HashMap<IpAddr, mpsc::Sender<UpdateMessage>>,
        config_capabilities: Vec<Capability>,
    ) -> Self {
        let rr_clients: HashSet<IpAddr> = peers
            .iter()
            .filter(|p| p.is_rr_client && p.remote_as == local_as)
            .map(|p| p.address)
            .collect();
        let next_hop_self_peers: HashSet<IpAddr> = peers
            .iter()
            .filter(|p| p.next_hop_self)
            .map(|p| p.address)
            .collect();
        let originated_next_hop: HashMap<IpAddr, OriginatedNextHops> = peers
            .iter()
            .filter_map(|p| originated_next_hops(p).map(|o| (p.address, o)))
            .collect();
        let cluster_id = cluster_id.unwrap_or_else(|| u32::from_be_bytes(local_bgp_id.octets()));
        let is_rr = !rr_clients.is_empty();

        // Computed once (rather than inline in each closure below) so the
        // iBGP-guard warning in `effective_role` fires at most once per peer,
        // not once per policy map built from it.
        let peer_roles: HashMap<IpAddr, Role> = peers
            .iter()
            .filter_map(|p| effective_role(p, local_as).map(|r| (p.address, r)))
            .collect();

        let blackhole_sessions: HashMap<IpAddr, PeerBlackhole> = peers
            .iter()
            .map(|p| {
                (
                    p.address,
                    peer_blackhole(p, peer_roles.get(&p.address).copied()),
                )
            })
            .collect();

        let (import_policies, import_policies_v6) = peers
            .iter()
            .map(|p| {
                let role = peer_roles.get(&p.address).copied();
                let (v4, v6) = import_policy_pair(p, local_as, role, None);
                ((p.address, v4), (p.address, v6))
            })
            .unzip();

        // The same peer type as `peer_config_types` below: the OTC added
        // toward a peer outside the confederation carries its identifier.
        let export_peer_type = |p: &config::PeerConfig| {
            config_peer_type(
                local_as,
                p.remote_as,
                p.confederation_member && confederation_id.is_some(),
            )
        };
        let export_policies = peers
            .iter()
            .map(|p| {
                let role = peer_roles.get(&p.address).copied();
                let policy =
                    base_export_policy(p, export_peer_type(p), local_as, confederation_id, role);
                (p.address, policy)
            })
            .collect();

        // There is no separate `export_default_v6` config knob (unlike import,
        // which has `import_default_v6`) — the same `export_default` value
        // governs both address families, mirrored here into its own
        // `Policy<Route<Ipv6Addr>>` since the policy engine is generic per
        // route type, not per peer.
        let export_policies_v6 = peers
            .iter()
            .map(|p| {
                let role = peer_roles.get(&p.address).copied();
                let policy =
                    base_export_policy(p, export_peer_type(p), local_as, confederation_id, role);
                (p.address, policy)
            })
            .collect();

        let adj_ribs_in = peers
            .iter()
            .map(|p| (p.address, AdjRibIn::new(PeerId::from(p.address))))
            .collect();

        let adj_ribs_in_v6 = peers
            .iter()
            .map(|p| (p.address, AdjRibIn::new(PeerId::from(p.address))))
            .collect();

        // A peer's `confederation_member` flag only takes effect when the
        // daemon itself has a `confederation_id` configured — mirrors
        // `effective_confederation_member`'s graceful degradation, without
        // repeating its warning (already logged at session-spawn time,
        // where the full `PeerConfig`/`DaemonConfig` are both in scope).
        let confed_member =
            |p: &config::PeerConfig| p.confederation_member && confederation_id.is_some();

        let peer_config_types = peers
            .iter()
            .map(|p| {
                (
                    p.address,
                    config_peer_type(local_as, p.remote_as, confed_member(p)),
                )
            })
            .collect();

        let (adj_ribs_out, adj_ribs_out_v6) = {
            let mut v4 = HashMap::new();
            let mut v6 = HashMap::new();
            for p in peers {
                let pt = config_peer_type(local_as, p.remote_as, confed_member(p));
                let (aro_v4, aro_v6) = make_adj_ribs_out_pair(
                    PeerId::from(p.address),
                    pt,
                    is_rr.then_some(cluster_id),
                );
                v4.insert(p.address, aro_v4);
                v6.insert(p.address, aro_v6);
            }
            (v4, v6)
        };

        let peer_remote_as = peers.iter().map(|p| (p.address, p.remote_as)).collect();
        // RFC 9234 §5: the Member-AS Numbers of the configured member peers,
        // the same rule as `peer_config_types` (see `refresh_confederation_members`).
        let confederation_members = peers
            .iter()
            .filter(|p| {
                config_peer_type(local_as, p.remote_as, confed_member(p)) == PeerType::ConfedMember
            })
            .map(|p| p.remote_as)
            .collect();

        let shutdown_messages: HashMap<IpAddr, ShutdownMessage> = peers
            .iter()
            .filter_map(|p| p.shutdown_message.as_ref().map(|m| (p.address, m.clone())))
            .collect();

        let stale_route_times = peers
            .iter()
            .map(|p| (p.address, p.stale_route_time))
            .collect();

        let advertisement_intervals = peers
            .iter()
            .filter_map(|p| p.advertisement_interval.map(|i| (p.address, i)))
            .collect();

        let send_rate_limits = peers
            .iter()
            .filter_map(|p| Some((p.address, NonZeroU32::new(p.send_rate_limit?)?)))
            .collect();

        let peer_max_prefixes_v4: HashMap<IpAddr, u32> = peers
            .iter()
            .filter_map(|p| p.max_prefixes_v4.map(|n| (p.address, n)))
            .collect();

        let peer_max_prefixes_v6: HashMap<IpAddr, u32> = peers
            .iter()
            .filter_map(|p| p.max_prefixes_v6.map(|n| (p.address, n)))
            .collect();

        let peer_max_prefixes_restart: HashMap<IpAddr, u16> = peers
            .iter()
            .filter_map(|p| {
                p.max_prefixes_restart
                    .filter(|&r| r > 0)
                    .map(|r| (p.address, r))
            })
            .collect();

        // `WatchPeers`: 1024 signals. A subscriber that falls further behind
        // loses the oldest and nothing else: it reads the peers' state, not
        // the signals, and finds a lost removal by the peer's absence.
        let (peer_tx, _) = broadcast::channel(1024);

        let rib = Arc::new(RibSnapshot {
            loc_rib: LocRib::new(),
            loc_rib_v6: LocRib::new(),
            originated_routes: BTreeSet::new(),
            originated_routes_v6: BTreeSet::new(),
            local_as,
            local_bgp_id,
            local_ipv6,
            peer_remote_as,
            peer_types: HashMap::new(),
            established_at: HashMap::new(),
            hold_times: HashMap::new(),
            prefixes_received: HashMap::new(),
            prefixes_advertised: HashMap::new(),
            local_addrs: HashMap::new(),
            next_hop_self_peers,
            originated_next_hop,
            rr_clients,
            cluster_id,
            confederation_id,
            confederation_members,
            peer_bgp_ids: HashMap::new(),
            eor_received: HashSet::new(),
            eor_received_v6: HashSet::new(),
            gr_capable_peers: HashMap::new(),
            gr_advertised_peers: HashSet::new(),
            gr_peer_restarting: HashSet::new(),
            peer_roles,
            negotiated_roles: HashMap::new(),
            opened_without_capabilities: HashSet::new(),
            send_rate_limits,
        });

        let mut policy_ledger = PolicyLedger::default();
        for p in peers {
            policy_ledger.define_from_file(p.address, policy_defaults(p, local_as));
        }

        Self {
            rib,
            originated_attrs: RareAttrsInterner::new(),
            originated_records: RecordTable::new(),
            received_attrs: RareAttrsInterner::new(),
            route_activity: crate::route_log::RouteActivity::default(),
            originated_limit: super::originated_limit::OriginatedLimit::unlimited(),
            peer_conditions: Arc::new(super::peer_conditions::PeerConditions::new(
                config::DEFAULT_PEER_DOWN_AFTER,
                peers.iter().map(|p| p.address),
            )),
            recent_urgent: super::recent_urgent::RecentUrgent::default(),
            recent_urgent_v6: super::recent_urgent::RecentUrgent::default(),
            recent_withdrawn: super::recent_urgent::RecentUrgent::default(),
            recent_withdrawn_v6: super::recent_urgent::RecentUrgent::default(),
            bmp: Arc::new(crate::bmp::Stations::new(0)),
            import_policies,
            import_policies_v6,
            export_policies,
            export_policies_v6,
            adj_ribs_in,
            adj_ribs_out: adj_ribs_out.into_iter().collect(),
            adj_ribs_in_v6,
            adj_ribs_out_v6: adj_ribs_out_v6.into_iter().collect(),
            peer_config_types,
            update_senders: update_senders.into_iter().collect(),
            config_capabilities,
            negotiated_max_len: Default::default(),
            ipv4_capable_peers: Default::default(),
            ipv6_capable_peers: Default::default(),
            unnegotiated_log: super::family_gate::DiscardLog::default(),
            ignored_nlri_log: super::family_gate::DiscardLog::default(),
            refused_log: std::sync::Mutex::default(),
            message_log: std::sync::Mutex::default(),
            rib_gauges: Default::default(),
            four_byte_peers: Default::default(),
            route_refresh_peers: Default::default(),
            mrai: MraiTracker::new(),
            mrai_v6: MraiTracker::new(),
            mrai_wake: Arc::default(),
            closing: ClosingSessions::default(),
            outbound: Default::default(),
            outbound_generation: 0,
            export_config_generations: peers
                .iter()
                .zip(1_u64..)
                .map(|(p, generation)| (p.address, generation))
                .collect(),
            export_config_generation: peers.len() as u64,
            room: Arc::default(),
            hold_limits: HoldLimits::default(),
            stale_withdrawals_most: super::stale_window::STALE_WITHDRAWALS_MOST,
            unqueued_stops: Default::default(),
            pending_decisions: Default::default(),
            pending_decisions_v6: Default::default(),
            pending_removal: Default::default(),
            dead_sessions: watch::Sender::default(),
            session_restarts: super::session_restarts::SessionRestarts::default(),
            session_peers: peers.iter().map(|p| (p.address, p.clone())).collect(),
            removal_torn_down: HashSet::new(),
            stale_route_times,
            advertisement_intervals,
            gr: GracefulRestartState::new(),
            established_peers: EstablishedPeers::default(),
            selection_deferral: SelectionDeferral::disabled(),
            startup_gate: StartupGate::NotEnabled,
            replay_timed_out: watch::Sender::default(),
            close_drains: CloseDrains::new(),
            shutdown_messages: shutdown_messages.into_iter().collect(),
            peer_max_prefixes_v4: peer_max_prefixes_v4.into_iter().collect(),
            peer_max_prefixes_v6: peer_max_prefixes_v6.into_iter().collect(),
            peer_max_prefixes_restart: peer_max_prefixes_restart.into_iter().collect(),
            max_prefix_idle: Default::default(),
            max_prefix_latched: Default::default(),
            prefix_restarts: super::prefix_restarts::PrefixRestarts::new(peers),
            route_watchers: super::route_watch::RouteWatchers::default(),
            peer_tx,
            peer_persistence: PeerPersistence::default(),
            sidecar: None,
            handler_panics: crate::management::HandlerPanics::default(),
            first_open_may_preserve: false,
            policy_ledger,
            instance_id: DaemonInstanceId::generate(),
            fib_manager: None,
            displacements: Default::default(),
            rpki: None,
            rov_reject: None,
            rov_reject_export: None,
            blackhole_sessions: blackhole_sessions.into_iter().collect(),
            blackholes: BlackholeBooks::default(),
            oracle_v4: Arc::new(AlwaysReachable),
            oracle_v6: Arc::new(AlwaysReachable),
            own_addresses: super::own_addresses::OwnAddressWatch::default(),
            // The daemon sets the rest from its configuration; see
            // `bootstrap`.
            peer_context: crate::validation::PeerContext {
                local_as,
                confederation_id,
                graceful_restart_time: 0,
            },
        }
    }

    /// Turns on RFC 6811 reject-Invalid: appends the term to every configured
    /// peer's IPv4 and IPv6 import policy, and records `rtr` so peers added
    /// later get it too.
    ///
    /// Called once, right after the RTR client is spawned — `DaemonState::new`
    /// itself takes no RPKI parameter, since the RTR handle isn't available
    /// until after construction and threading it through would touch this
    /// struct's many existing test call sites.
    pub(crate) fn install_rpki_import_terms(&mut self, rtr: &ironbgp_rpki::RtrHandle) {
        let local_as = Asn::new(self.rib.local_as);
        for policy in self.import_policies.values_mut() {
            install_rov_import_term(policy, rtr, local_as);
        }
        for policy in self.import_policies_v6.values_mut() {
            install_rov_import_term(policy, rtr, local_as);
        }
        self.rov_reject = Some(rtr.clone());
    }

    /// Turns on RFC 8893 egress origin validation: appends the term that
    /// withholds Invalid routes to every configured peer's IPv4 and IPv6
    /// export policy, after the terms already there, and records `rtr` so
    /// peers added later get it too.
    pub(crate) fn install_rpki_export_terms(&mut self, rtr: &ironbgp_rpki::RtrHandle) {
        let public_as = self.rib.public_as();
        for policy in self.export_policies.values_mut() {
            install_rov_export_term(policy, rtr, public_as);
        }
        for policy in self.export_policies_v6.values_mut() {
            install_rov_export_term(policy, rtr, public_as);
        }
        let peers: Vec<IpAddr> = self.export_policies.keys().copied().collect();
        for peer in peers {
            self.bump_export_config(peer);
        }
        self.rov_reject_export = Some(rtr.clone());
    }
}

#[cfg(test)]
mod peer_map_tests {
    use super::{PeerMap, PeerSet};
    use std::hash::BuildHasher;
    use std::net::{IpAddr, Ipv4Addr};

    /// ADR-092: the peer maps' hasher is keyed at random, like the standard
    /// one, so the hash of an address cannot be known before the process
    /// starts. Control: with a fixed-key hasher
    /// (`BuildHasherDefault<ahash::AHasher>`) every map hashes alike, and
    /// this fails.
    #[test]
    fn peer_maps_are_keyed_at_random() {
        let address = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        let hashes: std::collections::BTreeSet<u64> = (0..8)
            .map(|_| BuildHasher::hash_one(PeerMap::<u8>::default().hasher(), address))
            .chain((0..8).map(|_| BuildHasher::hash_one(PeerSet::default().hasher(), address)))
            .collect();
        assert!(hashes.len() > 1, "every peer map hashed {address} alike");
    }
}
