//! BGP daemon core: routing state, event dispatch, and session management.
//!
//! The modules are arranged along ports-and-adapters lines:
//!
//! | Layer | Modules |
//! |---|---|
//! | Domain rules (no I/O) | `peering`, `ingress`, `blackhole`, `closing`, `gr_rules`, `stale_timer` |
//! | State and use cases | `state`, `rib_snapshot`, `peer_stats`, `peer`, `route`, `import`, `fib`, `policy`, `policy_store`, `origination`, `originated_limit`, `peer_conditions`, `recent_urgent`, `gr`, `deferral`, `startup_gate`, `replay`, `outbound_queue`, `pump`, `export_status` |
//! | Driving adapters | `event_loop` (sessions and timers), `command` (management port), `rpki_feed` |
//! | Composition root | `bootstrap` |
//!
//! The composition root hands every long-lived task to [`crate::supervision`],
//! which owns the failure policy and the health report.
//!
//! The driven ports are the traits `SessionHandle`, `ApplyFibChange` and
//! `NextHopOracle`. [`DaemonState`] is declared in `state`; each use-case module
//! adds its own `impl DaemonState` block.
//!
//! The layering is not yet strict:
//!
//! - the state layer builds `proto` event messages and holds session `mpsc`
//!   senders directly;
//! - `peer` also hosts the BGP listener and command processor tasks;
//! - `capabilities` mixes OPEN capability construction with the listener's
//!   TCP MD5 keys.
//!
//! The `use` list below is the shared prelude: older submodules pull it in with
//! `use super::*`. Newer ones import what they need directly.

use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::Instant,
};

use ironbgp_policy::{Decision, Policy};
#[cfg(test)]
use ironbgp_rib::RouteBuilder;
use ironbgp_rib::{
    AdjRibIn, AdjRibOut, AttrRecord, BestPathChange, LocRib, PeerId, RecordSet, Route, RouteAttrs,
    RouteRef, SharedRoute, oracle::NextHopOracle,
};
use ironbgp_session::{
    message::{
        Capability, CeaseError, GracefulRestartFamily, MessageSizeLimit, MpReachNlri,
        MpUnreachNlri, NotificationError, NotificationMessage, PathAttribute, Prefix,
        UpdateMessage, UpdateMsgError,
    },
    transport::{
        CloseDrains, SendHoldTime, SessionCommand, SessionConfig, SessionEvent, SessionHandle,
        TerminationReason,
        listener::{BgpListener, Inbound, ListenerKeys, ListenerProtection},
        tcp_md5::{KernelTcpMd5, Md5Enforcement, TcpMd5Auth, TcpMd5Port},
        ttl::{GtsmHops, SessionTtl},
    },
};
use ironbgp_types::{
    AfiSafi, AsPath, Asn, LocalPref, Med, NextHop, Nlri, Origin, PartialBits, PeerType, Role,
    UnknownAttribute,
};
use tokio::sync::{RwLock, mpsc};

use crate::outbound::{
    PrefixDecision, PrefixDecisionV6, propagate_prefix_replacing, propagate_prefix_v6_replacing,
};
use crate::persistence::{DynamicPeerStore, Persistence, report_unsaved_change};
use crate::{config, proto};

// Production modules. The layer each belongs to is in the table above.
mod advertised_next_hop;
mod blackhole;
mod bootstrap;
mod capabilities;
mod closing;
mod command;
mod connection_routes;
mod deferral;
mod displaced;
pub(in crate::daemon) mod event_loop;
pub(crate) mod export_status;
pub(crate) mod family_gate;
mod fib;
mod gr;
mod gr_local;
mod gr_rules;
mod import;
mod ingress;
mod last_acts;
mod listener_outage;
mod max_prefix_cease;
mod mrai;
#[cfg(test)]
pub(crate) mod mutants;
pub(crate) mod originated_limit;
mod origination;
pub(crate) mod outbound_queue;
pub(crate) mod overlap;
mod own_addresses;
mod peer;
pub(crate) mod peer_conditions;
mod peer_stats;
mod peering;
mod policy;
mod policy_store;
#[cfg(test)]
mod prefix_restart_tests;
mod prefix_restarts;
mod pump;
pub(crate) mod recent_urgent;
mod refused_routes;
mod repeated_messages;
mod replay;
mod rib_snapshot;
mod route;
mod route_refresh;
pub(crate) mod route_watch;
mod rpki_feed;
mod send_limit;
mod session_log;
mod session_queue;
mod session_restarts;
mod shutdown;
mod stale_timer;
mod stale_window;
mod start_peer;
mod startup_gate;
mod state;
mod unqueued_stops;
mod walk;

