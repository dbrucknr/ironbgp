// daemon/gr_local.rs — RFC 4724 rules for the Graceful Restart bits our own
// OPENs carry.
//
// Pure: no I/O and no daemon state. `gr_rules.rs` is the other direction, the
// capability a peer sends.

use std::collections::HashSet;
use std::net::IpAddr;

pub(crate) use crate::config::CrashForwarding;
pub(crate) use crate::planned_restart::PreviousStop;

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
/// whose BGP has restarted" (§4). §4.2: the bit "MUST NOT be set unless the
/// Receiving Speaker has restarted". RFC 8538 does not amend either clause.
///
/// A start counts as a restart when any of these holds:
///
/// - the operator says so, `restarting = true`;
/// - the previous process recorded a planned restart, and this start believed
///   the record (`previous` is [`PreviousStop::Planned`], ADR-027), whatever
///   `forwarding_state_after_restart` says now;
/// - `forwarding_state_after_crash` is on, in either mode. The setting is the
///   operator's statement that this daemon is deployed to be restarted after
///   a crash, and is what lets F be set after one. Without state of its own
///   the daemon cannot tell a crash from a first start (in `"store"` mode a
///   lost or damaged store looks like none), so every start counts. On a true
///   first start the bit only tells the peer not to wait for our End-of-RIB
///   before sending us its routes (§3), and that peer retains nothing of ours.
///
/// R does not depend on how the replay hold ends: R says the speaker
/// restarted, F that its forwarding state was preserved (ADR-027). So every
/// first-open F = 1 comes with R = 1: each ground for F above is also a
/// ground for R. With every setting off, a crash is not detected and R is 0;
/// `restarting = true` is the override for that.
pub(super) fn first_open_restart(
    configured: bool,
    previous: PreviousStop,
    after_crash: CrashForwarding,
) -> RestartState {
    let restarted = configured || previous == PreviousStop::Planned || after_crash.is_on();
    #[cfg(test)]
    let restarted = if super::mutants::active(super::mutants::Mutant::RestartOnlyWhenConfigured) {
        configured
    } else {
        restarted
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

    /// Every input of the first-open R and F decisions: `restarting`,
    /// `forwarding_state_after_restart`, the previous stop, the crash setting,
    /// the store and the replay. 2 × 2 × 2 × 3 × 2 × 2 = 96 cases.
    fn every_start() -> Vec<(bool, bool, PreviousStop, CrashForwarding, StoreRead, Replay)> {
        let mut starts = Vec::new();
        for configured in [false, true] {
            for after_restart in [false, true] {
                for previous in [PreviousStop::Planned, PreviousStop::Unknown] {
                    for after_crash in [
                        CrashForwarding::Off,
                        CrashForwarding::Store,
                        CrashForwarding::Replay,
                    ] {
                        for store in [StoreRead::Intact, StoreRead::NotIntact] {
                            for replay in [
                                Replay::CompletedBeforeSessions,
                                Replay::NotCompletedBeforeSessions,
                            ] {
                                starts.push((
                                    configured,
                                    after_restart,
                                    previous,
                                    after_crash,
                                    store,
                                    replay,
                                ));
                            }
                        }
                    }
                }
            }
        }
        starts
    }

    /// #531, the rule of ADR-027's amendment, stated independently of the
    /// function: a start counts as a restart (R = 1 on the first OPENs) when
    /// `restarting = true`, when a planned-restart record was believed, or
    /// when `forwarding_state_after_crash` is on in either mode. Not the store
    /// or the replay: R says the speaker restarted, not that its forwarding
    /// state was preserved. Fails before #531, where R was `restarting` alone.
    #[test]
    fn a_start_counts_as_a_restart_on_the_record_the_crash_setting_or_the_override() {
        let mut restarted = 0;
        for (configured, _, previous, after_crash, _, _) in every_start() {
            let by_override = configured;
            let by_record = matches!(previous, PreviousStop::Planned);
            let by_setting = matches!(
                after_crash,
                CrashForwarding::Store | CrashForwarding::Replay
            );
            let expected = if by_override || by_record || by_setting {
                restarted += 1;
                RestartState::Restarted
            } else {
                RestartState::NotRestarted
            };
            assert_eq!(
                first_open_restart(configured, previous, after_crash),
                expected,
                "restarting = {configured}, {previous:?}, {after_crash:?}"
            );
        }
        // Not restarted only with the override off, no record and the crash
        // setting off: 1 × 1 × 1 of the 2 × 2 × 3 inputs that matter, times
        // the 8 values of the inputs that do not.
        assert_eq!(restarted, 96 - 8);
    }

    /// The pilot's case (#531): `forwarding_state_after_crash = "replay"` with
    /// `restarting = false` and no record. R = 1 however the replay hold ends:
    /// F = 1 after `CompleteReplay`, F = 0 after the timeout.
    #[test]
    fn replay_mode_sets_r_after_complete_replay_and_after_the_timeout() {
        let restart = first_open_restart(false, PreviousStop::Unknown, CrashForwarding::Replay);
        assert_eq!(restart, RestartState::Restarted);
        for (replay, forwarding) in [
            (Replay::CompletedBeforeSessions, ForwardingState::Preserved),
            (
                Replay::NotCompletedBeforeSessions,
                ForwardingState::NotPreserved,
            ),
        ] {
            let f = first_open_forwarding(
                false,
                PreviousStop::Unknown,
                CrashForwarding::Replay,
                StoreRead::NotIntact,
                replay,
            );
            assert_eq!(f, forwarding, "{replay:?}");
            let first = LocalRestartBits::for_open(SessionHistory::NeverEstablished, restart, f);
            assert_eq!(
                (first.restart(), first.forwarding()),
                (RestartState::Restarted, forwarding),
                "{replay:?}: the first OPEN"
            );
            // A reconnect within the process is not a restart (§4.2).
            let again =
                LocalRestartBits::for_open(SessionHistory::EstablishedSinceStart, restart, f);
            assert_eq!(
                (again.restart(), again.forwarding()),
                (RestartState::NotRestarted, ForwardingState::Preserved),
                "{replay:?}: a reconnect"
            );
        }
    }

    /// The invariant #531 restores, over every input: a first OPEN never says
    /// "forwarding state preserved during the previous BGP restart" (F = 1,
    /// RFC 4724 §3) without saying that the speaker restarted (R = 1, §4.1).
    #[test]
    fn a_first_open_that_claims_forwarding_state_also_claims_the_restart() {
        let mut claims = 0;
        for (configured, after_restart, previous, after_crash, store, replay) in every_start() {
            let f = first_open_forwarding(after_restart, previous, after_crash, store, replay);
            if f == ForwardingState::Preserved {
                claims += 1;
                assert_eq!(
                    first_open_restart(configured, previous, after_crash),
                    RestartState::Restarted,
                    "F = 1 with R = 0: restarting = {configured}, after_restart = \
                     {after_restart}, {previous:?}, {after_crash:?}, {store:?}, {replay:?}"
                );
            }
        }
        // `first_open_forwarding_after_a_crash_needs_the_setting_and_its_condition`'s
        // 24, for each value of `restarting`.
        assert_eq!(claims, 48);
    }

    /// Negative control: with R from `restarting` alone (before #531), each
    /// check above fails, on the R bit.
    #[test]
    fn negative_control_restart_only_when_configured() {
        use super::super::mutants::{Mutant, activate};
        let _mutant = activate(Mutant::RestartOnlyWhenConfigured);
        for check in [
            a_start_counts_as_a_restart_on_the_record_the_crash_setting_or_the_override as fn(),
            replay_mode_sets_r_after_complete_replay_and_after_the_timeout,
            a_first_open_that_claims_forwarding_state_also_claims_the_restart,
        ] {
            let panic = std::panic::catch_unwind(check)
                .expect_err("the check passed with R from `restarting` alone");
            let message = panic.downcast_ref::<String>().map_or("", String::as_str);
            // It fails on the R bit, not on something else.
            assert!(message.contains("left: NotRestarted"), "{message}");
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
