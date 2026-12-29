//! Deliberate defects, for negative controls (#281): a test switches one on
//! for its own thread and shows that the checks it relies on then fail.
//! Compiled into test builds only; a daemon never has one on.

use std::cell::Cell;

/// A defect a negative control can switch on.
///
/// The variants are grouped by the source file that checks them, the groups
/// in path order, each headed by a `// path` comment, and the variants in
/// alphabetical order within a group. Add a new variant to its file's group,
/// in order (or a new group, in order), not at the end: changes that each
/// append to the end of the enum conflict with one another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mutant {
    /// A ROUTE-REFRESH does not stop a change back to the route the peer
    /// holds from settling, so a route withdrawn as the pass goes by, and
    /// back before its withdrawal is sent, is not sent again (#702).
    RefreshLetsChangesSettle,
    // daemon/deferral.rs
    /// A selection step charges its budget for looking at a family before
    /// it knows the family has a prefix pending, as before #570: at a budget
    /// of one, an IPv4 family with nothing pending spends every step, and
    /// IPv6 is never selected.
    EmptyFamilyChargesStep,
    /// A deferred family's changes reach the FIB at once, as before #546.
    ForwardingNotHeld,
    /// A deferred family's pending set keeps every prefix ever named, even
    /// those nothing holds any more.
    PendingNotPruned,
    /// The sweep that keeps a deferred family's pending set within twice the
    /// routes held never runs.
    PendingNotSwept,
    /// A released family's pending prefixes are all selected in its first
    /// hold.
    SelectionInOneHold,

    // daemon/event_loop/mod.rs
    /// Held-back announcements are released on a 15 s tick, as before #512,
    /// not when their interval ends: a 30 s hold can last 45 s.
    MraiReleasedOnTick,

    // daemon/export_status.rs
    /// The export readback ignores the outbound queue: a prefix the
    /// Adj-RIB-Out holds is "sent" as soon as it is decided.
    ReadbackIgnoresQueue,
    /// A readback read over several holds does not check that its scope
    /// stayed the same.
    ReadbackIgnoresScopeChange,
    /// The export readback reports a peer with no session from its
    /// Adj-RIB-Out, as if it had one (ADR-066).
    ReadbackIgnoresSession,
    /// The export readback reports every route as eligible, whatever the
    /// send path's verdict.
    ReadbackIgnoresSuppression,
    /// The export readback gives every suppression the reason "export
    /// policy".
    ReadbackReasonIsPolicy,

    // daemon/family_gate.rs
    /// A discarded part is not counted in the metric.
    DiscardUncounted,
    /// An End-of-RIB is acted on whether or not its family was negotiated.
    EndOfRibGateOff,
    /// Routes of IPv4 unicast are applied whether or not the session
    /// negotiated it (ADR-057), as before.
    Ipv4GateOff,
    /// Likewise IPv6 unicast.
    Ipv6GateOff,
    /// Every event a `DiscardLog` or a `LogLimit` is given writes a line, as
    /// before #651.
    LinesUnbounded,
    /// An UPDATE with any part of a family that was not negotiated is dropped
    /// whole, its permitted parts included.
    MixedUpdateDropped,
    /// An UPDATE holding only an empty `MP_UNREACH_NLRI` for <1, 1> is taken
    /// for the IPv4 End-of-RIB, which RFC 4724 §2 defines as the
    /// minimum-length UPDATE only.
    MpIpv4EndOfRib,

    // daemon/fib.rs
    /// A kernel routing-table change re-runs selection for every Loc-RIB
    /// prefix in one hold, as before #421.
    FibChangeRecomputesAll,
    /// A kernel routing-table change re-runs selection for no prefix.
    FibChangeRecomputesNothing,
    /// The re-runs a kernel routing-table change owes all run in its first
    /// hold.
    FibRecomputeInOneHold,

    // daemon/gr.rs
    /// End-of-RIB removes every route held stale at re-establishment, as
    /// before the fix for MP_REACH_NLRI refreshes: a refreshed route goes too.
    EndOfRibIgnoresRefresh,
    /// Stale routes removed at End-of-RIB or by the stale timer are not
    /// counted in `ironbgpd_bgp_gr_stale_routes_removed_total`.
    StaleRemovalUncounted,
    /// A Graceful Restart Restart Time expiry re-propagates, and reports to
    /// `WatchRoutes`, every prefix of the Loc-RIB, as it did before #107,
    /// instead of only those whose best route it changed.
    WholeTableOnExpiry,

    // daemon/gr_local.rs
    /// A `CompleteReplay` before the sessions sets the first-open F bit
    /// whatever `forwarding_state_after_crash` says.
    ClaimWithoutSetting,
    /// The first-open R bit comes from `restarting` alone, as before #531: a
    /// start that finds the restart marker leaves it clear.
    RestartOnlyWhenConfigured,
    /// A start whose restart detection is unavailable sets the first-open R
    /// bit, as if the marker had been found.
    RestartWhenDetectionUnavailable,
    /// A first start (no restart marker) sets the first-open R bit.
    RestartWithoutMarker,

    // daemon/ingress.rs
    /// A multicast or reserved prefix is ignored on arrival but not when its
    /// route is read back from the Adj-RIB-In.
    IgnoredNlriNotRechecked,
    /// An ignored multicast or reserved prefix is not counted in the metric.
    IgnoredNlriUncounted,
    /// A multicast or reserved prefix is imported like any other, as before
    /// #529.
    SemanticNlriAccepted,

    // daemon/last_acts.rs
    /// Closing the sessions after a loss blocks its thread for good.
    LastActsBlock,
    /// Closing the sessions after a loss panics.
    LastActsPanic,

    // daemon/listener_outage.rs
    /// Any accept error is reported as the listener being down, also at the
    /// descriptor limit, when it still listens.
    AcceptErrorReportedDown,
    /// Every failed bind or accept of a BGP listener writes a line.
    ListenerErrorsUnbounded,
    /// A listener that cannot be bound again is not reported down, as before
    /// #312.
    ListenerOutageUnreported,
    /// A listener that cannot be bound again is reported as the IPv4 one,
    /// whichever it is.
    ListenerOutageWrongFamily,
    /// A listener that is bound again stays reported down.
    ListenerRecoveryUnreported,

    // daemon/mrai.rs
    /// A withdrawal inside the interval is held back like an announcement
    /// (RFC 4271's literal §9.2.1.1), not sent at once.
    MraiHoldsWithdrawals,
    /// A cancelled hold's entry is left in the release index, as in the
    /// first version of #576 (its review): a destination cancelled and held
    /// again over and over leaves one entry per cycle.
    MraiIndexLeaks,
    /// With a `send_rate_limit`, a single change waits for it with the rest.
    SingleWaitsForLimit,
    /// What passes a `send_rate_limit` is not counted against it.
    PassedNotCounted,
    /// What passes a `send_rate_limit` may take all of it.
    PassedTakesAll,
    /// Time in which nothing was sent is saved up without bound.
    UnusedRateSaved,
    /// A session held back by its `send_rate_limit` asks for no wake-up.
    LimitWakeLost,
    /// While a `send_rate_limit` holds bulk back the walks are not stepped, so
    /// an End-of-RIB that is next waits for the limit.
    WalkWaitsForLimit,
    /// What one session with a `send_rate_limit` is sent is taken from another's
    /// allowance too.
    AllowanceShared,
    /// Time with nothing to send counts as held back by a `send_rate_limit`.
    IdleCountedAsHeld,
    /// A peer's `advertisement_interval` is ignored: every peer gets the
    /// default, none, so a peer set to rate-limit is not.
    MraiIntervalIgnored,
    /// The MRAI gate looks the destination up in its stamps, and inside the
    /// interval copies the Adj-RIB-Out's route, ahead of every diff, as
    /// before #509, instead of once and only for a change.
    MraiReadsFirst,
    /// A last-sent stamp holds an announcement back though the peer has no
    /// route for it, as before #673.
    MraiTrustsStamp,

    // daemon/ingress.rs
    /// Only our address on the session a route arrived on is ours, as before
    /// #318: a route through another address of this host is a candidate.
    OnlySessionAddressIsOwn,

    // daemon/originated_limit.rs
    /// The count of routes that `GetOriginationLimits` reads moves as soon as a
    /// step has added them, before their places are given up: a reader in
    /// between counts them twice (#656).
    OriginatedCountAheadOfPlaces,
    /// A withdrawal with no request in flight leaves the count to be recorded
    /// when it is published, as at first in #656: a request that registers in
    /// between leaves the count from before the withdrawal.
    OriginatedCountLeftToThePublish,
    /// A prefix that is already originated counts as a new route: a
    /// replacement at the limit is refused (#621).
    OriginatedLimitCountsReplacements,
    /// A request is compared with the routes originated now, not with what
    /// other requests in flight will still add.
    OriginatedLimitForgetsInFlight,
    /// A withdrawal of a prefix a request in flight is to replace frees its
    /// place for others, though the request will fill it again.
    OriginatedLimitForgetsWithdrawals,
    /// The heartbeat logs what changed about the limit while it holds the
    /// state lock, so a stalled log reader stops every writer (ADR-080, #623).
    OriginatedLimitLoggedUnderTheLock,
    /// Every origination is accepted, whatever the limit, as before #621.
    OriginatedLimitUnchecked,

    // daemon/origination.rs
    /// A withdrawal of IPv4 originated routes, single or batch, does nothing:
    /// the routes stay originated, selected and advertised.
    Ipv4OriginatedWithdrawalIgnored,
    /// The best-path change an IPv4 origination makes does not reach the FIB,
    /// as before #323: the learned route it displaced stays installed.
    Ipv4OriginationSkipsFib,
    /// Originated routes are not interned (ADR-025, ADR-113): each keeps an
    /// attribute record and a rare-attribute set of its own (counted-cost).
    OriginationNotInterned,

    // daemon/outbound_queue.rs
    /// A walk step gets nothing of a hold with one prefix left while something
    /// is pending to send.
    LastNeverWalks,
    /// A walk step always gets the last prefix of a hold.
    LastAlwaysWalks,
    /// A change ahead of the initial walk's cursor is left to the walk, which
    /// sends it when it gets there: a route made during a dump waits for it.
    ChangesAheadWaitForTheWalk,
    /// End-of-RIB ignores the replay barrier (ADR-062) once
    /// `CompleteReplay` is called.
    EndOfRibIgnoresBarrier,
    /// A hold reads the clock every 64 units of work, as before ADR-068.
    HoldCheckEvery64,
    /// A reading of the clock ends the hold only once its time is past, as
    /// before ADR-068, not once the next stretch is expected to pass it.
    HoldCheckUnpredicted,
    /// A change during the initial walk to a prefix the walk has already
    /// passed is left to the walk, as one ahead of it would be once: never
    /// marked, so never sent.
    NothingBehindTheCursor,
    /// When the last pending prefix of a large set is sent, its entries table
    /// is freed there, under the state lock, as before the review of #286,
    /// not handed to the pump to free off the lock.
    PendingDroppedInPlace,
    /// The order of a pending set is rebuilt from all of its records as the
    /// set drains, each time the number pending reaches a power of two: as
    /// `DirtySet::compact` did before the review of #286, a pause under the
    /// state lock that grows with the number pending.
    PendingRebuiltOnDrain,
    /// A ROUTE-REFRESH during a walk joins it at its cursor instead of being
    /// a follow-up pass from the start: the rest of the walk answers it (a
    /// re-evaluation becomes a refresh from there on).
    RefreshJoinsTheWalk,
    /// A single change through the management API is not put ahead of the
    /// later changes already pending: it waits behind a batch's backlog, as
    /// before ADR-082.
    SingleChangesNotAhead,
    /// A single change is put ahead only after a pump, as before #834.
    SingleAheadAfterThePump,
    /// A prefix offered again after it waited gets a second item in the lane:
    /// it is offered twice in one window, as before #700 (when the item it
    /// had before it waited turned live again beside the new one).
    LaneItemTwice,
    /// An ordinary change to a prefix pending as urgent makes it ordinary.
    UrgentDemotedByOrdinary,
    /// An urgent change that MRAI held back is released as an ordinary one.
    UrgentForgottenAtMrai,
    /// Urgent changes are ordinary: the calls that ask for them do nothing
    /// more than the others.
    UrgentIsOrdinary,
    /// An urgent change to a prefix that a walk has to take over, to go before
    /// End-of-RIB, is ordinary from then on.
    UrgentLostToTheWalk,
    /// Urgent changes and later ones share one rotation of which family goes
    /// first.
    UrgentSharesRotation,
    /// An urgent withdrawal that waits takes its turns with the ordinary ones
    /// that wait, and what it waits for goes in the rest's share.
    UrgentWaitsWithTheRest,
    /// Turns of the waiting withdrawals and of the later changes share one
    /// rotation of which family goes first, and so may lock in step.
    WaitingSharesRotation,

    // daemon/own_addresses.rs
    /// A change of the host's own addresses is not looked at: a route received
    /// before keeps the verdict it got then, as before #318.
    OwnAddressChangeIgnored,
    /// Every route a change of the host's addresses touches is found and
    /// imported again in one hold.
    OwnAddressImportInOneHold,
    /// The walk for those routes reads every received route in one hold, as at
    /// first in #318.
    OwnAddressScanInOneHold,
    /// A second change during the walk starts it again for that change alone: a
    /// route the walk had not reached keeps the verdict from before the first.
    OwnAddressWalkForgetsFirstChange,
    /// A second change during the walk does not start it again: a route it had
    /// passed keeps the verdict from before the second.
    OwnAddressWalkNotRestarted,

    // daemon/origination.rs, daemon/pump.rs
    /// An urgent change is given its class after the sessions were pumped, not
    /// before: older ordinary changes take the room there was.
    UrgentAfterThePump,
    /// The prefixes last originated as urgent are put ahead in a new session
    /// without being evaluated: nothing is owed for them yet.
    RecentNotEvaluated,
    /// Visiting them moves the initial walk, which then misses what it passed.
    RecentMovesTheWalk,
    /// They go before a change made urgent since the session began.
    RecentBeforeNew,
    /// They get no turn while changes made urgent since are pending.
    RecentStarved,
    /// A withdrawal leaves its prefix among them.
    RecentKeepsWithdrawn,
    /// The prefixes last withdrawn as urgent are not remembered: a peer that
    /// holds one stale keeps it until End-of-RIB.
    WithdrawnNotRemembered,
    /// They are forgotten once a session has gone over them, though it may end
    /// before it sends them.
    WithdrawnVisitedOnce,
    /// One that the table has a route for again is withdrawn all the same.
    WithdrawnThoughInTheTable,
    /// Those not visited when the initial walk ends are dropped, though
    /// End-of-RIB awaits the replay.
    WithdrawnDroppedWithTheWalk,
    /// They are not work: with nothing else owed, no pump goes on with them.
    WithdrawnNotWork,
    /// Their withdrawals go with the ordinary changes.
    WithdrawnNotUrgent,
    /// A window of urgent changes is sent to its end, though one of its
    /// UPDATEs was the last that End-of-RIB waited for.
    UrgentOvertakesEndOfRib,
    /// How much of its share each kind has had is forgotten at every wake-up:
    /// with room for one UPDATE at a time, only urgent changes go.
    UrgentRunForgotten,
    /// Only urgent changes go while any are pending.
    UrgentStarvesTheRest,

    // daemon/overlap.rs
    /// A change ahead of a walk is timed by the change, not by the walk.
    ChangeAheadTimedNow,
    /// End-of-RIB goes once what the initial walk marked is sent, as before ADR-101,
    /// whatever took over from a route of it that was withdrawn unsent.
    EndOfRibDoesNotWait,
    /// `CompleteReplay` does not move End-of-RIB's time: it stays that of the
    /// initial walk.
    EndOfRibTimeNotMoved,
    /// A loss takes effect at once, not at the end of its step: a replacement
    /// announced later in the same step does not inherit.
    InheritedMidStep,
    /// Nothing takes over the time of a route withdrawn unsent: no rule 2.
    LossNotInherited,
    /// What End-of-RIB waits for is held back until End-of-RIB has gone, like the
    /// other changes made after the initial walk.
    NeededHeldByEndOfRib,
    /// A decision that changes nothing is dropped, though it took a pending
    /// announcement back, or a route that a walk was to send.
    NoChangeIgnored,
    /// A withdrawal from before the last change of export policy goes without
    /// being evaluated again.
    OldWithdrawalNotRenewed,
    /// A route withdrawn unsent hands on its own time only, not the older one it
    /// had for a part.
    PartNotHandedOn,
    /// A visit that finds a route the peer is not to have is not taken for a loss.
    RejectedVisitNoLoss,
    /// A withdrawal goes whatever overlaps it: no rule 1.
    RemovalsDoNotWait,
    /// A route that comes back while its withdrawal waits leaves the lane of the
    /// withdrawals, and is not offered with the other pending prefixes again.
    RestoredStaysAside,
    /// The storage of a burst of waiting withdrawals is freed where the last
    /// one stops waiting, under the state lock, as before the review of #674:
    /// in time that grows with the most that waited.
    WaitingDroppedInPlace,
    /// A withdrawal that stops waiting now and then looks at the record of
    /// every turn, as the compaction did before the review of #674 once more
    /// than half had stopped: a pause that grows with how many wait.
    WaitingRebuiltOnRemoval,
    /// The withdrawal whose turn was served is found by a search from the
    /// front, and moved back after every UPDATE of the turn, as before the
    /// review of #674: after the first, a walk over every one that waits.
    WaitingServedSearches,
    /// A walk keeps its own time when a route that it has yet to replace is lost.
    WalkDoesNotInherit,
    /// A withdrawal does not ask what a walk has yet to visit.
    WalkNotConsulted,
    /// Every announcement a walk finds owed goes into the index at its visit,
    /// as before #706, instead of being noted until something asks.
    WalkedIndexedAtOnce,
    /// A walked announcement that was noted and not sent is left out of the
    /// index when something asks for it.
    WalkedLeftOut,
    /// The notes of walked announcements are never put in the index for
    /// their number: they grow while one at the front stays pending.
    WalkedNotBounded,
    /// A waiting withdrawal looks at the routes a walk has yet to reach again on
    /// every turn, not once.
    WithdrawalLooksAgain,
    /// A withdrawal keeps the time of its first mark, though the route came back
    /// and was withdrawn again.
    WithdrawalTimedFirst,

    // daemon/peer.rs
    /// The command processor drops `AddPeer` and `RemovePeer` without
    /// applying them, and still answers the commands queued behind them: a
    /// test that waits for a peer change by such an answer must then fail.
    PeerChangesIgnored,
    /// A removed peer's Adj-RIB gauge handles are kept (#522): a peer added
    /// again writes through the handles of the peer it replaced.
    RibGaugesKeptOnRemoval,
    /// An inbound connection whose TCP MD5 key changed while it was being
    /// accepted is routed to the session anyway (no `is_current` re-check).
    StaleInboundRouted,

    // daemon/peering.rs
    /// `reject_invalid_on_export` installs no export term: egress origin
    /// validation is configured but never applied (RFC 8893).
    NoEgressRovTerm,
    /// A peer's old Adj-RIB-Out is dropped where it is replaced, under the
    /// state lock, as before #281 part 4: half a second at 3M routes.
    RetiredInline,

    // daemon/policy_store.rs
    /// A policy change panics after the policy ledger has changed, before
    /// the peer's defaults follow (#528).
    PolicyChangePanics,

    // daemon/pump.rs
    /// A pump builds every decision of its window before it reads the clock
    /// again, as part 3 first did: a hold can outlast its time by a whole
    /// window of Adj-RIB-Out lookups.
    DecisionsUntimed,
    /// An event batch's flush gives each session it pumps a hold's budget of
    /// its own, as before ADR-071: eight sessions, eight budgets.
    FlushBudgetPerPeer,
    /// A pump groups a window's decisions only after it has built them all,
    /// past its last reading of the clock, as `UpdatePacker::new` did before
    /// ADR-068.
    GroupingUnpaced,
    /// The prefixes of an UPDATE the flush rule holds back are taken out of
    /// the pending set as if sent: lost.
    HeldBackLost,
    /// A pump that built more later changes than it could send does not lower
    /// its guess of how many fit in an UPDATE: after a table that shares its
    /// attributes, changes that share none are built by the hundred for each
    /// one sent, in every hold.
    ChangeEstimateKept,
    /// The guess is lowered by any later change, also by single ones that all
    /// went, each in an UPDATE of its own.
    ChangeEstimateFollowsAll,
    /// The guess, once lowered, is never raised by a pump that sent all it
    /// built: a peer with room for one UPDATE at a time gets one prefix in each.
    ChangeEstimateNeverRaised,
    /// Every UPDATE goes as soon as it is built: no open UPDATE of walked
    /// prefixes is held back for the prefixes the walk marks next, and a
    /// window too small to fill one is started anyway, as before ADR-068.
    OpenUpdatesFlushed,
    /// A change held back behind a route that turns out too large to send
    /// waits for the interval all the same.
    MraiHoldOutlivesWithheld,
    /// The pump sets a session's outbound gauges by name after every turn,
    /// as before #509: eight series looked up, and the peer's address
    /// formatted, each time.
    OutboundGaugesByName,
    /// The pump builds a pending prefix's UPDATE as before it was known what
    /// the peer holds: the Adj-RIB-Out's route, even one the peer holds
    /// because the prefix changed back before the change was sent (RFC 4271
    /// §9.2), and a withdrawal whenever the peer may have held the prefix,
    /// even one it was never sent.
    OwedIgnoresPeer,
    /// The walk marks up to its usual share of the room, past what the hold
    /// can send in whole UPDATEs: the rest waits for a later hold.
    WalkPastWholeUpdates,
    /// A walk step may spend the whole hold, and is taken before a
    /// later-change turn that is owed: a step that visits only prefixes it
    /// need not send (export-rejected, unchanged) leaves nothing for sending,
    /// so what is pending waits for the rest of the walk.
    WalkStepsStarveSending,

    // daemon/refused_routes.rs
    /// Refused routes write a line for every UPDATE.
    RefusedUnbounded,
    /// Refused routes are not counted in the metric.
    RefusedUncounted,

    // daemon/repeated_messages.rs
    /// ROUTE-REFRESH requests and End-of-RIBs are not counted in their metrics.
    MessageUncounted,

    // daemon/replay.rs
    /// `CompleteReplay` queues the released sessions' first-OPEN capabilities
    /// after it has let the state lock go, as #572 first did: another start
    /// path can queue `Start` ahead of them.
    CapabilitiesQueuedAfterRelease,
    /// A session `CompleteReplay` releases is started with the capabilities
    /// it was spawned with while held: with `forwarding_state_after_crash =
    /// "replay"`, F stays 0 (ADR-073's amendment).
    ReplayClaimNotGiven,

    // daemon/route.rs
    /// The event loop is not woken for a hold made outside it: the release
    /// waits for whatever wakes the loop next (up to the 1 s heartbeat), and
    /// a change made in between overtakes it.
    MraiLoopNotWoken,
    /// Every route of a received UPDATE is stored with the record of its first,
    /// whatever its own next hop (ADR-113).
    OneRecordPerUpdate,
    /// The received-attribute interner treats two sets as equal when their
    /// standard communities are, whatever their other fields: a broken `Eq`.
    ReceivedInternIgnoresLarge,
    /// Received routes keep the rare-attribute set of their UPDATE, shared
    /// with no other UPDATE's routes, as before ADR-104.
    ReceivedNotInterned,
    /// RFC 4724 §4.1 deferral holds back advertisement only, as before #546:
    /// a deferred family's routes are selected into the Loc-RIB as they
    /// arrive.
    SelectionNotDeferred,

    // daemon/route_watch.rs
    /// A `WatchRoutes` subscriber keeps a prefix that was announced and
    /// withdrawn without the client being told, until its turn comes:
    /// memory grows with the churn instead of the table.
    WatchKeepsUnseen,
    /// A `WatchRoutes` subscriber waiting for a change is not woken when the
    /// daemon's state goes: its stream never ends.
    WatchNotWokenAtShutdown,
    /// A `WatchRoutes` subscriber's pending prefixes are taken out unsent
    /// (#462): what changed during or after the snapshot never reaches the
    /// client.
    WatchSkipsReplay,
    /// A `WatchRoutes` snapshot walk sends a prefix changed since the
    /// subscription too, instead of leaving it to the pending prefixes.
    WatchWalkSendsPending,

    // daemon/mrai.rs (#180)
    /// `MraiTracker::decide` passes every decision through at once, as before
    /// #180: only the route-change paths in `route.rs` are gated, so a lost
    /// session's replacement, the Graceful Restart paths and a walk's visits
    /// are neither held nor recorded.
    MraiOnChangesOnly,
    /// The MRAI stamp is taken when an announcement is decided, not when its
    /// UPDATE is handed to the session (Codex review of #180).
    MraiStampsAtDecision,
    /// A ROUTE-REFRESH's repeat of the route a peer holds starts the MRAI
    /// interval again, so a change held meanwhile waits for as long as the
    /// peer keeps asking.
    MraiResendRestartsInterval,
    // daemon/stale_window.rs
    /// The window for stale withdrawals opens whatever our own OPEN says of
    /// Graceful Restart: only the peer's capability and the F bit count.
    StaleWindowIgnoresOurCapability,
    /// A change that leaves the table with no route for a prefix the peer may
    /// hold stale owes nothing, as before #703: End-of-RIB removes it.
    StaleWithdrawalSuppressed,
    /// A session's window opens with no bound on the withdrawals of stale
    /// routes it owes.
    StaleWithdrawalsUnbounded,
    /// The window stays open after End-of-RIB: withdrawals of stale routes are
    /// still owed when the peer holds none.
    StaleWindowNeverCloses,

    // daemon/startup_gate.rs
    /// The replay timeout lets End-of-RIB go, as before ADR-062.
    EndOfRibAtTimeout,

    // daemon/walk.rs
    /// The initial walk forgets that a withdrawal that waited has visited a
    /// prefix ahead of it: if export policy refuses the route by then, the peer
    /// keeps it.
    EarlyVisitForgotten,
    /// An export re-evaluation pass (a policy or VRP change) owes nothing for
    /// a prefix it withdraws from the Adj-RIB-Out: the withdrawal is never
    /// sent, so the peer keeps a route the new policy refuses.
    ReevaluationDropsWithdrawals,
    /// A walk step visits the whole table in one hold, as the one-pass mark
    /// before #281 part 3 did.
    WholeTableInOneStep,

    // grpc.rs
    /// `expect_daemon_instance_id` is ignored, as by a daemon before #644: a
    /// write meant for the process before a restart is applied.
    ExpectedInstanceIgnored,
    /// A whole-table gRPC listing holds a clone of the RIB snapshot from its
    /// start to its end, as before #107: a write meanwhile copies the RIB.
    ListingHoldsSnapshot,
    /// A page of a paginated listing is read in one hold of the read lock,
    /// however large the requested `page_size`, as before #424's review.
    PageInOneHold,

    // grpc_batch.rs
    /// A management batch panics in its first hold, after its first run is
    /// applied (#528): the state is left half-changed.
    BatchPanicsAfterARun,

    // management/catch_panic.rs
    /// The management server's catch-panic layer lets a panic through, as
    /// before #528: a panicking handler unwinds only its connection's task.
    PanicsUncaught,

    // fib/failure_log.rs
    /// A kernel route that failed is not counted in the metric.
    FibFailureUncounted,

    // management/connections.rs
    /// Any number of management connections is served and may be starting,
    /// as before #624.
    ConnectionsUnlimited,
    /// A newer connection is closed, not the oldest, when the places for
    /// connections that are starting are taken.
    NewestDisplaced,
    /// A connection that fails to start never gives back a place.
    PlaceLeakedOnFailedStart,

    // management/request_limits.rs
    /// Withdrawals and originations take places from the same lanes.
    WithdrawalsShareLanes,

    // outbound.rs
    /// Every announcement is preceded by a withdrawal of its prefix, in an
    /// UPDATE of its own, instead of replacing the route implicitly
    /// (counted-cost).
    AnnounceWithdrawsFirst,
    /// No UPDATE carries a COMMUNITIES attribute (RFC 1997), in either
    /// family: a BLACKHOLE route (RFC 7999) reaches the peer untagged.
    CommunitiesNotSent,
    /// The RFC 9234 §5 egress check out of a confederation ignores the
    /// Member-AS Numbers of the configured member peers, as before #527: it
    /// knows only ours and those in the route's path.
    ConfiguredMembersIgnored,
    /// LOCAL_PREF is sent as export policy leaves it, as before #369: a
    /// route with none of its own goes to an internal or confederation-member
    /// peer without one (RFC 4271 §5.1.5: it "SHALL be included"), and one an
    /// export policy sets goes to an external peer ("MUST NOT include").
    EgressLocalPrefOff,
    /// No external peer is sent a MED, not even one set on a route originated
    /// here, as before #530.
    EgressMedAlwaysRemoved,
    /// An external peer is sent every MED, one received from another AS
    /// included (RFC 4271 §5.1.4: "MUST NOT be propagated").
    EgressMedKept,
    /// The packer builds and encodes the path attributes of every route it
    /// groups, even one with the same attributes as the route grouped before
    /// it, as before #509 (counted-cost).
    EncodeEveryRoute,
    /// An UPDATE its group filled exactly counts as open, as if more of the
    /// group could have joined it: the flush rule holds back full UPDATEs.
    ExactlyFullIsOpen,
    /// The packer puts one prefix in each UPDATE, however many more fit
    /// (counted-cost).
    OneRoutePerUpdate,
    /// A route this speaker originated is not sent to a peer that one of its
    /// RFC 1997 well-known communities names, judged after export policy, as
    /// before #695.
    OriginatedWellKnownSuppressed,
    /// No Partial bit of a stored route's attributes is sent, as before #511.
    PartialBitsNotSent,
    /// The packer withdraws a route too large for an UPDATE itself, ahead of
    /// the announcements, as before ADR-101.
    TooLargeWithdrawnAtOnce,
    /// The Adj-RIB-Out's "unchanged" check is skipped: a route the peer
    /// already holds, unchanged, is sent again (#440's shape; counted-cost).
    UnchangedResent,
    /// A received route is judged for RFC 1997's well-known communities on
    /// the communities export policy leaves it, as before #695: a policy that
    /// removes one lets the route out, and one that adds one keeps it in.
    WellKnownJudgedAfterPolicy,

    // unsent_routes.rs
    /// A route kept from a peer is not counted in the metric.
    UnsentUncounted,

    // restart_marker.rs
    /// A new restart marker's directory is not flushed, so a failure to
    /// flush it goes unreported.
    MarkerDirectoryNotFlushed,

    // daemon/session_queue.rs
    /// A command that finds a session's queue full does not take its place in
    /// line at once: a later one can overtake it (#532).
    PlaceInLineNotTaken,

    // validation/daemon.rs
    /// Validation lets `forwarding_state_after_crash` through without
    /// `replay_timeout > 0`.
    ReplayTimeoutUnchecked,
    /// Validation lets `graceful_restart_time > 0` through without
    /// `restart_marker`.
    RestartMarkerNotRequired,

    // validation/host.rs
    /// The restart marker is not compared with the other files the daemon
    /// uses, so a marker shared with one of them is accepted.
    MarkerCollisionUnchecked,
}

thread_local! {
    static ACTIVE: Cell<Option<Mutant>> = const { Cell::new(None) };
}

/// Whether `mutant` is on for this thread.
pub(crate) fn active(mutant: Mutant) -> bool {
    ACTIVE.with(|a| a.get() == Some(mutant))
}

/// Whether any mutant is on for this thread.
pub(crate) fn any() -> bool {
    ACTIVE.with(|a| a.get().is_some())
}

/// Switches `mutant` on for this thread until the guard is dropped.
pub(crate) fn activate(mutant: Mutant) -> Guard {
    ACTIVE.with(|a| a.set(Some(mutant)));
    Guard
}

/// See [`activate`].
pub(crate) struct Guard;

impl Drop for Guard {
    fn drop(&mut self) {
        ACTIVE.with(|a| a.set(None));
    }
}
