// daemon/gr_local.rs — RFC 4724 rules for the Graceful Restart bits our own
// OPENs carry.
//
// Pure: no I/O and no daemon state. `gr_rules.rs` is the other direction, the
// capability a peer sends.

use std::collections::HashSet;
use std::net::IpAddr;

pub(crate) use crate::config::CrashForwarding;
pub(crate) use crate::planned_restart::PreviousStop;
pub(crate) use crate::restart_marker::Detection;

/// RFC 4724 §3: the Restart State ("R") bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RestartState {
    /// "the BGP speaker has restarted": R is set.
    Restarted,
    /// R is clear.
    NotRestarted,
}

/// RFC 4724 §3: the Forwarding State ("F") bit, "whether the forwarding state
/// for routes that were advertised with the given AFI and SAFI has indeed been
/// preserved during the previous BGP restart".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ForwardingState {
    /// F is set: the peer keeps the routes it retained for us until our
    /// End-of-RIB.
    Preserved,
    /// F is clear: the peer removes them at once (§4.2).
    NotPreserved,
}

/// Whether this process has had an Established session with a peer.
///
/// It separates a peer that may still hold routes an earlier process sent from
/// one whose retained routes, if any, this process sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SessionHistory {
    NeverEstablished,
    EstablishedSinceStart,
}

/// The R and F bits of one OPEN. F is the same for every family listed:
/// nothing ironbgpd does keeps one family's routes and not the other's.
///
/// A value comes from [`for_open`](Self::for_open) or
/// [`RE_ESTABLISHING`](Self::RE_ESTABLISHING).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LocalRestartBits {
    restart: RestartState,
    forwarding: ForwardingState,
}

impl LocalRestartBits {
    /// For a session with a peer this process has already had one with.
    ///
    /// The process has kept running since, and with it the kernel routes, so
    /// forwarding state is preserved (RFC 8538 §4: speakers SHOULD set F once
    /// re-established). It has not restarted since that session, so R is clear
    /// (RFC 4724 §4.2).
    pub(super) const RE_ESTABLISHING: Self = Self {
        restart: RestartState::NotRestarted,
        forwarding: ForwardingState::Preserved,
    };

    /// For a session with a peer of the given history. `restart` says whether
    /// the process counts itself as restarted, which matters only until the
    /// first Established session. `first_open` is the F bit until then:
    /// [`ForwardingState::NotPreserved`] unless [`first_open_forwarding`]
    /// allowed it.
    ///
    /// By default F is clear until then, whatever `restart` says: startup
    /// removes the kernel routes a previous run installed, so RFC 4724 §4.1
    /// does not allow F ("can be set only if the forwarding state has indeed
    /// been preserved for that address family during the restart"). A clear F
    /// bit is also right where there was no previous run, as the peer then
    /// retains nothing.
    pub(super) fn for_open(
        history: SessionHistory,
        restart: RestartState,
        first_open: ForwardingState,
    ) -> Self {
        match history {
            SessionHistory::NeverEstablished => Self {
                restart,
                forwarding: first_open,
            },
            SessionHistory::EstablishedSinceStart => Self::RE_ESTABLISHING,
        }
    }

    pub(super) fn restart(self) -> RestartState {
        self.restart
    }

    pub(super) fn forwarding(self) -> ForwardingState {
        self.forwarding
    }
}