pub(crate) use origination::Class;
pub(crate) use outbound_queue::{HoldBudget, HoldLimits, TIME_CHECK};
pub(crate) use start_peer::StartPeerError;
pub(crate) use startup_gate::ReplayOutcome;

// Test modules. `tests` groups the topic suites and holds shared fixtures; the
// rest are per-issue regression suites.
#[cfg(test)]
mod import_reject_tests;
// Issue #235: failure classes, task supervision and readiness.
#[cfg(test)]
mod supervision_tests;
#[cfg(test)]
mod tests;
// Issue #138: announcements dropped before import policy still withdraw the
// peer's older route.
#[cfg(test)]
mod as_content_tests;
#[cfg(test)]
mod fib_change_tests;
#[cfg(test)]
mod ignored_nlri_tests;
#[cfg(test)]
mod ingress_drop_tests;
// Issue #651: announcements refused for a fault are counted, and their log
// lines are bounded.
#[cfg(test)]
mod ipv4_afi_gate_tests;
#[cfg(test)]
mod refused_routes_tests;
#[cfg(test)]
mod repeated_messages_tests;
// ADR-057: routes of a family the session did not negotiate are discarded.
#[cfg(test)]
mod last_feasible_tests;
#[cfg(test)]
mod listener_md5_tests;
#[cfg(all(test, target_os = "linux"))]
mod listener_outage_tests;
#[cfg(test)]
mod mrai_all_paths_tests;
#[cfg(test)]
mod mrai_flush_tests;
#[cfg(test)]
mod mrai_gate_cost_tests;
#[cfg(test)]
mod mrai_timing_tests;
#[cfg(test)]
mod originate_next_hop_v6_tests;
// Issue #323: an originated route is not installed, and what it displaces is
// removed.
#[cfg(test)]
pub(crate) mod originated_fib_tests;
// Issue #530: the MED of an originated route is sent to external peers.
#[cfg(test)]
mod changes_first_tests;
#[cfg(test)]
mod originated_med_tests;
#[cfg(test)]
mod originated_next_hop_setting_tests;
#[cfg(test)]
mod originated_peer_next_hop_tests;
#[cfg(test)]
mod send_limit_tests;
#[cfg(test)]
mod session_next_hop_tests;
#[cfg(test)]
mod unnegotiated_family_tests;
#[cfg(test)]
mod urgent_tests;
// ADR-025: originated routes share equal attribute sets; the wire is unchanged.
#[cfg(test)]
mod origination_interning_tests;
#[cfg(test)]
mod peer_slot_tests;
#[cfg(test)]
mod received_interning_tests;
#[cfg(test)]
mod shared_attrs_tests;
// Issue #160: session loss must withdraw or replace routes in both families.
#[cfg(test)]
mod session_log_tests;
#[cfg(test)]
mod session_loss_tests;
#[cfg(test)]
mod watch_families_tests;
// Issue #178: UPDATEs stay within the negotiated maximum message size.
#[cfg(test)]
mod update_size_tests;
// Issue #222: a route too large for one UPDATE.
#[cfg(test)]
mod oversized_route_tests;
// Issues #81 and #82: BLACKHOLE authorization and import eligibility through
// Graceful Restart.
#[cfg(test)]
mod blackhole_tests;
#[cfg(test)]
mod issue_81_82_tests;
// Hold times of whole-table operations at scale (#107); ignored by default.
#[cfg(test)]
mod lock_hold_survey_tests;
// An event batch's flush pumps for one budget (#107, ADR-071).
#[cfg(test)]
mod flush_budget_tests;
#[cfg(test)]
mod outbound_gauge_cost_tests;
// Every hold of the state lock, by kind, at table scale (#107); ignored.
#[cfg(test)]
mod hold_envelope_tests;
// Issue #68: conventional-GR stale routes keep their ordinary preference.
#[cfg(test)]
mod gr_preference_tests;
// Issue #69: RFC 4456 §9 reflected-route tie-breakers through ingestion.
#[cfg(test)]
mod rr_tie_break_tests;
// Issues #177 / #135: RFC 4456 §8 attributes are added on reflection.
#[cfg(test)]
mod rr_reflection_tests;