/// The F bit of each OPEN before the first Established session with a peer.
///
/// Set only when the operator allowed it (`forwarding_state_after_restart`,
/// which validation refuses unless `fib_install = false` and
/// `shutdown_mode = "retain"`) **and** the previous process stopped for a
/// planned restart. RFC 4724 §4.1: "Unless allowed via configuration, the
/// "Forwarding State" bit for an address family in the capability can be set
/// only if the forwarding state has indeed been preserved", and "If one wants
/// to apply graceful restart only when the restart is planned (as opposed to
/// both planned and unplanned restart), then one way to accomplish this would
/// be to set the Forwarding State bit to 1 after a planned restart, and to 0
/// in all other cases." ADR-027.
///
/// Or, ADR-073: the operator allowed it after any restart
/// (`forwarding_state_after_crash = "store"`, with the same conditions)
/// **and** this start read the originated-route store intact before any
/// session, so the forwarding state of the routes the previous process
/// originated "has indeed been preserved" (§4.1): this process holds it,
/// marked stale, until the controller's replay replaces it.
///
/// Or, ADR-073's amendment (option 2): the operator allowed it after any
/// restart by configuration alone (`forwarding_state_after_crash =
/// "replay"`, §4.1 "Unless allowed via configuration", with the same
/// conditions) **and** the controller's `CompleteReplay` released the replay
/// hold before any session started. Then each session's initial update is
/// the whole replayed set, and its End-of-RIB follows it (ADR-062), so a
/// peer's End-of-RIB sweep (§4.2) removes exactly what the controller did not
/// replay. A hold the timeout released gives F = 0: sessions then start
/// before the replay is known to be complete.
pub(super) fn first_open_forwarding(
    after_restart: bool,
    previous: PreviousStop,
    after_crash: CrashForwarding,
    store: StoreRead,
    replay: Replay,
) -> ForwardingState {
    let planned = after_restart && previous == PreviousStop::Planned;
    let preserved = after_crash == CrashForwarding::Store && store == StoreRead::Intact;
    let configured = after_crash == CrashForwarding::Replay;
    #[cfg(test)]
    let configured =
        configured || super::mutants::active(super::mutants::Mutant::ClaimWithoutSetting);
    let replayed = configured && replay == Replay::CompletedBeforeSessions;
    if planned || preserved || replayed {
        ForwardingState::Preserved
    } else {
        ForwardingState::NotPreserved
    }
}

/// The R bit of each OPEN before the first Established session with a peer:
/// whether this start counts itself as a restart (ADR-027's amendment, #531).
///
/// RFC 4724 §4.1: "To re-establish the session with its peer, the Restarting
/// Speaker MUST set the "Restart State" bit in the Graceful Restart
/// Capability of the OPEN message", a "Restarting Speaker" being "a router
/// whose BGP has restarted" (§4), planned or not. §4.2: the bit "MUST NOT be
/// set unless the Receiving Speaker has restarted". RFC 8538 does not amend
/// either clause.
///
/// A start counts as a restart when the restart marker says a previous BGP
/// instance of this speaker ran (`crate::restart_marker`), or when the
/// operator forces it, `restarting = true`. A first start, and a start whose
/// detection is unavailable, give R = 0: the second is a fallback, not a
/// claim that the start is a first one.
///
/// F is decided apart ([`first_open_forwarding`]): R says the speaker
/// restarted, F that its forwarding state was preserved (ADR-027). So F = 1
/// with R = 0 is possible when detection is unavailable, or on a first start
/// in `"replay"` mode.
pub(super) fn first_open_restart(configured: bool, detection: Detection) -> RestartState {
    let restarted = configured || detection.restarted();
    #[cfg(test)]
    let restarted = {
        use super::mutants::{Mutant, active};
        if active(Mutant::RestartOnlyWhenConfigured) {
            configured
        } else if active(Mutant::RestartWithoutMarker) {
            restarted || detection == Detection::FirstStart
        } else if active(Mutant::RestartWhenDetectionUnavailable) {
            restarted || detection == Detection::Unavailable
        } else {
            restarted
        }
    };
    if restarted {
        RestartState::Restarted
    } else {
        RestartState::NotRestarted
    }
}

/// The F bit of each OPEN before the first Established session with a peer,
/// for each way the replay hold can end: decided once at startup by
/// [`first_open_forwarding`], and picked for each session as it is spawned or
/// started (`StartupGate::replay`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FirstOpenForwarding {
    /// Until `CompleteReplay` has released the hold, and for good if the
    /// timeout released it instead.
    pub(super) otherwise: ForwardingState,
    /// Once `CompleteReplay` has released the hold before any session.
    pub(super) replayed: ForwardingState,
}

impl FirstOpenForwarding {
    /// Whether a first OPEN may set F, however the replay hold ends: then a
    /// peer may still hold an earlier process's routes stale, and a first
    /// session's window for their withdrawals opens (#703, ADR-103).
    ///
    /// Decided at start, not per session: with `replayed` preserved and the
    /// hold ended by its timeout, the OPEN sent F = 0, the peer removed its
    /// stale routes at once (RFC 4724 §4.2), and the window opens all the
    /// same. That is harmless: a withdrawal of a route the peer does not hold
    /// removes nothing (RFC 4271 §9), and the window's bound limits them.
    pub(super) fn may_preserve(self) -> bool {
        [self.otherwise, self.replayed].contains(&ForwardingState::Preserved)
    }

    pub(super) fn for_replay(self, replay: Replay) -> ForwardingState {
        match replay {
            Replay::CompletedBeforeSessions => self.replayed,
            Replay::NotCompletedBeforeSessions => self.otherwise,
        }
    }
}

/// The same F bit however the hold ends.
impl From<ForwardingState> for FirstOpenForwarding {
    fn from(f: ForwardingState) -> Self {
        Self {
            otherwise: f,
            replayed: f,
        }
    }
}

/// What this start found in the originated-route store (ADR-073).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoreRead {
    /// Read whole and intact before any session.
    Intact,
    /// Missing, damaged, unreadable, or not looked at (the setting is off).
    NotIntact,
}

/// How the replay hold (`replay_timeout`) ended, as far as a session about to
/// be started can tell (ADR-073's amendment).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Replay {
    /// `CompleteReplay` released the hold: no session had started before it.
    CompletedBeforeSessions,
    /// Still holding, released by the timeout, or no hold at all.
    NotCompletedBeforeSessions,
}

/// The peers this process has had an Established session with.
///
/// Entries outlive `RemovePeer`: adding the peer again, as when rotating its
/// TCP MD5 key, does not restart the process.
#[derive(Debug, Default)]
pub(super) struct EstablishedPeers(HashSet<IpAddr>);

impl EstablishedPeers {
    pub(super) fn record(&mut self, peer: IpAddr) {
        self.0.insert(peer);
    }