#[cfg(test)]
mod rr_loop_tests;
// Issue #168: RFC 4456 §6 non-client split-horizon on every send path.
#[cfg(test)]
mod rr_split_horizon_tests;
// Issue #159: UPDATEs sent to a peer, applied in order, match its Adj-RIB-Out.
#[cfg(test)]
mod outbound_order_tests;

#[cfg(test)]
mod route_refresh_tests;
// Issue #203: which session losses retain routes, by RFC 8538 "N" bit.
#[cfg(test)]
mod gr_notification_tests;
// Issue #173: a reset decided on late does not end the session after.
#[cfg(test)]
mod late_reset_tests;
// Issue #181: still-stale routes on a consecutive restart.
#[cfg(test)]
mod gr_consecutive_restart_tests;
// Issue #546: the restarting speaker defers selection, not only export.
#[cfg(test)]
mod deferred_selection_tests;
// Every feature at once, both families, against an independent model.
#[cfg(test)]
mod system_model_tests;
// Issue #673: the parts of ADR-101's mechanism, one at a time.
#[cfg(test)]
mod overlap_tests;
#[cfg(test)]
mod own_addresses_tests;
// Issue #607: no gap in coverage while one block replaces another.
#[cfg(test)]
mod transient_coverage_tests;
// Issue #171: nothing from a session the daemon is ending changes state.
#[cfg(test)]
mod closing_session_tests;
// A peer whose queue is full gets the change once there is room, unreset (#281).
#[cfg(test)]
mod stalled_peer_tests;
// Issue #532: a session that takes no commands holds up no other peer.
#[cfg(test)]
mod stuck_session_tests;
// A session over its prefix limit leaves nothing behind.
#[cfg(test)]
mod max_prefix_teardown_tests;
// And with the RFC 8538 "N" bit, says so with a Hard Reset.
#[cfg(test)]
mod max_prefix_hard_reset_tests;
// Issue #170: a peer added through AddPeer is held to the limits it gives.
#[cfg(test)]
mod addpeer_max_prefix_tests;
// And has every other setting it gives, also after a restart.
#[cfg(test)]
mod addpeer_settings_tests;
// Issue #182: AddPeer answers once the peer is saved and added, or says why
// not.
#[cfg(test)]
mod addpeer_reply_tests;
// Issue #216: the RFC 8538 stale timer.
#[cfg(test)]
mod gr_stale_timer_tests;
// A stale route refreshed in MP_REACH_NLRI survives End-of-RIB (RFC 4724 §4.2).
#[cfg(test)]
mod gr_mp_refresh_tests;
// Re-establishment frees the replaced Adj-RIBs-Out off the state lock.
#[cfg(test)]
mod retire_on_establish_tests;
// Issue #237: sessions held until the controller has replayed.
#[cfg(test)]
mod replay_tests;
// Issue #569: F = 1 after a crash by configuration, given at the replay.
#[cfg(test)]
mod replay_forwarding_tests;
// Issue #282: End-of-RIB waits for CompleteReplay, not the replay timeout.
#[cfg(test)]
mod export_status_tests;
#[cfg(test)]
mod replay_end_of_rib_tests;
// Issue #217: what a removed peer is told, by the RFC 8538 "N" bit.
#[cfg(test)]
mod remove_peer_hard_reset_tests;
// Issue #215: stale routes the new session does not preserve.
#[cfg(test)]
mod gr_forwarding_state_tests;
// RFC 4724 §4.1: the Forwarding State bit ironbgpd sends.
#[cfg(test)]
mod gr_f_bit_tests;
// Issue #218: a handshake that fails during the restart window.
#[cfg(test)]
mod gr_handshake_failure_tests;
// Sessions the daemon resets on its own authority must reconnect.
#[cfg(test)]
mod session_restart_tests;
// RemovePeer must end the peer's session and forwarding tasks.
#[cfg(test)]
mod session_retire_tests;
// Shutdown waits for retired sessions' connections to close (ADR-058, #344).
#[cfg(test)]
mod shutdown_drain_tests;
// A new session is sent nothing built for the one it replaced (#281).
#[cfg(test)]
mod session_isolation_tests;
// Issue #223: a session task that dies while its peer stays configured.
#[cfg(test)]
mod session_task_death_tests;
// Peers get the whole, latest table whatever the queue holds (#281).
#[cfg(test)]
mod outbound_model_tests;
#[cfg(test)]
mod outbound_pacing_tests;
// The pump's hold budget and UPDATE packing (ADR-068).
#[cfg(test)]
mod outbound_packing_tests;

pub(crate) use advertised_next_hop::{Unmet, UnmetNextHop};
pub(crate) use bootstrap::{Exit, run};
#[cfg(test)]
pub(crate) use command::accepting_processor;
pub(crate) use command::{AddPeerError, DaemonCommand};
pub(crate) use peering::policy_defaults;
pub(crate) use policy_store::{
    PolicyChange, PolicyChangeError, change_policy, list_stored_policies,
};
use rib_snapshot::originated_next_hops;
pub(crate) use rib_snapshot::{OriginatedNextHops, RibSnapshot};
pub(crate) use state::DaemonState;

// Re-exports so that sibling submodules using `use super::*` can call
// items defined in other sibling submodules.
use blackhole::{BlackholeBook, BlackholeBooks, BlackholeChange, PeerBlackhole};
use capabilities::{Md5Keys, SpawnConfig, peer_session, remove_listener_key, set_listener_key};
use event_loop::forward_events;
use fib::changed_nlris;
use import::{
    ImportPipeline, ImportTally, RibEffects, import_announcement, import_ineligible,
    reapply_import_policy_except, retire_routes, withdraw_route,
};
use ingress::{
    Disposition, IgnoredNlri, IngressDrop, IngressGate, ReflectionLoop, treat_as_withdraw,
};
use max_prefix_cease::max_prefix_cease;
use peering::{
    config_peer_type, effective_confederation_member, effective_role, effective_session_as,
    make_adj_ribs_out_pair, peer_blackhole,
};
use policy_store::forget_removed_peer;
use refused_routes::{Cause, Refused};

// Used only by the test suites.
#[cfg(test)]
use crate::fib as crate_fib;
#[cfg(test)]
use bootstrap::build_started_daemon as build_daemon;
#[cfg(test)]
use capabilities::build_local_capabilities;
#[cfg(test)]
use event_loop::{handle_session_terminated, run_event_loop};
#[cfg(test)]
use gr::GracefulRestartState;
#[cfg(test)]
use import::reapply_without_blackholes;
#[cfg(test)]
use ironbgp_policy::{BgpRoute, DefaultAction};
#[cfg(test)]
use ironbgp_rib::oracle::AlwaysReachable;
#[cfg(test)]
use mrai::MraiTracker;
#[cfg(test)]
use peer::run_command_processor;
#[cfg(test)]
use peering::{install_otc_import_term, resolve_export_default, resolve_import_default};
#[cfg(test)]
use route::handle_update;
#[cfg(test)]
use rpki_feed::{RovPolicy, install_rpki};
#[cfg(test)]
use tests::must_v4;
#[cfg(test)]
use tokio::sync::watch;

/// Synthetic `PeerId` used as the source for locally originated routes.
///
/// Must not collide with any real peer address. `0.0.0.0` is unassignable as
/// a BGP peer, so it is safe as a sentinel here.
pub(crate) const LOCAL_ORIGIN_PEER: Ipv4Addr = Ipv4Addr::UNSPECIFIED;

#[cfg(test)]
pub(crate) use mrai::MRAI;
pub(crate) use mrai::{MAX_ADVERTISEMENT_INTERVAL_SECS, MraiInstant};