    pub(super) fn history(&self, peer: IpAddr) -> SessionHistory {
        if self.0.contains(&peer) {
            SessionHistory::EstablishedSinceStart
        } else {
            SessionHistory::NeverEstablished
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #703: a first session's window opens if either way the hold can end
    /// lets the first OPEN set F, including `replayed` alone with the hold
    /// then ended by its timeout (F = 0 sent): harmless, and pinned here.
    #[test]
    fn a_first_window_opens_if_either_end_of_the_hold_may_set_f() {
        use ForwardingState::{NotPreserved, Preserved};
        for (otherwise, replayed, opens) in [
            (NotPreserved, NotPreserved, false),
            (NotPreserved, Preserved, true),
            (Preserved, NotPreserved, true),
            (Preserved, Preserved, true),
        ] {
            let f = FirstOpenForwarding {
                otherwise,
                replayed,
            };
            assert_eq!(f.may_preserve(), opens, "{f:?}");
            // The timeout case: the OPEN sent F = 0, yet the window opens.
            if (otherwise, replayed) == (NotPreserved, Preserved) {
                assert_eq!(
                    f.for_replay(Replay::NotCompletedBeforeSessions),
                    NotPreserved
                );
            }
        }
    }

    #[test]
    fn nothing_is_preserved_before_the_first_established_session() {
        for restart in [RestartState::Restarted, RestartState::NotRestarted] {
            let bits = LocalRestartBits::for_open(
                SessionHistory::NeverEstablished,
                restart,
                ForwardingState::NotPreserved,
            );
            assert_eq!(bits.forwarding(), ForwardingState::NotPreserved);
            assert_eq!(bits.restart(), restart);
        }
    }

    #[test]
    fn after_an_established_session_state_is_preserved_and_not_restarted() {
        for restart in [RestartState::Restarted, RestartState::NotRestarted] {
            for first_open in [ForwardingState::Preserved, ForwardingState::NotPreserved] {
                let bits = LocalRestartBits::for_open(
                    SessionHistory::EstablishedSinceStart,
                    restart,
                    first_open,
                );
                assert_eq!(bits.forwarding(), ForwardingState::Preserved);
                assert_eq!(bits.restart(), RestartState::NotRestarted);
            }
        }
    }

    /// ADR-027: the configured first-open F bit reaches the OPEN before the
    /// first Established session, and `restart` still governs only R.
    #[test]
    fn a_planned_restart_with_the_setting_claims_preserved_forwarding_on_the_first_open() {
        for restart in [RestartState::Restarted, RestartState::NotRestarted] {
            let bits = LocalRestartBits::for_open(
                SessionHistory::NeverEstablished,
                restart,
                ForwardingState::Preserved,
            );
            assert_eq!(bits.forwarding(), ForwardingState::Preserved);
            assert_eq!(bits.restart(), restart);
        }
    }

    /// RFC 4724 §4.1: F after a planned restart "and to 0 in all other
    /// cases"; and without the operator's configuration, never.
    #[test]
    fn first_open_forwarding_needs_both_the_setting_and_a_planned_restart() {
        use PreviousStop::{Planned, Unknown};
        for (allowed, previous, expected) in [
            (true, Planned, ForwardingState::Preserved),
            (true, Unknown, ForwardingState::NotPreserved),
            (false, Planned, ForwardingState::NotPreserved),
            (false, Unknown, ForwardingState::NotPreserved),
        ] {
            assert_eq!(
                first_open_forwarding(
                    allowed,
                    previous,
                    CrashForwarding::Off,
                    StoreRead::NotIntact,
                    Replay::NotCompletedBeforeSessions
                ),
                expected,
                "allowed = {allowed}, previous = {previous:?}"
            );
        }
    }

    /// ADR-073 and its amendment, every combination: F needs a setting
    /// **and** its condition. The planned-restart record for one; for the
    /// crash setting, the store read intact in `"store"` mode, and
    /// `CompleteReplay` before any session in `"replay"` mode. A store read
    /// intact is no ground in `"replay"` mode, nor a replay in `"store"` mode,
    /// and with the setting off neither is (RFC 4724 §4.1: "Unless allowed
    /// via configuration, the "Forwarding State" bit ... can be set only if
    /// the forwarding state has indeed been preserved").
    #[test]
    fn first_open_forwarding_after_a_crash_needs_the_setting_and_its_condition() {
        use PreviousStop::{Planned, Unknown};
        let modes = [
            CrashForwarding::Off,
            CrashForwarding::Store,
            CrashForwarding::Replay,
        ];
        let replays = [
            Replay::CompletedBeforeSessions,
            Replay::NotCompletedBeforeSessions,
        ];
        let mut preserved = 0;
        for after_restart in [true, false] {
            for previous in [Planned, Unknown] {
                for after_crash in modes {
                    for store in [StoreRead::Intact, StoreRead::NotIntact] {
                        for replay in replays {
                            // The rule, stated independently of the function.
                            let by_record = after_restart && matches!(previous, Planned);
                            let by_store = matches!(after_crash, CrashForwarding::Store)
                                && matches!(store, StoreRead::Intact);
                            let by_replay = matches!(after_crash, CrashForwarding::Replay)
                                && matches!(replay, Replay::CompletedBeforeSessions);
                            let expected = if by_record || by_store || by_replay {
                                preserved += 1;
                                ForwardingState::Preserved
                            } else {
                                ForwardingState::NotPreserved
                            };
                            assert_eq!(
                                first_open_forwarding(
                                    after_restart,
                                    previous,
                                    after_crash,
                                    store,
                                    replay
                                ),
                                expected,
                                "{after_restart} {previous:?} {after_crash:?} {store:?} {replay:?}"
                            );
                        }
                    }
                }
            }
        }
        // 48 cases: 12 by the record alone (one of four record cases, times
        // 12), plus, of the 36 others, 6 by the store and 6 by the replay.
        assert_eq!(preserved, 24);
    }

    /// The `"replay"` mode on its own: a hold released by the timeout, or
    /// not yet released, gives F = 0, whatever the store says.
    #[test]
    fn replay_mode_claims_only_after_complete_replay_before_the_sessions() {
        for store in [StoreRead::Intact, StoreRead::NotIntact] {
            assert_eq!(
                first_open_forwarding(
                    false,
                    PreviousStop::Unknown,
                    CrashForwarding::Replay,
                    store,
                    Replay::NotCompletedBeforeSessions
                ),
                ForwardingState::NotPreserved
            );
            assert_eq!(
                first_open_forwarding(
                    false,
                    PreviousStop::Unknown,
                    CrashForwarding::Replay,
                    store,
                    Replay::CompletedBeforeSessions
                ),
                ForwardingState::Preserved
            );
        }
    }

    const DETECTIONS: [Detection; 4] = [
        Detection::NotChecked,
        Detection::FirstStart,
        Detection::Restarted,
        Detection::Unavailable,
    ];

    /// #531, the owner's contract (ADR-027's amendment), stated independently
    /// of the function: R = 1 on the first OPENs when the restart marker was
    /// found (a previous instance ran, RFC 4724 §4.1), or when `restarting =
    /// true` forces it. Absent (a first start, §4.2 "MUST NOT"), unavailable
    /// (the fallback) or not looked for: R = 0.
    #[test]
    fn a_start_counts_as_a_restart_when_the_marker_was_found_or_forced() {
        for configured in [false, true] {
            for detection in DETECTIONS {
                let expected = match (configured, detection) {
                    (true, _) | (false, Detection::Restarted) => RestartState::Restarted,
                    (
                        false,
                        Detection::NotChecked | Detection::FirstStart | Detection::Unavailable,
                    ) => RestartState::NotRestarted,
                };
                assert_eq!(
                    first_open_restart(configured, detection),
                    expected,
                    "restarting = {configured}, {detection:?}"
                );
            }
        }
    }

    /// Contract item 3: on a restart, R = 1 on each peer's OPENs until this
    /// process's first Established with that peer, and 0 after; on a first
    /// start, 0 throughout. F is decided apart (item 4).
    #[test]
    fn r_lasts_until_the_first_established_with_each_peer() {
        for (detection, first) in [
            (Detection::Restarted, RestartState::Restarted),
            (Detection::FirstStart, RestartState::NotRestarted),
            (Detection::Unavailable, RestartState::NotRestarted),
        ] {
            let restart = first_open_restart(false, detection);
            for f in [ForwardingState::Preserved, ForwardingState::NotPreserved] {
                let before =
                    LocalRestartBits::for_open(SessionHistory::NeverEstablished, restart, f);
                assert_eq!(
                    (before.restart(), before.forwarding()),
                    (first, f),
                    "{detection:?}"
                );
                let after =
                    LocalRestartBits::for_open(SessionHistory::EstablishedSinceStart, restart, f);
                assert_eq!(
                    after.restart(),
                    RestartState::NotRestarted,
                    "{detection:?}: a reconnect"
                );
            }
        }
    }

    /// Negative controls: each mutant forces the wrong R on one kind of start,
    /// and the check above fails on that start's R.
    #[test]
    fn negative_controls_force_the_wrong_r() {
        use super::super::mutants::{Mutant, activate};
        for (mutant, start) in [
            (
                Mutant::RestartOnlyWhenConfigured,
                "restarting = false, Restarted",
            ),
            (
                Mutant::RestartWithoutMarker,
                "restarting = false, FirstStart",
            ),
            (
                Mutant::RestartWhenDetectionUnavailable,
                "restarting = false, Unavailable",
            ),
        ] {
            let _mutant = activate(mutant);
            let panic = std::panic::catch_unwind(
                a_start_counts_as_a_restart_when_the_marker_was_found_or_forced,
            )
            .expect_err("the check passed with the mutant");
            let message = panic.downcast_ref::<String>().map_or("", String::as_str);
            assert!(message.contains(start), "{mutant:?}: {message}");
        }
    }

    #[test]
    fn history_is_per_peer_and_starts_empty() {
        let a: IpAddr = "192.0.2.1".parse().unwrap();
        let b: IpAddr = "2001:db8::1".parse().unwrap();
        let mut peers = EstablishedPeers::default();
        assert_eq!(peers.history(a), SessionHistory::NeverEstablished);
        peers.record(a);
        assert_eq!(peers.history(a), SessionHistory::EstablishedSinceStart);
        assert_eq!(peers.history(b), SessionHistory::NeverEstablished);
    }
}
