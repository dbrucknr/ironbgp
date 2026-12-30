// daemon/system_model_tests.rs — the whole route lifecycle against an
// independent model: received and originated routes, import and export
// policy, selection, forwarding, advertisement, queue pressure, peer loss,
// Graceful Restart of a peer and of the daemon, and RPKI egress validation,
// interleaved at random in IPv4 and IPv6 together and each alone.
//
// Why. Each component has its own tests, and each of their models was
// right about its own scope. Three defects escaped because a model's scope
// stopped at a feature boundary: Graceful Restart deferred advertisement
// while selection and forwarding still changed (#546), the OTC egress check
// forgot members known from configuration (#527), and the selection model
// covered IPv4 only (#570). This test drives the real daemon state through
// the paths its event loop and command processor call, and compares what
// every mock peer finally holds, and what the daemon gave the FIB, with a
// model written from the RFCs and ADRs below. The model never calls the
// daemon; the driver feeds both the same events.
//
// # The driver
//
// One `DaemonState`, no event loop, no sockets, and tokio's paused clock, which
// only the driver moves. Five configured peers, each a mock peer with its own table of
// routes it announces and a record of what it holds of ours:
//
// | peer | session | our Role (RFC 9234) | Graceful Restart |
// |---|---|---|---|
// | P0 | eBGP AS 64510 | Provider (P0 is our customer) | yes |
// | P1 | eBGP AS 64511 | Customer (P1 is our provider) | no |
// | P2 | eBGP AS 64502 | Peer | yes |
// | P3 | iBGP AS 64496, or confederation member AS 64501 | none | yes |
// | P4 | eBGP AS 64504 | none | no |
//
// A case's setup chooses whether we are AS 64496 or Member-AS 64500 of
// confederation 64496 (P3 is then a configured member), whether RFC 8893
// egress validation is on, each peer's `advertisement_interval` (none, 0, 5 or
// 30 s) and BLACKHOLE agreement (none, or a prefix it may blackhole, RFC 7999
// §3.3), the session queue's capacity (1, 2 or 64
// UPDATEs), the pump's hold budget (1, 3 or 4096 prefixes), and the
// selection step budget (1 to 4). Small values are the queue pressure: the
// daemon's outbound backlog lives in its own queues and is drained only by
// later pumps (`Pump`, the heartbeat) and by the work other events do.
//
// Events, at random: a peer announces (path, OTC, LOCAL_PREF, AS-loop and
// BLACKHOLE variants), withdraws, or announces one prefix in both families in
// one UPDATE; the controller originates, with BLACKHOLE and NO_EXPORT or
// without, and withdraws; import and export defaults
// change per peer and family; a session ends cleanly (NOTIFICATION) or
// uncleanly (Graceful Restart applies), and comes back, the peer sending its
// whole table again; a GR peer sends End-of-RIB; its Restart Time runs out;
// a peer stops reading its session, and reads again; time passes, with the event
// loop waking for each hold that ends, or getting no turn meanwhile; the
// heartbeat pumps; a selection step runs; the Selection_Deferral_Timer
// fires; a ROA is published; the daemon restarts
// (a new `DaemonState`, selection deferred, End-of-RIB held for the
// controller's replay), either replaying everything before any session or
// timing out with part of it replayed; and the controller completes its
// replay.
//
// The six prefixes overlap: a /26, its two /27s and three of its four /28s
// (likewise in IPv6). So the routes that cover an address change from one to
// another by the events themselves, which is what invariant 9 is about.
//
// At the end of a sequence every peer comes up, every GR peer sends its
// End-of-RIBs, the replay completes, and time passes until every interval has
// ended (then: no selection owed, no outbound work, no MRAI hold, empty queues).
//
// # The model and its sources
//
// `Model` keeps what the RFCs say the daemon's state is, from the events
// alone, and derives from it the table each peer must finally hold:
//
// - Adj-RIB-In and eligibility. RFC 4271 §9.1.2: "If the AS_PATH attribute
//   of a BGP route contains an AS loop, the BGP route should be excluded
//   from the Phase 2 decision function" (RFC 5065 §4: a member's own
//   Member-AS in a confederation segment is the same). The import default,
//   per peer and family (RFC 8212's explicit defaults, set to Accept in the
//   configuration and changed by `SetImport`). RFC 9234 §5 ingress: "If a
//   route with the OTC Attribute is received from a Customer [...] it is a
//   route leak and MUST be considered ineligible"; from a Peer with a value
//   "not equal to the remote (i.e., Peer's) AS number", likewise; "If a
//   route is received from a Provider, a Peer, or an RS and the OTC
//   Attribute is not present, then it MUST be added with a value equal to
//   the AS number of the remote AS."
// - Selection, RFC 4271 §9.1.1 and §9.1.2.2. The degree of preference of an
//   internal (or confederation-member) route is its LOCAL_PREF; of an
//   external one, the configured policy's (100, the default); a LOCAL_PREF
//   received from an external peer "MUST be ignored" (§5.1.5). Then (a), the
//   shortest AS_PATH, confederation segments not counted (RFC 5065 §5.3).
//   The generator gives every (peer, variant) its own path length, so (a)
//   always decides and the later tie-breakers are deliberately out of scope. A locally
//   originated route has an empty path and degree 100.
// - Advertisement, RFC 4271 §9.2 and §5.1.2, RFC 5065 §4.1: to an external
//   peer the path with confederation segments removed and our public AS
//   prepended; to a member our Member-AS prepended in an AS_CONFED_SEQUENCE;
//   to an internal peer unchanged. LOCAL_PREF "SHALL be included in all
//   UPDATE messages that a given BGP speaker sends to other internal peers"
//   and "MUST NOT" be sent to external ones (§5.1.5); to a member it is
//   allowed but not required (RFC 5065 §5.2), so not compared. No route goes
//   back to the peer it was learned from (ADR-066's "source peer"), and none
//   learned from an internal peer goes to another (§9.2; one internal peer
//   here, so the source rule covers it). The export default per peer and
//   family. RFC 9234 §5 egress: toward a Customer or Peer an absent OTC "MUST
//   be added with a value equal to the AS number of the local AS" (the
//   Confederation Identifier on egress from a confederation); a route that
//   carries an OTC "MUST NOT be propagated to Providers, Peers"; and "on
//   egress from the AS Confederation, an UPDATE MUST NOT contain an OTC
//   Attribute with a value corresponding to any Member-AS Number other than
//   the AS Confederation Identifier" (ours, the configured member's, and any
//   in the route's confederation segments; #527). RFC 8893 §3 with RFC 6811
//   §2: with egress validation on, a route Invalid for "the effective origin
//   AS of the route as it will (or would) be announced to the peer" is not
//   sent; an origin that is ours (an empty path, or one ending in a
//   confederation segment) is the public AS (ADR-090).
// - Graceful Restart of a peer, RFC 4724 §4.2 as amended by RFC 8538 §4:
//   after an unclean loss of a GR peer its routes are retained, stale, and
//   still used; "a route (from the peer) previously marked as stale MUST be
//   deleted" when the "N" bit was not exchanged (it never is here); a route
//   the peer sends again replaces its stale one; End-of-RIB removes those
//   still stale; the Restart Time's expiry removes them all. A clean loss
//   (NOTIFICATION, no "N") removes them at once.
// - Graceful Restart of the daemon, RFC 4724 §4.1 and ADR-089: after a
//   restart each family's selection is deferred "until it either (a)
//   receives the End-of-RIB marker from all its peers (excluding [...] the
//   ones that do not advertise the graceful restart capability) or (b) the
//   Selection_Deferral_Timer [...] has expired"; until then "the speaker has
//   no routes to advertise to its peers and no routes to update the
//   forwarding state". A configured peer that is not established blocks
//   release (the wait-set contract `SelectionDeferral::recompute` documents
//   and `deferred_selection_tests` models). The FIB starts empty after a
//   restart (ADR-089: startup removes the routes it installed).
// - The controller's replay, ADR-062: End-of-RIB is withheld from every
//   session until `CompleteReplay`; the replay timeout only starts the
//   sessions. Originated routes do not survive a restart (no store here);
//   the controller replays its desired set. Runtime policy changes do not
//   survive a restart either (no policy store here): the new process starts
//   from the configured defaults.
// - BLACKHOLE, RFC 7999 §3.3: a request is honored only if "The announced
//   prefix is covered by an equal or shorter prefix that the neighboring
//   network is authorized to advertise" and "The receiving party agreed to
//   honor the BLACKHOLE community on the particular BGP session". It is then a
//   null route, whatever the import default; if not honored, nothing. Either
//   way it is no candidate for unicast selection and is sent to no peer, and it
//   replaces the peer's earlier route (`crates/ironbgpd/RFC.md`, "RFC 7999").
//   A route of our own keeps its communities toward every peer (#695).
// - What a peer holds: a mock peer applies UPDATEs as RFC 4271 §3.1 says
//   (an announcement replaces, a withdrawal removes). A GR mock peer keeps
//   our routes stale across an unclean loss or a daemon restart, and drops
//   those still stale at our End-of-RIB (RFC 4724 §4.2, as the receiving
//   speaker; the F bit of our OPEN is not modelled: keeping the stale routes
//   until End-of-RIB is the strictest observer of End-of-RIB's timing).
//
// # Invariants
//
// At quiescence, after every sequence:
//
// 1. every peer holds exactly the model's table, per family: no route
//    missing, none extra, and AS_PATH, OTC, LOCAL_PREF and COMMUNITIES equal;
//    nothing left stale;
// 2. the FIB the daemon programmed equals the model's Loc-RIB, per family,
//    except that a prefix whose best route is originated has no FIB entry
//    (an originated route is not installed, and the route the daemon added
//    for the one it displaced is removed: #305, #323, ADR-109), and one that
//    a peer may blackhole and does is a null route, whatever else there is.
//    Checked after every event too, once the family's selection is complete;
// 3. each session was sent exactly one End-of-RIB per family.
//
// During the run, at every UPDATE a peer receives:
//
// 4. no announcement that export policy, RFC 9234 egress (Role, OTC,
//    confederation members), RFC 8893 egress validation, the source-peer
//    rule, AS-loop eligibility or selection deferral forbids;
// 5. no announcement of a route the peer already holds unchanged, in this
//    session (RFC 4271 §9.2: an UPDATE carries a change; #440);
// 6. no End-of-RIB while the family is deferred or the replay is
//    incomplete, none twice in a session, and at an End-of-RIB the peer
//    holds every route the model owed it since before the End-of-RIB became
//    due (the session's start, the replay's completion, the family's
//    release): a GR peer drops whatever it lacks then (RFC 4724 §4.2);
// 7. while a family is deferred the FIB is given nothing of it;
// 8. while a family is deferred its Loc-RIB selects no learned route
//    (RFC 4724 §4.1: "defer route selection"; #546). Checked after every
//    event, from the daemon's Loc-RIB: the one internal read the model
//    makes, since deferred selection has no other observable effect while
//    advertisement and forwarding are both held.
// 9. an UPDATE or an End-of-RIB leaves an address uncovered at the peer only if
//    the peer's table did, at some moment since the newest route that the peer
//    held for it was made (ADR-101, the promise; #607). An address is covered
//    by any route the peer holds that contains it, fresh or stale (RFC 4271
//    §9.1.4, RFC 4724 §4.2). The peer's table is what invariant 1 compares with
//    at the end, at each moment: the Loc-RIB as export policy passes it. A
//    route was made when the table last came to have it as received. One that
//    is left from before the daemon restarted counts as made when the replay
//    was complete and selection had run, since the new process starts from
//    nothing. A change within one event is not seen, so the tick before
//    selection was complete counts too.
// 10. toward a peer with an `advertisement_interval`, no announcement of a
//     prefix less than that after the previous one in this session was sent
//     (handed to the session), unless its target went to none since or the peer
//     read a withdrawal of it (RFC 4271 §9.2.1.1, ADR-091's recorded deviation
//     for withdrawals), whatever path sends it: a change, a lost session,
//     Graceful Restart, a walk (#180). The interval runs from the send, so a
//     decision that waited in a stalled queue is held from when it went.
// 11. an UPDATE or an End-of-RIB that removes a route that blocks (one with
//     BLACKHOLE) unblocks an address only if the peer's table did: not if a
//     route that blocks it was in the table when the removed one left, and has
//     been since. So a blocked range can be split, or its covering route
//     replaced, with no gap, and only what leaves the set is unblocked (#607).
//     It follows from ADR-101 by the same order of sending, and has the
//     exceptions the record gives ("What is not promised"):
//     - the route that still blocks is itself held back by the interval: the
//       peer holds its older version, which does not block, and RFC 4271
//       §9.2.1.1 forbids the newer one until the interval ends, while a
//       withdrawal does not wait. The address stays covered (invariant 9), and
//       is blocked when the interval ends (invariant 12), or at the event
//       loop's next turn if it gets none then:
//       `a_block_held_back_by_the_interval_starts_when_it_ends`;
//     - an announcement that replaces a blocking route by one that does not,
//       since the order of two announcements is not promised. Not judged.
// 12. whenever time passes and the event loop has done all it can, every peer
//     that reads holds its table. The one difference allowed is a prefix whose
//     interval has not ended, where it holds an older version. So a change held
//     back goes exactly when its interval ends: "the last route selected SHALL
//     be advertised at the end of MinRouteAdvertisementIntervalTimer"
//     (RFC 4271 §9.2.1.1).
//
// No known open defect is tolerated. One that has to be goes behind a constant,
// with a strict `#[ignore]` test beside it.
//
// # Deliberately out of scope
//
// NEXT_HOP and MED values (compared only as part of the "unchanged" check,
// on the wire); tie-breakers after RFC 4271 §9.1.2.2 (a); route reflection;
// ADD-PATH; ROUTE-REFRESH; max-prefix; the RFC 8538 stale timer
// and the "N" bit; the originated-route and policy stores (persistence
// across restart); ROA withdrawal (the test cache only adds); import origin
// validation; NO_EXPORT and the like on a received route; and the event loop's
// own scheduling, which this driver replaces with explicit pump and step events
// and with `run_the_loop`.
//
// # Repeating a failure
//
// A case is the same run every time, in any process
// (`a_case_is_the_same_run_every_time`): the clock is the driver's, and the
// daemon's map of outbound queues hashes by the case's `hash_seed`. A failure
// prints the shrunk case, which can be pasted into a directed test below, and a
// line `cc <seed>`. proptest writes that line to
// `proptest-regressions/daemon/system_model_tests.txt` and runs it before
// any new case; to repeat a failure seen on CI, put its line there.
//
// # Negative controls
//
// See the `negative_control_*` tests at the end: each switches on a mutant
// (`super::mutants`) and shows the randomized model finds it.
//
// Mutants it does not find, by design of its scope: `PendingNotPruned` and
// `PendingNotSwept` (memory bounds, not behaviour), `SelectionInOneHold`,
// `ChangesAheadWaitForTheWalk` and `OneRoutePerUpdate` (pacing, latency and
// packing: the outcome is the same; `deferred_selection_tests`,
// `outbound_model_tests` and the counted-cost tests cover them), and
// `EndOfRibGateOff` (every mock peer negotiates both families).
//
// Of the parts of ADR-101 it finds, at a bearable cost, the three below. The
// others matter in a few sequences out of many thousands (the record gives the
// rates), so `transient_coverage_tests` and `overlap_tests` have a scenario for
// each, with its mutant.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ironbgp_policy::DefaultAction;
use ironbgp_rib::{BestPathChange, RouteBuilder};
use ironbgp_session::message::{
    Capability, CeaseError, GracefulRestartFamily, MpReachNlri, MpUnreachNlri, NotificationError,
    NotificationMessage, PathAttribute, Prefix, UpdateMessage,
};
use ironbgp_session::transport::{TerminationReason, UpdateSender};
use ironbgp_types::{
    AfiSafi, AsPath, AsPathSegment, Asn, Community, NextHop, Nlri, Origin, PartialBits, PeerType,
    Role,
};
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{Config, RngAlgorithm, TestError, TestRng, TestRunner};
use tokio::sync::mpsc;

use super::MraiInstant;
use super::deferral::{Phase, SelectionDeferral};
use super::mutants::{Mutant, activate};
use super::outbound_queue::{HoldLimits, PeerQueue, hold_now, hold_trace};
use super::startup_gate::{ReplayOutcome, StartupGate};
use super::{Class, DaemonState};
use crate::blackhole::BlackholeScope;
use crate::config;
use crate::persistence::PerFamily;

// ── Topology ─────────────────────────────────────────────────────────────────

/// Our public AS: our AS, or the Confederation Identifier.
const PUBLIC_AS: u32 = 64496;
/// Our Member-AS Number, in a confederation.
const MEMBER_AS: u32 = 64500;
/// The configured member peer's Member-AS Number.
const OTHER_MEMBER_AS: u32 = 64501;
/// The AS that pads paths to their length, and the origin of most routes.
const FILLER_AS: u32 = 64505;
/// The first AS of the internal peer's routes (an external AS it learned
/// them from).
const INTERNAL_FIRST_AS: u32 = 64506;
/// An AS on no session.
const FAR_AS: u32 = 64507;

const PEERS: usize = 5;
const PREFIXES: usize = 6;
const GR_RESTART_TIME: u16 = 120;
/// The longest `advertisement_interval` a case sets, in seconds.
const LONGEST_INTERVAL: u16 = 30;
/// More turns of the event loop than any amount of work here takes.
const MAX_TURNS: usize = 1000;

/// The prefixes, over four equal cells of addresses: the first cell of each,
/// and how many it has (4, 2 or 1). 0 is the whole, 1 and 2 its halves, the
/// others quarters.
const CELLS: usize = 4;
const SHAPES: [(usize, usize); PREFIXES] = [(0, 4), (0, 2), (2, 2), (0, 1), (1, 1), (3, 1)];

/// Whether prefix `p` contains the addresses of `cell`.
fn has_cell(p: usize, cell: usize) -> bool {
    let (first, cells) = SHAPES[p];
    (first..first + cells).contains(&cell)
}

/// Whether prefix `q` contains prefix `p`, or is it.
fn contains(q: usize, p: usize) -> bool {
    (0..CELLS).all(|cell| !has_cell(p, cell) || has_cell(q, cell))
}

/// How many bits longer than the whole prefix `p` is.
fn extra_len(p: usize) -> u8 {
    match SHAPES[p].1 {
        4 => 0,
        2 => 1,
        _ => 2,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Fam {
    V4,
    V6,
}

const FAMS: [Fam; 2] = [Fam::V4, Fam::V6];

impl Fam {
    fn i(self) -> usize {
        self as usize
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    External,
    Internal,
    Member,
}

fn peer_addr(k: usize) -> Ipv4Addr {
    Ipv4Addr::new(192, 0, 2, 10 + u8::try_from(k).unwrap())
}

fn peer_ip(k: usize) -> IpAddr {
    IpAddr::V4(peer_addr(k))
}

fn kind(setup: &Setup, k: usize) -> Kind {
    match k {
        3 if setup.confed => Kind::Member,
        3 => Kind::Internal,
        _ => Kind::External,
    }
}

fn remote_as(setup: &Setup, k: usize) -> u32 {
    match k {
        0 => 64510,
        1 => 64511,
        2 => 64502,
        3 if setup.confed => OTHER_MEMBER_AS,
        3 => PUBLIC_AS,
        _ => 64504,
    }
}

/// Our RFC 9234 Role toward peer `k` (`config::PeerRole` is ours).
fn our_role(k: usize) -> Option<Role> {
    match k {
        0 => Some(Role::Provider),
        1 => Some(Role::Customer),
        2 => Some(Role::Peer),
        _ => None,
    }
}

fn graceful(k: usize) -> bool {
    matches!(k, 0 | 2 | 3)
}

/// The first AS of every path peer `k` announces.
fn first_as(setup: &Setup, k: usize) -> u32 {
    match kind(setup, k) {
        Kind::External => remote_as(setup, k),
        Kind::Internal | Kind::Member => INTERNAL_FIRST_AS,
    }
}

fn local_as(setup: &Setup) -> u32 {
    if setup.confed { MEMBER_AS } else { PUBLIC_AS }
}

// ── A case ───────────────────────────────────────────────────────────────────

/// What a case configures.
#[derive(Debug, Clone, Copy)]
struct Setup {
    confed: bool,
    rov: bool,
    /// Each session's UPDATE queue capacity.
    capacity: usize,
    /// The pump's hold budget, in prefixes.
    hold_prefixes: usize,
    /// The selection step budget, in prefixes.
    step: usize,
    mix: Mix,
    /// Each peer's `advertisement_interval`, in seconds (ADR-091: none by
    /// default; 0 is none too).
    intervals: [Option<u16>; PEERS],
    /// Each peer's `send_rate_limit`, in prefixes a second (ADR-123).
    limits: [Option<u32>; PEERS],
    /// Each peer's BLACKHOLE agreement (RFC 7999 §3.3): none, or the prefix it
    /// is authorized to blackhole, in both families.
    scopes: [Option<usize>; PEERS],
    /// Seeds the daemon's maps of peers, and with them the order in which peers
    /// are pumped: part of the case, so that a case is the same run every time.
    hash_seed: u64,
    /// What the driver does wrong, for the negative controls.
    fault: Fault,
}

/// Peer `k`'s MinRouteAdvertisementIntervalTimer, if its changes are
/// rate-limited (RFC 4271 §9.2.1.1).
fn interval(setup: &Setup, k: usize) -> Option<Duration> {
    setup.intervals[k]
        .filter(|&s| s > 0)
        .map(|s| Duration::from_secs(u64::from(s)))
}

/// A step of the driver broken on purpose, where no mutant of the daemon
/// breaks what an assertion protects: the daemon then does what the model
/// does not expect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    /// The event loop wakes a second after a hold's interval has ended.
    LoopWakesLate,
    /// The daemon honors every BLACKHOLE request of a peer with no agreement
    /// (RFC 7999 §3.3, second condition).
    AgreementAssumed,
    /// The daemon takes every agreement to cover the whole range (§3.3, first
    /// condition).
    ScopeWidened,
    /// The daemon knows of no agreement.
    AgreementLost,
    /// The daemon does not see the BLACKHOLE community of a received route.
    TagUnseen,
    /// The same, and the FIB is not compared, which would find it first.
    TagUnseenFibUnchecked,
}

#[derive(Debug, Clone, Copy)]
enum Mix {
    Both,
    OnlyV4,
    OnlyV6,
}

/// An OTC a peer's route carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Otc {
    None,
    /// The sender's own AS (its first AS).
    Sender,
    /// The configured member's Member-AS Number (#527's case).
    Member,
    Far,
}

/// One route a mock peer announces: its path variant and attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ann {
    v: usize,
    otc: Otc,
    /// An external peer sends LOCAL_PREF 300 (to be ignored); an internal or
    /// member one sends 50 instead of 100.
    lp: bool,
    /// The path contains our public AS.
    looped: bool,
    /// It carries the BLACKHOLE community: a request to discard (RFC 7999).
    tag: bool,
}

#[derive(Debug, Clone)]
enum Event {
    Announce {
        peer: usize,
        fam: Fam,
        p: usize,
        ann: Ann,
    },
    /// One UPDATE announcing `p` in both families (IPv6 in MP_REACH_NLRI).
    AnnounceBoth {
        peer: usize,
        p: usize,
        ann: Ann,
    },
    Withdraw {
        peer: usize,
        fam: Fam,
        p: usize,
    },
    /// `tag`: with the BLACKHOLE and NO_EXPORT communities.
    Originate {
        fam: Fam,
        p: usize,
        tag: bool,
    },
    WithdrawOriginated {
        fam: Fam,
        p: usize,
    },
    /// As `Originate` and `WithdrawOriginated`, by the urgent calls (#789):
    /// the peers end with the same.
    OriginateUrgent {
        fam: Fam,
        p: usize,
        tag: bool,
    },
    WithdrawUrgent {
        fam: Fam,
        p: usize,
    },
    SetImport {
        peer: usize,
        fam: Fam,
        accept: bool,
    },
    SetExport {
        peer: usize,
        fam: Fam,
        accept: bool,
    },
    /// The session ends: uncleanly (no NOTIFICATION, RFC 4724 §4.2 applies to
    /// a GR peer) or by a NOTIFICATION (it does not).
    Down {
        peer: usize,
        unclean: bool,
    },
    Up {
        peer: usize,
    },
    PeerEndOfRib {
        peer: usize,
        fam: Fam,
    },
    /// The peer's Restart Time ran out (RFC 4724 §4.2).
    RestartTimeExpired {
        peer: usize,
    },
    /// The peer stops reading its session, or reads again: what it is owed
    /// piles up, and later changes meet it (ADR-022).
    Stall {
        peer: usize,
        stalled: bool,
    },
    /// Time passes. The event loop runs whatever is ready, and wakes for each
    /// release on the way; if `starved`, it does not run meanwhile, and what
    /// was due is late.
    Elapse {
        secs: u16,
        starved: bool,
    },
    /// The event loop's heartbeat.
    Pump,
    /// One bounded step of deferred selection.
    Step,
    DeferralTimer,
    /// A ROA for prefix `p` naming `ROA_ASNS[asn]`.
    RoaAdded {
        fam: Fam,
        p: usize,
        asn: usize,
    },
    /// The daemon restarts. `timeout`: the replay timeout starts the sessions
    /// with the originations in `replayed` (bit `p + 8 * fam`) replayed;
    /// otherwise the controller replays everything and completes first.
    DaemonRestart {
        timeout: bool,
        replayed: u16,
    },
    CompleteReplay,
}

const ROA_ASNS: [u32; 4] = [FILLER_AS, PUBLIC_AS, 64510, FAR_AS];

// ── The model ────────────────────────────────────────────────────────────────

/// A path segment.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Seg {
    Seq(Vec<u32>),
    Set(Vec<u32>),
    ConfedSeq(Vec<u32>),
    ConfedSet(Vec<u32>),
}

/// What a peer is compared on.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Attrs {
    path: Vec<Seg>,
    otc: Option<u32>,
    /// The attributes with the Partial bit set (RFC 4271 §5).
    partial: PartialBits,
    /// LOCAL_PREF; `None` toward a member (RFC 5065 §5.2 allows either).
    lp: Option<u32>,
    /// COMMUNITIES, in order of value.
    communities: Vec<u32>,
}

impl Attrs {
    /// Whether the route asks the peer to discard (RFC 7999 §2).
    fn blocks(&self) -> bool {
        self.communities.contains(&BLACKHOLE)
    }
}

/// RFC 7999 §5: "0xFFFF029A".
const BLACKHOLE: u32 = 0xFFFF_029A;
/// RFC 1997: "NO_EXPORT (0xFFFFFF01)".
const NO_EXPORT: u32 = 0xFFFF_FF01;

/// A route in the model's Adj-RIB-In.
#[derive(Debug, Clone)]
struct InRoute {
    ann: Ann,
    stale: bool,
}

/// Where a selected route came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Local,
    Peer(usize),
}

/// A selected route, after ingress.
#[derive(Debug, Clone)]
struct Best {
    source: Source,
    path: Vec<Seg>,
    otc: Option<u32>,
    /// Whether we attached the OTC, on ingress.
    otc_attached: bool,
    degree: u32,
    communities: Vec<u32>,
}

fn path_len(path: &[Seg]) -> usize {
    path.iter()
        .map(|s| match s {
            Seg::Seq(v) => v.len(),
            Seg::Set(_) => 1,
            Seg::ConfedSeq(_) | Seg::ConfedSet(_) => 0,
        })
        .sum()
}

/// The path peer `k` announces for `ann`. Every (peer, variant) has its own
/// length, so RFC 4271 §9.1.2.2 (a) decides every comparison.
fn announced_path(setup: &Setup, k: usize, ann: Ann) -> Vec<Seg> {
    let mut seq = vec![first_as(setup, k)];
    if ann.looped {
        seq.push(PUBLIC_AS);
    }
    seq.extend(std::iter::repeat_n(FILLER_AS, ann.v * PEERS + k));
    match kind(setup, k) {
        Kind::Member => vec![Seg::ConfedSeq(vec![OTHER_MEMBER_AS]), Seg::Seq(seq)],
        Kind::External | Kind::Internal => vec![Seg::Seq(seq)],
    }
}

fn announced_otc(setup: &Setup, k: usize, otc: Otc) -> Option<u32> {
    match otc {
        Otc::None => None,
        Otc::Sender => Some(first_as(setup, k)),
        Otc::Member => Some(OTHER_MEMBER_AS),
        Otc::Far => Some(FAR_AS),
    }
}

fn announced_lp(setup: &Setup, k: usize, lp: bool) -> Option<u32> {
    match (kind(setup, k), lp) {
        (Kind::External, true) => Some(300),
        (Kind::External, false) => None,
        (_, true) => Some(50),
        (_, false) => Some(100),
    }
}

/// The validity of `p` for `origin` (RFC 6811 §2). Every ROA allows its own
/// length only: one for a prefix around `p` covers it and does not match it.
fn validity(roas: &BTreeSet<(Fam, usize, u32)>, fam: Fam, p: usize, origin: u32) -> Option<bool> {
    let mut covered = false;
    for &(f, q, asn) in roas {
        if f == fam && contains(q, p) {
            covered = true;
            if q == p && asn == origin {
                return Some(true);
            }
        }
    }
    // Covered and not matched: Invalid.
    covered.then_some(false)
}

/// The origin of a path as sent (RFC 6811 §2), ours where it names none
/// (ADR-090).
fn origin_of(path: &[Seg]) -> u32 {
    match path.last() {
        Some(Seg::Seq(v)) => *v.last().unwrap(),
        _ => PUBLIC_AS,
    }
}

struct Model {
    setup: Setup,
    up: [bool; PEERS],
    /// The End-of-RIBs peer `k` has sent in its current session.
    eor_from: [[bool; 2]; PEERS],
    /// What each mock peer announces: its own configuration, which survives
    /// its sessions.
    table: [[BTreeMap<usize, Ann>; 2]; PEERS],
    /// The daemon's Adj-RIBs-In, by RFC 4271 §3.1 and RFC 4724 §4.2.
    adj_in: [[BTreeMap<usize, InRoute>; 2]; PEERS],
    /// A Restart Time is running for the peer (RFC 4724 §4.2).
    retained: [bool; PEERS],
    /// The controller's originations, and those the daemon holds.
    /// (`true`: tagged BLACKHOLE).
    desired: [BTreeMap<usize, bool>; 2],
    originated: [BTreeMap<usize, bool>; 2],
    import: [[bool; 2]; PEERS],
    export: [[bool; 2]; PEERS],
    roas: BTreeSet<(Fam, usize, u32)>,
    deferred: [bool; 2],
    replay_pending: bool,
    /// A clock of operations on the daemon.
    tick: u64,
    /// The time at which each tick was, from the start.
    times: Vec<Duration>,
    established_at: [u64; PEERS],
    replay_completed_at: u64,
    released_at: [u64; 2],
    /// Each (peer, family, prefix)'s target, and when it last changed.
    targets: BTreeMap<(usize, Fam, usize), (Option<Attrs>, u64)>,
    /// Every route owed to each peer for a prefix since the peer last
    /// received that prefix: what may be decided and pending (ADR-022).
    owed_before: BTreeMap<(usize, Fam, usize), Vec<Attrs>>,
    /// Every target each peer has had for a prefix, none included, with the
    /// tick since which.
    history: BTreeMap<(usize, Fam, usize), History>,
    /// The ticks at which a peer's table left a cell uncovered.
    uncovered_at: BTreeMap<(usize, Fam, usize), BTreeSet<u64>>,
    /// The last tick after which a family's selection was deferred or incomplete.
    unselected_at: [u64; 2],
}

impl Model {
    fn new(setup: Setup) -> Self {
        Self {
            setup,
            up: [true; PEERS],
            eor_from: [[false; 2]; PEERS],
            table: Default::default(),
            adj_in: Default::default(),
            retained: [false; PEERS],
            desired: Default::default(),
            originated: Default::default(),
            import: [[true; 2]; PEERS],
            export: [[true; 2]; PEERS],
            roas: BTreeSet::new(),
            deferred: [false; 2],
            replay_pending: false,
            tick: 1,
            times: vec![Duration::ZERO; 2],
            established_at: [1; PEERS],
            replay_completed_at: 0,
            released_at: [0; 2],
            targets: BTreeMap::new(),
            owed_before: BTreeMap::new(),
            history: BTreeMap::new(),
            uncovered_at: BTreeMap::new(),
            unselected_at: [0; 2],
        }
    }

    /// Whether peer `k`'s `ann` for `p` is a BLACKHOLE request to honor: a
    /// null route. RFC 7999 §3.3 allows it only if "The announced prefix is
    /// covered by an equal or shorter prefix that the neighboring network is
    /// authorized to advertise" and "The receiving party agreed to honor the
    /// BLACKHOLE community on the particular BGP session". The agreement
    /// stands in for import policy; a loop and a leak are ineligible whatever
    /// the route asks (RFC 4271 §9.1.2, RFC 9234 §5).
    fn honored(&self, k: usize, p: usize, ann: Ann) -> bool {
        ann.tag
            && self.setup.scopes[k].is_some_and(|scope| contains(scope, p))
            && self.eligible(k, ann).is_some()
    }

    /// Whether some peer's request makes `p` a null route.
    fn null_routed(&self, fam: Fam, p: usize) -> bool {
        (0..PEERS).any(|k| {
            self.adj_in[k][fam.i()]
                .get(&p)
                .is_some_and(|r| self.honored(k, p, r.ann))
        })
    }

    /// Ingress: `None` for an ineligible route (loop, leak, import policy), and
    /// for one tagged BLACKHOLE, honored or not: a request to discard is not a
    /// route to use or to pass on (RFC 7999 §3.2, §3.3; `RFC.md`, "Why a
    /// denied request is not imported as unicast").
    fn ingress(&self, k: usize, fam: Fam, ann: Ann) -> Option<Best> {
        if !self.import[k][fam.i()] || ann.tag {
            return None;
        }
        let (path, otc) = self.eligible(k, ann)?;
        let otc_attached = otc.is_some() && announced_otc(&self.setup, k, ann.otc).is_none();
        // RFC 4271 §9.1.1, §5.1.5.
        let degree = match kind(&self.setup, k) {
            Kind::External => 100,
            Kind::Internal | Kind::Member => announced_lp(&self.setup, k, ann.lp).unwrap_or(100),
        };
        Some(Best {
            source: Source::Peer(k),
            path,
            otc,
            otc_attached,
            degree,
            communities: vec![],
        })
    }

    /// The path and the OTC of peer `k`'s `ann` after ingress, unless it is a
    /// loop or a leak.
    fn eligible(&self, k: usize, ann: Ann) -> Option<(Vec<Seg>, Option<u32>)> {
        let setup = &self.setup;
        let path = announced_path(setup, k, ann);
        // RFC 4271 §9.1.2; RFC 5065 §4.
        let looped = path.iter().any(|s| match s {
            Seg::Seq(v) | Seg::Set(v) => v.contains(&PUBLIC_AS),
            Seg::ConfedSeq(v) | Seg::ConfedSet(v) => setup.confed && v.contains(&MEMBER_AS),
        });
        if looped {
            return None;
        }
        // RFC 9234 §5, ingress.
        let mut otc = announced_otc(setup, k, ann.otc);
        let peer_as = remote_as(setup, k);
        match our_role(k) {
            Some(Role::Provider) if otc.is_some() => return None,
            Some(Role::Peer) if otc.is_some_and(|o| o != peer_as) => return None,
            Some(Role::Customer | Role::Peer) if otc.is_none() => otc = Some(peer_as),
            _ => {}
        }
        Some((path, otc))
    }

    /// RFC 4271 §9.1.2: the Loc-RIB route for `p`, if any.
    fn best(&self, fam: Fam, p: usize) -> Option<Best> {
        let mut candidates: Vec<Best> = (0..PEERS)
            .filter_map(|k| {
                let r = self.adj_in[k][fam.i()].get(&p)?;
                self.ingress(k, fam, r.ann)
            })
            .collect();
        if let Some(&tag) = self.originated[fam.i()].get(&p) {
            candidates.push(Best {
                source: Source::Local,
                path: vec![],
                otc: None,
                otc_attached: false,
                degree: 100,
                communities: if tag {
                    vec![BLACKHOLE, NO_EXPORT]
                } else {
                    vec![]
                },
            });
        }
        // §9.1.1 degree, then §9.1.2.2 (a); the generator leaves no tie.
        candidates.sort_by_key(|b| (std::cmp::Reverse(b.degree), path_len(&b.path)));
        if let [a, b, ..] = candidates.as_slice() {
            assert!(
                (a.degree, path_len(&a.path)) != (b.degree, path_len(&b.path)),
                "the generator made a tie: {a:?} {b:?}"
            );
        }
        candidates.into_iter().next()
    }

    /// The path sent toward `j` (RFC 4271 §5.1.2, RFC 5065 §4.1).
    fn path_toward(&self, j: usize, path: &[Seg]) -> Vec<Seg> {
        match kind(&self.setup, j) {
            Kind::External => {
                let mut out: Vec<Seg> = path
                    .iter()
                    .filter(|s| matches!(s, Seg::Seq(_) | Seg::Set(_)))
                    .cloned()
                    .collect();
                match out.first_mut() {
                    Some(Seg::Seq(v)) => v.insert(0, PUBLIC_AS),
                    _ => out.insert(0, Seg::Seq(vec![PUBLIC_AS])),
                }
                out
            }
            Kind::Member => {
                let mut out = path.to_vec();
                match out.first_mut() {
                    Some(Seg::ConfedSeq(v)) => v.insert(0, MEMBER_AS),
                    _ => out.insert(0, Seg::ConfedSeq(vec![MEMBER_AS])),
                }
                out
            }
            Kind::Internal => path.to_vec(),
        }
    }

    /// The Member-AS Numbers an OTC must not carry out of the confederation.
    fn members(best: &Best) -> BTreeSet<u32> {
        let mut members = BTreeSet::from([MEMBER_AS, OTHER_MEMBER_AS]);
        for s in &best.path {
            if let Seg::ConfedSeq(v) | Seg::ConfedSet(v) = s {
                members.extend(v);
            }
        }
        members.remove(&PUBLIC_AS);
        members
    }

    /// What peer `j` should hold for `p`, whatever the session and deferral
    /// state: the steady state the daemon owes it.
    fn target(&self, j: usize, fam: Fam, p: usize) -> Option<Attrs> {
        let best = self.best(fam, p)?;
        if best.source == Source::Peer(j) || !self.export[j][fam.i()] {
            return None;
        }
        let jk = kind(&self.setup, j);
        if let Source::Peer(k) = best.source
            && jk == Kind::Internal
            && kind(&self.setup, k) == Kind::Internal
        {
            return None;
        }
        // RFC 9234 §5, egress.
        let mut otc = best.otc;
        let mut otc_attached = best.otc_attached;
        match our_role(j) {
            Some(Role::Customer | Role::Peer) if otc.is_some() => return None,
            Some(Role::Provider | Role::Peer) if otc.is_none() => {
                otc = Some(PUBLIC_AS);
                otc_attached = true;
            }
            _ => {}
        }
        // RFC 4271 §5: "If they are not attached by the originator, the
        // Partial bit in the Attribute Flags octet is set to 1." Of a route we
        // originate, we are the originator. A peer sends its own with the bit
        // clear, and nothing here sets it then.
        let mut partial = PartialBits::NONE;
        partial.set(
            PartialBits::ONLY_TO_CUSTOMER,
            otc_attached && best.source != Source::Local,
        );
        if self.setup.confed
            && jk == Kind::External
            && otc.is_some_and(|o| Self::members(&best).contains(&o))
        {
            return None;
        }
        let path = self.path_toward(j, &best.path);
        // RFC 8893 §3, RFC 6811 §2.
        if self.setup.rov && validity(&self.roas, fam, p, origin_of(&path)) == Some(false) {
            return None;
        }
        let lp = (jk == Kind::Internal).then_some(best.degree);
        // RFC 7999 §3.2 has the *receiver* add NO_EXPORT or NO_ADVERTISE, and
        // RFC 1997 restricts what is done with a route *received* with one: an
        // originated route goes to every peer with its communities (#695).
        Some(Attrs {
            path,
            otc,
            partial,
            lp,
            communities: best.communities,
        })
    }

    /// Records the targets that changed since the last call, and which cells
    /// each peer's table leaves uncovered. `selected`: the families in which
    /// selection is complete, if it was deferred.
    fn retarget(&mut self, selected: [bool; 2]) {
        self.record_targets();
        for fam in FAMS {
            if !selected[fam.i()] {
                self.unselected_at[fam.i()] = self.tick;
            }
            for j in 0..PEERS {
                for cell in 0..CELLS {
                    let covered = (0..PREFIXES).any(|p| {
                        has_cell(p, cell)
                            && self
                                .targets
                                .get(&(j, fam, p))
                                .is_some_and(|t| t.0.is_some())
                    });
                    if !covered {
                        self.uncovered_at
                            .entry((j, fam, cell))
                            .or_default()
                            .insert(self.tick);
                    }
                }
            }
        }
    }

    /// When `attrs`, sent to `j` for `p` at `sent_at`, was made: the last tick
    /// until then at which the peer's table came to have it.
    fn made(&self, j: usize, fam: Fam, p: usize, attrs: &Attrs, sent_at: u64) -> Option<u64> {
        let history = self.history.get(&(j, fam, p))?;
        let last = history
            .iter()
            .rev()
            .find(|(at, a)| *at <= sent_at && a.as_ref() == Some(attrs))?;
        Some(last.0)
    }

    /// The last tick until `by` at which `j`'s table came to have nothing for
    /// `p`.
    fn left(&self, j: usize, fam: Fam, p: usize, by: u64) -> Option<u64> {
        let history = self.history.get(&(j, fam, p))?;
        let last = history
            .iter()
            .rev()
            .find(|(at, a)| *at <= by && a.is_none())?;
        Some(last.0)
    }

    /// Whether `j`'s table had a route for `p` that blocks, from tick `from`
    /// until tick `to`.
    fn blocked_throughout(&self, j: usize, fam: Fam, p: usize, from: u64, to: u64) -> bool {
        let Some(history) = self.history.get(&(j, fam, p)) else {
            return false;
        };
        let blocks = |a: &Option<Attrs>| a.as_ref().is_some_and(Attrs::blocks);
        let first = history.iter().rposition(|(at, _)| *at <= from);
        first.is_some_and(|first| {
            history[first..]
                .iter()
                .take_while(|(at, _)| *at <= to)
                .all(|(_, a)| blocks(a))
        })
    }

    /// The time at `tick`.
    fn time(&self, tick: u64) -> Duration {
        self.times[usize::try_from(tick).unwrap()]
    }

    fn record_targets(&mut self) {
        for j in 0..PEERS {
            for fam in FAMS {
                for p in 0..PREFIXES {
                    let now = self.target(j, fam, p);
                    let tick = self.tick;
                    let entry = self.targets.entry((j, fam, p)).or_insert((None, 0));
                    if entry.0 != now {
                        *entry = (now.clone(), tick);
                        self.history
                            .entry((j, fam, p))
                            .or_default()
                            .push((tick, now.clone()));
                        if let Some(a) = now {
                            self.owed_before.entry((j, fam, p)).or_default().push(a);
                        }
                    }
                }
            }
        }
    }

    /// RFC 4724 §4.1 (a): a deferred family is released once every
    /// configured peer is established and every GR one has sent its
    /// End-of-RIB.
    fn gate(&mut self) {
        for fam in FAMS {
            if self.deferred[fam.i()]
                && (0..PEERS).all(|k| self.up[k] && (!graceful(k) || self.eor_from[k][fam.i()]))
            {
                self.deferred[fam.i()] = false;
                self.released_at[fam.i()] = self.tick;
            }
        }
    }

    /// When an End-of-RIB of `fam` to `j` became due.
    fn eor_due(&self, j: usize, fam: Fam) -> u64 {
        self.established_at[j]
            .max(self.replay_completed_at)
            .max(self.released_at[fam.i()])
    }
}

// ── Wire helpers ─────────────────────────────────────────────────────────────

fn addr_v4(p: usize) -> Ipv4Addr {
    Ipv4Addr::new(198, 51, 100, u8::try_from(SHAPES[p].0 * 16).unwrap())
}

fn addr_v6(p: usize) -> Ipv6Addr {
    let cell = u16::try_from(SHAPES[p].0).unwrap();
    Ipv6Addr::new(0x2001, 0xdb8, 0x10 + cell, 0, 0, 0, 0, 0)
}

fn prefix_v4(p: usize) -> Nlri<Ipv4Addr> {
    Nlri::new(addr_v4(p), 26 + extra_len(p)).unwrap()
}

fn prefix_v6(p: usize) -> Nlri<Ipv6Addr> {
    Nlri::new(addr_v6(p), 46 + extra_len(p)).unwrap()
}

fn index_v4(n: &Nlri<Ipv4Addr>) -> usize {
    (0..PREFIXES)
        .find(|&p| prefix_v4(p) == *n)
        .unwrap_or(usize::MAX)
}

fn index_v6(n: &Nlri<Ipv6Addr>) -> usize {
    (0..PREFIXES)
        .find(|&p| prefix_v6(p) == *n)
        .unwrap_or(usize::MAX)
}

fn to_as_path(path: &[Seg]) -> AsPath {
    let asns = |v: &[u32]| v.iter().copied().map(Asn::new).collect::<Vec<_>>();
    AsPath::from_segments(
        path.iter()
            .map(|s| match s {
                Seg::Seq(v) => AsPathSegment::Sequence(asns(v)),
                Seg::Set(v) => AsPathSegment::Set(asns(v)),
                Seg::ConfedSeq(v) => AsPathSegment::ConfedSequence(asns(v)),
                Seg::ConfedSet(v) => AsPathSegment::ConfedSet(asns(v)),
            })
            .collect(),
    )
}

fn from_as_path(path: &AsPath) -> Vec<Seg> {
    let asns = |v: &[Asn]| v.iter().map(|a| a.as_u32()).collect::<Vec<_>>();
    path.segments()
        .iter()
        .map(|s| match s {
            AsPathSegment::Sequence(v) => Seg::Seq(asns(v)),
            AsPathSegment::Set(v) => Seg::Set(asns(v)),
            AsPathSegment::ConfedSequence(v) => Seg::ConfedSeq(asns(v)),
            AsPathSegment::ConfedSet(v) => Seg::ConfedSet(asns(v)),
        })
        .collect()
}

/// The attributes peer `k` sends with `ann` (no NLRI).
fn wire_attributes(setup: &Setup, k: usize, ann: Ann) -> Vec<PathAttribute> {
    let mut attributes = vec![
        PathAttribute::Origin(Origin::Igp),
        PathAttribute::AsPath(to_as_path(&announced_path(setup, k, ann))),
    ];
    if let Some(lp) = announced_lp(setup, k, ann.lp) {
        attributes.push(PathAttribute::LocalPref(lp));
    }
    if let Some(otc) = announced_otc(setup, k, ann.otc) {
        attributes.push(PathAttribute::OnlyToCustomer(Asn::new(otc)));
    }
    let unseen = matches!(setup.fault, Fault::TagUnseen | Fault::TagUnseenFibUnchecked);
    if ann.tag && !unseen {
        attributes.push(PathAttribute::Communities(vec![Community::new(BLACKHOLE)]));
    }
    attributes
}

fn mp_reach(p: usize) -> PathAttribute {
    PathAttribute::MpReachNlri(MpReachNlri {
        afi_safi: AfiSafi::IPV6_UNICAST,
        next_hop: NextHop::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)),
        prefixes: vec![Prefix::V6(prefix_v6(p))],
    })
}

fn announce_msg(setup: &Setup, k: usize, fams: &[Fam], p: usize, ann: Ann) -> UpdateMessage {
    let mut attributes = wire_attributes(setup, k, ann);
    let mut announced = vec![];
    for fam in fams {
        match fam {
            Fam::V4 => {
                attributes.push(PathAttribute::NextHop(Ipv4Addr::new(192, 0, 2, 1)));
                announced.push(prefix_v4(p));
            }
            Fam::V6 => attributes.push(mp_reach(p)),
        }
    }
    UpdateMessage {
        withdrawn: vec![],
        attributes,
        announced,
    }
}

fn withdraw_msg(fam: Fam, p: usize) -> UpdateMessage {
    match fam {
        Fam::V4 => UpdateMessage {
            withdrawn: vec![prefix_v4(p)],
            attributes: vec![],
            announced: vec![],
        },
        Fam::V6 => UpdateMessage {
            withdrawn: vec![],
            attributes: vec![PathAttribute::MpUnreachNlri(MpUnreachNlri {
                afi_safi: AfiSafi::IPV6_UNICAST,
                prefixes: vec![Prefix::V6(prefix_v6(p))],
            })],
            announced: vec![],
        },
    }
}

/// RFC 4724 §2: the End-of-RIB marker of `fam`.
fn end_of_rib(fam: Fam) -> UpdateMessage {
    match fam {
        Fam::V4 => UpdateMessage {
            withdrawn: vec![],
            attributes: vec![],
            announced: vec![],
        },
        Fam::V6 => UpdateMessage {
            withdrawn: vec![],
            attributes: vec![PathAttribute::MpUnreachNlri(MpUnreachNlri {
                afi_safi: AfiSafi::IPV6_UNICAST,
                prefixes: vec![],
            })],
            announced: vec![],
        },
    }
}

fn originated(
    fam: Fam,
    p: usize,
    tag: bool,
) -> (
    Option<ironbgp_rib::Route<Ipv4Addr>>,
    Option<ironbgp_rib::Route<Ipv6Addr>>,
) {
    fn build<A: ironbgp_types::IpAddress>(
        nlri: Nlri<A>,
        next_hop: NextHop,
        tag: bool,
    ) -> ironbgp_rib::Route<A> {
        let mut route = RouteBuilder::new(nlri, Origin::Igp, AsPath::new())
            .next_hop(next_hop)
            .peer_type(PeerType::Local);
        if tag {
            route = route
                .community(Community::new(BLACKHOLE))
                .community(Community::new(NO_EXPORT));
        }
        route.build()
    }
    match fam {
        Fam::V4 => {
            let next_hop = NextHop::V4(Ipv4Addr::new(192, 0, 2, 100));
            (Some(build(prefix_v4(p), next_hop, tag)), None)
        }
        Fam::V6 => {
            let next_hop = NextHop::V6("2001:db8::100".parse().unwrap());
            (None, Some(build(prefix_v6(p), next_hop, tag)))
        }
    }
}

// ── The mock peers ───────────────────────────────────────────────────────────

/// A route a mock peer holds of ours.
#[derive(Debug, Clone)]
struct Got {
    attrs: Attrs,
    /// Every attribute as received, the MP_REACH_NLRI's NLRI aside: for
    /// "unchanged".
    wire: Vec<PathAttribute>,
    stale: bool,
    /// When it was made (invariant 9): `None` for a route from before the
    /// daemon restarted.
    made: Option<u64>,
}

#[derive(Default)]
struct MockPeer {
    rx: Option<mpsc::Receiver<UpdateMessage>>,
    held: [BTreeMap<usize, Got>; 2],
    eors: [usize; 2],
    /// For each prefix, the tick at which its last announcement on this
    /// session was sent, if no withdrawal followed (RFC 4271 §9.2.1.1).
    last_sent_at: [BTreeMap<usize, u64>; 2],
    /// It does not read its session for now.
    stalled: bool,
    /// It has not read all that came while it did not.
    behind: bool,
    /// The tick at which each message it has not read was sent.
    sent_at: VecDeque<u64>,
}

impl MockPeer {
    /// Whether some route it holds contains `cell`.
    fn covers(&self, fam: Fam, cell: usize) -> bool {
        self.held[fam.i()].keys().any(|&p| has_cell(p, cell))
    }

    /// The prefixes for which it holds a route that blocks.
    fn blocks(&self, fam: Fam) -> BTreeSet<usize> {
        self.held[fam.i()]
            .iter()
            .filter(|(_, got)| got.attrs.blocks())
            .map(|(&p, _)| p)
            .collect()
    }

    /// For each covered cell, when the newest route that contains it was made;
    /// `restarted_at` for one from before the daemon restarted.
    fn covered_since(&self, fam: Fam, restarted_at: u64) -> BTreeMap<usize, u64> {
        (0..CELLS)
            .filter_map(|cell| {
                let newest = self.held[fam.i()]
                    .iter()
                    .filter(|(p, _)| has_cell(**p, cell))
                    .map(|(_, got)| got.made.unwrap_or(restarted_at))
                    .max()?;
                Some((cell, newest))
            })
            .collect()
    }
}

/// Where a run is.
#[derive(Debug, Clone, Copy)]
enum At {
    Event(usize),
    /// Past the last event ([`Driver::quiesce`]).
    Quiesce,
}

impl std::fmt::Display for At {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Event(i) => write!(f, "event {i}"),
            Self::Quiesce => write!(f, "after the last event"),
        }
    }
}

/// Counts a run reports.
#[derive(Debug, Default, Clone, Copy)]
struct Stats {
    updates: usize,
    announcements: usize,
    withdrawals: usize,
    /// Withdrawals of a prefix the peer did not hold.
    needless_withdrawals: usize,
    eors: usize,
    settle_rounds: usize,
    restarts: usize,
    /// Times the loop had nothing to do but wait for a `send_rate_limit`.
    limit_waits: usize,
}

// ── The driver ───────────────────────────────────────────────────────────────

/// Each target, none included, with the tick since which.
type History = Vec<(u64, Option<Attrs>)>;

type Transcript = Vec<(usize, u64, UpdateMessage)>;

struct Driver<'t> {
    setup: Setup,
    /// The clock the daemon reads (tokio's, paused): it moves only in
    /// [`advance`](Self::advance).
    clock: &'t tokio::runtime::Runtime,
    started: MraiInstant,
    state: DaemonState,
    fib: Arc<Kernel>,
    rtr: ironbgp_rpki::RtrHandle,
    peers: Vec<MockPeer>,
    model: Model,
    stats: Stats,
    /// The event being applied, for messages.
    at: At,
    /// The ticks at which the event loop released what was due.
    released_at: Vec<u64>,
    /// Every UPDATE read, with its reader and the tick it was sent at.
    transcript: Transcript,
}

fn peer_config(setup: &Setup, k: usize) -> config::PeerConfig {
    config::PeerConfig {
        ebgp_multihop: None,
        ttl_security_hops: None,
        address: peer_ip(k),
        port: 179,
        remote_as: remote_as(setup, k),
        import_default: Some(config::ImportDefault::Accept),
        export_default: Some(config::ExportDefault::Accept),
        import_default_v6: None,
        md5_password: None,
        is_rr_client: false,
        next_hop_self: false,
        originated_next_hop_v4: Default::default(),
        originated_next_hop_v6: Default::default(),
        hold_time: None,
        shutdown_message: None,
        connect_retry_time: None,
        advertisement_interval: setup.intervals[k],
        max_prefixes_v4: None,
        max_prefixes_v6: None,
        max_prefixes_restart: None,
        idle_hold_time: None,
        max_idle_hold_time: None,
        send_rate_limit: setup.limits[k],
        automatic_retry_limit: None,
        role: our_role(k).map(|r| match r {
            Role::Provider => config::PeerRole::Provider,
            Role::Customer => config::PeerRole::Customer,
            _ => config::PeerRole::Peer,
        }),
        confederation_member: kind(setup, k) == Kind::Member,
        stale_route_time: Default::default(),
        blackhole_authorized_prefixes: match setup.fault {
            Fault::AgreementLost => None,
            Fault::AgreementAssumed => setup.scopes[k].or(Some(0)),
            Fault::ScopeWidened => setup.scopes[k].and(Some(0)),
            _ => setup.scopes[k],
        }
        .map(|p| {
            BlackholeScope::new([prefix_v4(p).to_string(), prefix_v6(p).to_string()]).unwrap()
        }),
    }
}

fn gr_capability(forwarding: bool) -> Capability {
    Capability::GracefulRestart {
        restart_flags: 0,
        restart_time: GR_RESTART_TIME,
        families: [AfiSafi::IPV4_UNICAST, AfiSafi::IPV6_UNICAST]
            .into_iter()
            .map(|afi_safi| GracefulRestartFamily {
                afi_safi,
                forwarding_preserved: forwarding,
            })
            .collect(),
    }
}

/// The capabilities peer `k`'s OPEN carries.
fn peer_capabilities(setup: &Setup, k: usize) -> Vec<Capability> {
    let mut caps = vec![
        Capability::MultiProtocol(AfiSafi::IPV4_UNICAST),
        Capability::MultiProtocol(AfiSafi::IPV6_UNICAST),
        Capability::FourByteAsn(remote_as(setup, k)),
    ];
    if graceful(k) {
        caps.push(gr_capability(true));
    }
    // The peer's Role is the counterpart of ours (RFC 9234 §4.2).
    if let Some(role) = our_role(k) {
        caps.push(Capability::Role(match role {
            Role::Provider => Role::Customer,
            Role::Customer => Role::Provider,
            other => other,
        }));
    }
    caps
}

fn peer_type(setup: &Setup, k: usize) -> PeerType {
    match kind(setup, k) {
        Kind::External => PeerType::External,
        Kind::Internal => PeerType::Internal,
        Kind::Member => PeerType::ConfedMember,
    }
}

/// A new daemon process: its configured peers, a recording FIB, and the
/// case's budgets. Its sessions' queues are closed until they establish.
fn new_daemon(setup: &Setup, rtr: &ironbgp_rpki::RtrHandle) -> (DaemonState, Arc<Kernel>) {
    let configs: Vec<_> = (0..PEERS).map(|k| peer_config(setup, k)).collect();
    let senders = (0..PEERS)
        .map(|k| (peer_ip(k), mpsc::channel(1).0))
        .collect();
    let mut state = DaemonState::new(
        local_as(setup),
        Ipv4Addr::new(192, 0, 2, 100),
        None,
        None,
        setup.confed.then_some(PUBLIC_AS),
        &configs,
        senders,
        vec![gr_capability(false)],
    );
    Arc::make_mut(&mut state.rib).local_ipv6 = Some("2001:db8::100".parse().unwrap());
    let seed = setup.hash_seed;
    let hasher = || ahash::RandomState::with_seeds(seed, 1, 2, 3);
    state.outbound = HashMap::with_hasher(hasher());
    let fib = Arc::new(Kernel::default());
    state.fib_manager = Some(Arc::clone(&fib) as Arc<dyn crate::fib::ApplyFibChange>);
    state.hold_limits = HoldLimits {
        prefixes: setup.hold_prefixes,
        time: Duration::from_secs(3600),
    };
    if setup.rov {
        state.install_rpki_export_terms(rtr);
    }
    (state, fib)
}

impl<'t> Driver<'t> {
    fn new(setup: Setup, clock: &'t tokio::runtime::Runtime) -> Self {
        let rtr = ironbgp_rpki::for_testing(std::iter::empty(), std::iter::empty());
        let (state, fib) = new_daemon(&setup, &rtr);
        let mut model = Model::new(setup);
        model.up = [false; PEERS];
        Self {
            setup,
            clock,
            started: MraiInstant::now(),
            state,
            fib,
            rtr,
            peers: (0..PEERS).map(|_| MockPeer::default()).collect(),
            model,
            stats: Stats::default(),
            at: At::Event(0),
            released_at: vec![],
            transcript: vec![],
        }
    }

    /// Brings the sessions up, applies `events`, lets the daemon settle, and
    /// checks every invariant.
    fn run(&mut self, events: &[Event]) -> Result<(), String> {
        for k in 0..PEERS {
            self.up(k)?;
        }
        for (i, e) in events.iter().enumerate() {
            self.at = At::Event(i);
            if std::env::var_os("IRONBGP_SYSTEM_MODEL_TRACE").is_some() {
                eprintln!("event {i}: {e:?}");
            }
            self.apply(e)?;
        }
        self.quiesce()?;
        self.check_final()
    }

    /// The families in which selection is not deferred, or has been made up.
    fn selected(&self) -> [bool; 2] {
        let deferral = &self.state.selection_deferral;
        [deferral.v4_phase(), deferral.v6_phase()].map(|phase| phase == Phase::Released)
    }

    /// One operation on the daemon: the model's clock moves on, and the
    /// event loop's flush follows (as at the end of each event batch).
    fn tick(&mut self) {
        self.model.tick += 1;
        self.model.times.push(self.now());
    }

    /// The time since the start.
    fn now(&self) -> Duration {
        MraiInstant::now().duration_since(self.started)
    }

    /// Moves the clock to `to`.
    fn advance(&mut self, to: Duration) {
        let by = to.checked_sub(self.now()).expect("time only passes");
        self.clock.block_on(tokio::time::advance(by));
        // The limits' clock, which is another one, moves with it.
        hold_trace::advance(by);
        self.tick();
    }

    fn flush(&mut self) -> Result<(), String> {
        self.state.flush_pending();
        self.model.retarget(self.selected());
        self.observe()
    }

    fn route_update(&mut self, k: usize, msg: UpdateMessage) -> Result<(), String> {
        self.tick();
        if let Some(n) = self.state.on_route_update(peer_ip(k), msg) {
            return Err(format!(
                "{}: P{k}'s UPDATE reset the session: {n:?}",
                self.at
            ));
        }
        self.model.gate();
        self.flush()
    }

    fn up(&mut self, k: usize) -> Result<(), String> {
        if self.model.up[k] {
            return Ok(());
        }
        let (tx, rx) = mpsc::channel(self.setup.capacity);
        self.peers[k].rx = Some(rx);
        self.peers[k].eors = [0; 2];
        self.tick();
        self.model.up[k] = true;
        self.model.eor_from[k] = [false; 2];
        self.model.retained[k] = false;
        self.model.established_at[k] = self.model.tick;
        // As the event loop does for a session's `Established`.
        self.state
            .adopt_update_queue(peer_ip(k), Some(UpdateSender(tx)));
        self.state.on_established(
            peer_ip(k),
            peer_addr(k),
            peer_type(&self.setup, k),
            remote_as(&self.setup, k),
            90,
            &peer_capabilities(&self.setup, k),
            None,
        );
        self.model.gate();
        self.flush()?;
        // The peer sends its table.
        for fam in FAMS {
            let table: Vec<(usize, Ann)> = self.model.table[k][fam.i()]
                .iter()
                .map(|(&p, &a)| (p, a))
                .collect();
            for (p, ann) in table {
                self.model.adj_in[k][fam.i()].insert(p, InRoute { ann, stale: false });
                let msg = announce_msg(&self.setup, k, &[fam], p, ann);
                self.route_update(k, msg)?;
            }
        }
        Ok(())
    }

    fn down(&mut self, k: usize, unclean: bool) -> Result<(), String> {
        if !self.model.up[k] {
            return Ok(());
        }
        self.observe()?;
        self.lose_session(k, unclean);
        self.tick();
        self.model.up[k] = false;
        self.model.eor_from[k] = [false; 2];
        let retain = unclean && graceful(k);
        for fam in FAMS {
            let adj = &mut self.model.adj_in[k][fam.i()];
            if retain {
                // RFC 8538 §4: without "N", what is still stale goes; the
                // rest is retained, stale (RFC 4724 §4.2).
                adj.retain(|_, r| !r.stale);
                for r in adj.values_mut() {
                    r.stale = true;
                }
            } else {
                adj.clear();
            }
        }
        self.model.retained[k] = retain;
        let reason = if unclean {
            TerminationReason::Unclean
        } else {
            TerminationReason::Notification(NotificationMessage {
                error: NotificationError::Cease(CeaseError::AdministrativeReset),
                data: vec![],
            })
        };
        super::handle_session_terminated(&mut self.state, peer_ip(k), reason);
        self.flush()
    }

    /// The mock peer's side of a lost session: a GR peer keeps our routes
    /// stale after an unclean loss (RFC 4724 §4.2), any other drops them.
    fn lose_session(&mut self, k: usize, unclean: bool) {
        // What the next session is owed starts from what is owed now.
        let m = &mut self.model;
        m.owed_before.retain(|&(j, ..), _| j != k);
        for (&(j, fam, p), (target, _)) in &m.targets {
            if let (true, Some(a)) = (j == k, target) {
                m.owed_before.insert((j, fam, p), vec![a.clone()]);
            }
        }
        let peer = &mut self.peers[k];
        peer.rx = None;
        peer.behind = peer.stalled;
        peer.sent_at.clear();
        peer.last_sent_at = Default::default();
        for held in &mut peer.held {
            if unclean && graceful(k) {
                for g in held.values_mut() {
                    g.stale = true;
                }
            } else {
                held.clear();
            }
        }
    }

    fn originate(&mut self, fam: Fam, p: usize, tag: bool) -> Result<(), String> {
        self.tick();
        self.model.desired[fam.i()].insert(p, tag);
        self.model.originated[fam.i()].insert(p, tag);
        match originated(fam, p, tag) {
            (Some(r), _) => self.state.originate_route(r),
            (_, Some(r)) => self.state.originate_route_v6(r),
            _ => unreachable!(),
        }
        self.flush()
    }

    fn withdraw_originated(&mut self, fam: Fam, p: usize) -> Result<(), String> {
        self.tick();
        self.model.desired[fam.i()].remove(&p);
        self.model.originated[fam.i()].remove(&p);
        match fam {
            Fam::V4 => self.state.withdraw_originated_route(prefix_v4(p)),
            Fam::V6 => self.state.withdraw_originated_route_v6(prefix_v6(p)),
        }
        self.flush()
    }

    fn originate_urgent(&mut self, fam: Fam, p: usize, tag: bool) -> Result<(), String> {
        self.tick();
        self.model.desired[fam.i()].insert(p, tag);
        self.model.originated[fam.i()].insert(p, tag);
        match originated(fam, p, tag) {
            (Some(r), _) => self.state.originate_routes_as(Class::Urgent, vec![r]),
            (_, Some(r)) => self.state.originate_routes_v6_as(Class::Urgent, vec![r]),
            _ => unreachable!(),
        }
        self.flush()
    }

    fn withdraw_urgent(&mut self, fam: Fam, p: usize) -> Result<(), String> {
        self.tick();
        self.model.desired[fam.i()].remove(&p);
        self.model.originated[fam.i()].remove(&p);
        match fam {
            Fam::V4 => self
                .state
                .withdraw_originated_routes_as(Class::Urgent, &[prefix_v4(p)]),
            Fam::V6 => self
                .state
                .withdraw_originated_routes_v6_as(Class::Urgent, &[prefix_v6(p)]),
        }
        self.flush()
    }

    /// The controller replays, as one batch per family, what it wants and
    /// the daemon does not hold.
    fn replay(&mut self, only: impl Fn(Fam, usize) -> bool) -> Result<(), String> {
        for fam in FAMS {
            let missing: Vec<(usize, bool)> = self.model.desired[fam.i()]
                .iter()
                .map(|(&p, &tag)| (p, tag))
                .filter(|(p, _)| !self.model.originated[fam.i()].contains_key(p) && only(fam, *p))
                .collect();
            if missing.is_empty() {
                continue;
            }
            self.tick();
            match fam {
                Fam::V4 => self.state.originate_routes(
                    missing
                        .iter()
                        .filter_map(|&(p, tag)| originated(fam, p, tag).0)
                        .collect(),
                ),
                Fam::V6 => self.state.originate_routes_v6(
                    missing
                        .iter()
                        .filter_map(|&(p, tag)| originated(fam, p, tag).1)
                        .collect(),
                ),
            }
            self.model.originated[fam.i()].extend(missing);
            self.flush()?;
        }
        Ok(())
    }

    /// `CompleteReplay`: the synchronous part of `replay::complete_replay`
    /// (the held sessions' start is the driver's `Up`).
    fn complete_replay(&mut self) -> Result<(), String> {
        if !self.model.replay_pending {
            return Ok(());
        }
        self.replay(|_, _| true)?;
        self.tick();
        let withheld = self.state.startup_gate.withholds_end_of_rib();
        let outcome = self.state.startup_gate.complete();
        if outcome != ReplayOutcome::Released && withheld {
            self.state.release_end_of_rib();
        }
        self.model.replay_pending = false;
        self.model.replay_completed_at = self.model.tick;
        self.flush()
    }

    fn restart_daemon(&mut self, timeout: bool, replayed: u16) -> Result<(), String> {
        self.observe()?;
        self.stats.restarts += 1;
        for k in 0..PEERS {
            if self.model.up[k] {
                // The process is gone: no NOTIFICATION.
                self.lose_session(k, true);
            }
            for got in self.peers[k].held.iter_mut().flat_map(BTreeMap::values_mut) {
                got.made = None;
            }
        }
        self.tick();
        let (mut state, fib) = new_daemon(&self.setup, &self.rtr);
        state.selection_deferral = SelectionDeferral::new(Instant::now(), 120);
        state.selection_deferral.set_step_prefixes(self.setup.step);
        state.startup_gate = StartupGate::new(60);
        self.state = state;
        self.fib = fib;
        let m = &mut self.model;
        m.up = [false; PEERS];
        m.eor_from = [[false; 2]; PEERS];
        m.adj_in = Default::default();
        m.retained = [false; PEERS];
        m.originated = Default::default();
        m.import = [[true; 2]; PEERS];
        m.export = [[true; 2]; PEERS];
        m.deferred = [true; 2];
        m.replay_pending = true;
        m.retarget([false; 2]);
        if timeout {
            self.replay(|fam, p| replayed & (1 << (p + 8 * fam.i())) != 0)?;
            self.tick();
            if !self.state.startup_gate.expire() {
                return Err(format!(
                    "{}: the replay timeout did not expire the gate",
                    self.at
                ));
            }
            self.flush()
        } else {
            self.complete_replay()
        }
    }

    fn set_defaults(
        &mut self,
        k: usize,
        fam: Fam,
        accept: bool,
        import: bool,
    ) -> Result<(), String> {
        self.tick();
        let table = if import {
            &mut self.model.import[k]
        } else {
            &mut self.model.export[k]
        };
        table[fam.i()] = accept;
        let action = |a: bool| {
            if a {
                DefaultAction::Accept.into()
            } else {
                DefaultAction::Reject.into()
            }
        };
        let both = PerFamily {
            ipv4: action(table[0]),
            ipv6: action(table[1]),
        };
        if import {
            self.state.set_import_defaults(peer_ip(k), both);
        } else {
            self.state.set_export_defaults(peer_ip(k), both);
        }
        self.flush()
    }

    /// The end of the first hold, if any, as the event loop waits for it.
    fn next_release(&self) -> Option<Duration> {
        let release = self
            .state
            .next_mrai_release()?
            .saturating_duration_since(self.started);
        Some(match self.setup.fault {
            Fault::LoopWakesLate => release + Duration::from_secs(1),
            _ => release,
        })
    }

    /// As the event loop does when a hold's interval has ended
    /// (`on_mrai_release`).
    fn release(&mut self) -> Result<(), String> {
        self.tick();
        self.released_at.push(self.model.tick);
        self.state.flush_pending();
        self.state.flush_mrai_pending();
        self.flush()
    }

    /// The event loop's heartbeat.
    fn pump(&mut self) -> Result<(), String> {
        self.tick();
        self.state.pump_all();
        self.model.retarget(self.selected());
        self.observe()
    }

    /// If all that keeps every peer that reads from what it is owed is its
    /// `send_rate_limit`: when the first of them may be sent more, or a hold
    /// ends if that is sooner.
    fn next_allowed(&mut self) -> Option<Duration> {
        let now = hold_now();
        let mut first = None;
        for k in 0..PEERS {
            let stalled = self.peers[k].stalled;
            let queue = self.state.outbound.get_mut(&peer_ip(k));
            let Some(queue) = queue.filter(|q| !stalled && q.has_work()) else {
                continue;
            };
            let wait = queue.limit.as_mut()?.next(now).duration_since(now);
            if wait.is_zero() {
                return None;
            }
            first = Some(first.map_or(wait, |f: Duration| f.min(wait)));
        }
        let now = self.now();
        let hold = (0..PEERS)
            .flat_map(|j| self.interval_ends(j))
            .chain(self.next_release())
            .filter(|&at| at > now)
            .min();
        first.map(|wait| hold.map_or(now + wait, |at| at.min(now + wait)))
    }

    /// Whether a peer that reads is still owed something.
    fn owes_a_reader(&self) -> bool {
        (0..PEERS).any(|k| {
            !self.peers[k].stalled
                && self
                    .state
                    .outbound
                    .get(&peer_ip(k))
                    .is_some_and(PeerQueue::has_work)
        })
    }

    /// The event loop runs whatever is ready, until nothing is.
    fn run_the_loop(&mut self) -> Result<(), String> {
        for turn in 0..MAX_TURNS {
            self.stats.settle_rounds = self.stats.settle_rounds.max(turn + 1);
            let updates = self.stats.updates;
            let selecting = self.state.selection_owed();
            if selecting {
                self.apply(&Event::Step)?;
            }
            let due = self.next_release().is_some_and(|at| at <= self.now());
            if due {
                self.release()?;
            }
            self.pump()?;
            if !selecting && !due && self.stats.updates == updates && !self.owes_a_reader() {
                return Ok(());
            }
            if !selecting
                && !due
                && self.stats.updates == updates
                && let Some(at) = self.next_allowed()
            {
                self.stats.limit_waits += 1;
                self.advance(at);
            }
        }
        Err(format!(
            "{}: the daemon did not settle in {MAX_TURNS} turns",
            self.at
        ))
    }

    /// `by` passes. The event loop sleeps until a hold's interval ends, or
    /// `starved`, gets no turn at all. The model stops the clock at the end of
    /// every interval it knows of too, whether the daemon would wake or not.
    fn elapse(&mut self, by: Duration, starved: bool) -> Result<(), String> {
        let end = self.now() + by;
        if starved {
            self.advance(end);
            return self.observe();
        }
        loop {
            self.run_the_loop()?;
            self.settled()?;
            let now = self.now();
            if now >= end {
                return Ok(());
            }
            let next = (0..PEERS)
                .flat_map(|j| self.interval_ends(j))
                .chain(self.next_release())
                .filter(|&at| at > now)
                .min()
                .map_or(end, |at| at.min(end));
            self.advance(next);
        }
    }

    /// When each interval that began with an announcement to `j` ends.
    fn interval_ends(&self, j: usize) -> Vec<Duration> {
        let Some(interval) = interval(&self.setup, j) else {
            return vec![];
        };
        self.peers[j]
            .last_sent_at
            .iter()
            .flat_map(BTreeMap::values)
            .map(|&sent| self.model.time(sent) + interval)
            .collect()
    }

    /// Whether the interval that began with the last announcement of `p` to
    /// `j`, until tick `by`, had not ended at tick `at`.
    fn within_interval(&self, j: usize, fam: Fam, p: usize, by: u64, at: u64) -> bool {
        interval(&self.setup, j).is_some_and(|interval| {
            self.peers[j].last_sent_at[fam.i()]
                .get(&p)
                .is_some_and(|&sent| {
                    sent <= by && self.model.time(at) < self.model.time(sent) + interval
                })
        })
    }

    /// Whether the peer's interval still held a change to `p` back at tick
    /// `at`: the interval of the last announcement had not ended, or had, and
    /// nothing has come by since to send the change, neither the event loop nor
    /// a newer change to `p`.
    fn held_back(&self, j: usize, fam: Fam, p: usize, at: u64) -> bool {
        let (Some(interval), Some(&sent)) = (
            interval(&self.setup, j),
            self.peers[j].last_sent_at[fam.i()].get(&p),
        ) else {
            return false;
        };
        let over = |tick: u64| self.model.time(tick) >= self.model.time(sent) + interval;
        let changes = self.model.history.get(&(j, fam, p));
        let changes = changes.into_iter().flatten().map(|&(tick, _)| tick);
        sent <= at
            && !self
                .released_at
                .iter()
                .copied()
                .chain(changes)
                .any(|tick| tick <= at && over(tick))
    }

    /// Invariant 12.
    fn settled(&self) -> Result<(), String> {
        let selected = self.selected();
        for j in 0..PEERS {
            if !self.model.up[j] || self.peers[j].stalled {
                continue;
            }
            for fam in FAMS {
                if self.model.deferred[fam.i()] || !selected[fam.i()] {
                    continue;
                }
                for p in 0..PREFIXES {
                    let held = self.peers[j].held[fam.i()].get(&p);
                    let want = self
                        .model
                        .targets
                        .get(&(j, fam, p))
                        .and_then(|t| t.0.as_ref());
                    let tick = self.model.tick;
                    let ok = match (held, want) {
                        (None, None) => true,
                        (None, Some(_)) => false,
                        // Left to End-of-RIB (RFC 4724 §4.2).
                        (Some(got), None) => got.stale && self.peers[j].eors[fam.i()] == 0,
                        (Some(got), Some(want)) => {
                            !got.stale
                                && (got.attrs == *want
                                    || self.within_interval(j, fam, p, tick, tick))
                        }
                    };
                    if !ok {
                        return Err(format!(
                            "{}: at {:?}, with nothing left to do, P{j} holds {fam:?} {p} \
                             {held:?}\n  the model says {want:?}, last announced at {:?}, \
                             interval {:?}",
                            self.at,
                            self.now(),
                            self.peers[j].last_sent_at[fam.i()]
                                .get(&p)
                                .map(|&sent| self.model.time(sent)),
                            interval(&self.setup, j),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn apply(&mut self, e: &Event) -> Result<(), String> {
        let setup = self.setup;
        match *e {
            Event::Announce { peer, fam, p, ann } => {
                self.model.table[peer][fam.i()].insert(p, ann);
                if self.model.up[peer] {
                    self.model.adj_in[peer][fam.i()].insert(p, InRoute { ann, stale: false });
                    self.route_update(peer, announce_msg(&setup, peer, &[fam], p, ann))?;
                }
            }
            Event::AnnounceBoth { peer, p, ann } => {
                for fam in FAMS {
                    self.model.table[peer][fam.i()].insert(p, ann);
                }
                if self.model.up[peer] {
                    for fam in FAMS {
                        self.model.adj_in[peer][fam.i()].insert(p, InRoute { ann, stale: false });
                    }
                    self.route_update(peer, announce_msg(&setup, peer, &FAMS, p, ann))?;
                }
            }
            Event::Withdraw { peer, fam, p } => {
                self.model.table[peer][fam.i()].remove(&p);
                if self.model.up[peer] {
                    self.model.adj_in[peer][fam.i()].remove(&p);
                    self.route_update(peer, withdraw_msg(fam, p))?;
                }
            }
            Event::Originate { fam, p, tag } => self.originate(fam, p, tag)?,
            Event::WithdrawOriginated { fam, p } => self.withdraw_originated(fam, p)?,
            Event::OriginateUrgent { fam, p, tag } => self.originate_urgent(fam, p, tag)?,
            Event::WithdrawUrgent { fam, p } => self.withdraw_urgent(fam, p)?,
            Event::SetImport { peer, fam, accept } => self.set_defaults(peer, fam, accept, true)?,
            Event::SetExport { peer, fam, accept } => {
                self.set_defaults(peer, fam, accept, false)?;
            }
            Event::Down { peer, unclean } => self.down(peer, unclean)?,
            Event::Up { peer } => self.up(peer)?,
            Event::PeerEndOfRib { peer, fam } => {
                if self.model.up[peer] && graceful(peer) {
                    self.model.eor_from[peer][fam.i()] = true;
                    self.model.adj_in[peer][fam.i()].retain(|_, r| !r.stale);
                    self.route_update(peer, end_of_rib(fam))?;
                }
            }
            Event::RestartTimeExpired { peer } => {
                if self.model.retained[peer] && !self.model.up[peer] {
                    if self.state.gr.deadlines.remove(&peer_ip(peer)).is_none() {
                        return Err(format!(
                            "{}: P{peer}'s routes are retained, the daemon has no Restart Time running",
                            self.at
                        ));
                    }
                    self.tick();
                    self.model.retained[peer] = false;
                    for adj in &mut self.model.adj_in[peer] {
                        adj.clear();
                    }
                    self.state.on_gr_deadline_expired(peer_ip(peer));
                    self.flush()?;
                }
            }
            Event::Stall { peer, stalled } => {
                self.peers[peer].stalled = stalled;
                self.peers[peer].behind |= stalled;
                self.observe()?;
            }
            Event::Elapse { secs, starved } => {
                self.elapse(Duration::from_secs(u64::from(secs)), starved)?;
            }
            Event::Pump => self.pump()?,
            Event::Step => {
                if self.state.selection_owed() {
                    self.tick();
                    self.state.step_selection();
                    self.flush()?;
                }
            }
            Event::DeferralTimer => {
                if self.model.deferred.iter().any(|&d| d) {
                    self.tick();
                    for fam in FAMS {
                        if self.model.deferred[fam.i()] {
                            self.model.deferred[fam.i()] = false;
                            self.model.released_at[fam.i()] = self.model.tick;
                        }
                    }
                    self.state.force_release_selection_deferral();
                    self.flush()?;
                }
            }
            Event::RoaAdded { fam, p, asn } => {
                if setup.rov {
                    self.tick();
                    let asn = ROA_ASNS[asn];
                    self.model.roas.insert((fam, p, asn));
                    match fam {
                        Fam::V4 => {
                            let len = prefix_v4(p).prefix_len();
                            self.rtr.insert_roa_v4(addr_v4(p), len, len, asn);
                        }
                        Fam::V6 => {
                            let len = prefix_v6(p).prefix_len();
                            self.rtr.insert_roa_v6(addr_v6(p), len, len, asn);
                        }
                    }
                    // As `rpki_feed`'s re-validation, egress only.
                    self.state.reevaluate_all_exports();
                    self.flush()?;
                }
            }
            Event::DaemonRestart { timeout, replayed } => self.restart_daemon(timeout, replayed)?,
            Event::CompleteReplay => self.complete_replay()?,
        }
        Ok(())
    }

    /// Every peer reads what its queue holds. Checks invariants 4 to 7.
    fn observe(&mut self) -> Result<(), String> {
        for fam in FAMS {
            if self.model.deferred[fam.i()] && self.fib.calls(fam) != 0 {
                return Err(format!(
                    "{}: {fam:?} FIB programmed while selection is deferred",
                    self.at
                ));
            }
            // Invariant 8. Deferral begins only at a restart, with an empty
            // Loc-RIB, so a learned route in it means one was selected.
            if self.model.deferred[fam.i()]
                && let Some(p) = (0..PREFIXES).find(|&p| self.learned_best(fam, p))
            {
                return Err(format!(
                    "{}: a learned {fam:?} route for {p} was selected while selection is \
                     deferred (RFC 4724 §4.1)",
                    self.at
                ));
            }
        }
        self.check_fib()?;
        for j in 0..PEERS {
            let peer = &mut self.peers[j];
            let unread = peer.rx.as_ref().map_or(0, mpsc::Receiver::len);
            peer.sent_at.resize(unread, self.model.tick);
            if peer.stalled {
                continue;
            }
            while let Some(rx) = self.peers[j].rx.as_mut() {
                let Ok(msg) = rx.try_recv() else {
                    self.peers[j].behind = false;
                    break;
                };
                self.stats.updates += 1;
                let before =
                    FAMS.map(|fam| self.peers[j].covered_since(fam, self.restarted_at(fam)));
                let blocked = FAMS.map(|fam| self.peers[j].blocks(fam));
                let made = FAMS.map(|fam| {
                    self.peers[j].held[fam.i()]
                        .iter()
                        .map(|(&p, got)| (p, got.made))
                        .collect()
                });
                let eors = self.peers[j].eors;
                let sent_at = self.peers[j].sent_at.pop_front().expect("counted above");
                self.transcript.push((j, sent_at, msg.clone()));
                self.receive(j, &msg, sent_at)?;
                self.still_covered(j, &before, &msg, sent_at)?;
                self.still_blocked(j, &blocked, &made, eors, &msg, sent_at)?;
            }
        }
        Ok(())
    }

    /// Invariant 9, after `msg`, sent at `sent_at`: `before` is what `j` covered, and since when.
    fn still_covered(
        &self,
        j: usize,
        before: &[BTreeMap<usize, u64>; 2],
        msg: &UpdateMessage,
        sent_at: u64,
    ) -> Result<(), String> {
        for fam in FAMS {
            for (&cell, &since) in &before[fam.i()] {
                if self.peers[j].covers(fam, cell) {
                    continue;
                }
                let uncovered = self
                    .model
                    .uncovered_at
                    .get(&(j, fam, cell))
                    .is_some_and(|at| at.range(since..).next().is_some_and(|&at| at <= sent_at));
                if !uncovered {
                    return Err(format!(
                        "{}: P{j} {fam:?} cell {cell} was left uncovered, though its table \
                         covered it from tick {since} to {sent_at}, by {msg:?}",
                        self.at
                    ));
                }
            }
        }
        Ok(())
    }

    /// Invariant 11, after `msg`, sent at `sent_at`: `before` is the routes of
    /// `j`'s that blocked, `made` when each it held was made, and `eors` the
    /// End-of-RIBs it had been sent.
    fn still_blocked(
        &self,
        j: usize,
        before: &[BTreeSet<usize>; 2],
        made: &[BTreeMap<usize, Option<u64>>; 2],
        eors: [usize; 2],
        msg: &UpdateMessage,
        sent_at: u64,
    ) -> Result<(), String> {
        let m = &self.model;
        for fam in FAMS {
            let peer = &self.peers[j];
            let now = peer.blocks(fam);
            let swept = peer.eors[fam.i()] != eors[fam.i()];
            for cell in 0..CELLS {
                if now.iter().any(|&p| has_cell(p, cell)) {
                    continue;
                }
                // The routes that blocked it and are gone; not one whose own
                // announcement replaced it.
                for &q in before[fam.i()]
                    .iter()
                    .filter(|&&q| has_cell(q, cell) && !peer.held[fam.i()].contains_key(&q))
                {
                    // Since when what replaces it had to be there first.
                    let left = if swept {
                        m.eor_due(j, fam)
                    } else if let Some(left) = m.left(j, fam, q, sent_at) {
                        left
                    } else {
                        continue;
                    };
                    let from = made[fam.i()][&q].unwrap_or_else(|| self.restarted_at(fam));
                    if left < from {
                        continue;
                    }
                    let replacement = (0..PREFIXES).find(|&p| {
                        has_cell(p, cell)
                            && m.blocked_throughout(j, fam, p, left, sent_at)
                            // The one exception: the peer holds a version that
                            // does not block, and its interval holds back the
                            // one that does.
                            && !(peer.held[fam.i()].contains_key(&p)
                                && self.held_back(j, fam, p, left))
                    });
                    if let Some(p) = replacement {
                        return Err(format!(
                            "{}: P{j} {fam:?} cell {cell} was unblocked by the loss of {q} \
                             at tick {sent_at}, though {p} has blocked it in the table since tick \
                             {left} or before: {msg:?}",
                            self.at
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// When the table a route from before the daemon's restart is judged by
    /// began.
    fn restarted_at(&self, fam: Fam) -> u64 {
        self.model
            .replay_completed_at
            .max(self.model.unselected_at[fam.i()])
    }

    /// Whether the Loc-RIB's best route for `p` was learned from a peer.
    fn learned_best(&self, fam: Fam, p: usize) -> bool {
        match fam {
            Fam::V4 => self
                .state
                .rib
                .loc_rib
                .best(&prefix_v4(p))
                .is_some_and(|r| r.peer_type() != PeerType::Local),
            Fam::V6 => self
                .state
                .rib
                .loc_rib_v6
                .best(&prefix_v6(p))
                .is_some_and(|r| r.peer_type() != PeerType::Local),
        }
    }

    fn receive(&mut self, j: usize, msg: &UpdateMessage, sent_at: u64) -> Result<(), String> {
        let at = self.at;
        if std::env::var_os("IRONBGP_SYSTEM_MODEL_TRACE").is_some() {
            eprintln!("{at} tick {}: P{j} <- {msg:?}", self.model.tick);
        }
        let is_eor_v6 = msg.withdrawn.is_empty()
            && msg.announced.is_empty()
            && matches!(msg.attributes.as_slice(),
                [PathAttribute::MpUnreachNlri(u)] if u.afi_safi == AfiSafi::IPV6_UNICAST && u.prefixes.is_empty());
        if msg.withdrawn.is_empty() && msg.announced.is_empty() && msg.attributes.is_empty() {
            return self.end_of_rib(j, Fam::V4);
        }
        if is_eor_v6 {
            return self.end_of_rib(j, Fam::V6);
        }
        let mut wire: Vec<PathAttribute> = Vec::new();
        let mut path = None;
        let mut otc = None;
        let mut partial = PartialBits::NONE;
        let mut lp = None;
        let mut communities = vec![];
        let mut withdrawn: Vec<(Fam, usize)> = msg
            .withdrawn
            .iter()
            .map(|n| (Fam::V4, index_v4(n)))
            .collect();
        let mut announced: Vec<(Fam, usize)> = msg
            .announced
            .iter()
            .map(|n| (Fam::V4, index_v4(n)))
            .collect();
        for a in &msg.attributes {
            match a {
                PathAttribute::MpReachNlri(r) => {
                    wire.push(PathAttribute::MpReachNlri(MpReachNlri {
                        prefixes: vec![],
                        ..r.clone()
                    }));
                    for x in &r.prefixes {
                        if let Prefix::V6(n) = x {
                            announced.push((Fam::V6, index_v6(n)));
                        }
                    }
                }
                PathAttribute::MpUnreachNlri(u) => {
                    for x in &u.prefixes {
                        if let Prefix::V6(n) = x {
                            withdrawn.push((Fam::V6, index_v6(n)));
                        }
                    }
                }
                other => {
                    match other {
                        PathAttribute::AsPath(p) => path = Some(from_as_path(p)),
                        PathAttribute::OnlyToCustomer(a) => otc = Some(a.as_u32()),
                        PathAttribute::PartialBits(bits) => partial = *bits,
                        PathAttribute::LocalPref(v) => lp = Some(*v),
                        PathAttribute::Communities(c) => {
                            communities = c.iter().map(|c| c.as_u32()).collect();
                            communities.sort_unstable();
                        }
                        _ => {}
                    }
                    wire.push(other.clone());
                }
            }
        }
        for (fam, p) in withdrawn {
            if p == usize::MAX {
                return Err(format!(
                    "{at}: P{j} sent a withdrawal of a prefix nobody announced"
                ));
            }
            self.stats.withdrawals += 1;
            // What was owed before the withdrawal was decided is no longer
            // pending; what is owed now may be. (Behind a peer that did not
            // read, the withdrawal may be older than that.)
            if !self.peers[j].behind {
                let now = self
                    .model
                    .targets
                    .get(&(j, fam, p))
                    .and_then(|t| t.0.clone());
                self.model
                    .owed_before
                    .insert((j, fam, p), now.into_iter().collect());
            }
            // A withdrawal clears the stamp (ADR-091's recorded deviation).
            self.peers[j].last_sent_at[fam.i()].remove(&p);
            if self.peers[j].held[fam.i()].remove(&p).is_none() {
                self.stats.needless_withdrawals += 1;
            }
        }
        if announced.is_empty() {
            return Ok(());
        }
        let Some(path) = path else {
            return Err(format!("{at}: P{j} sent routes without AS_PATH: {msg:?}"));
        };
        let lp = match kind(&self.setup, j) {
            Kind::Member => None,
            _ => lp,
        };
        let attrs = Attrs {
            path,
            otc,
            partial,
            lp,
            communities,
        };
        for (fam, p) in announced {
            if p == usize::MAX {
                return Err(format!(
                    "{at}: P{j} was sent a prefix nobody announced: {msg:?}"
                ));
            }
            self.stats.announcements += 1;
            if let Some(why) = self.forbidden(j, fam, p, &attrs) {
                return Err(format!(
                    "{at}: P{j} was sent {fam:?} {p} {attrs:?}, which {why}"
                ));
            }
            let held = &mut self.peers[j].held[fam.i()];
            if let Some(g) = held.get(&p)
                && !g.stale
                && g.wire == wire
            {
                return Err(format!(
                    "{at}: P{j} was sent {fam:?} {p} again, unchanged: {attrs:?}"
                ));
            }
            // What was owed up to this route is no longer pending. (Behind a
            // peer that did not read, the same route may be on its way twice.)
            let behind = self.peers[j].behind;
            if let Some(v) = self.model.owed_before.get_mut(&(j, fam, p))
                && let Some(pos) = if behind {
                    v.iter().position(|a| *a == attrs)
                } else {
                    v.iter().rposition(|a| *a == attrs)
                }
            {
                v.drain(..=pos);
            }
            // Invariant 10, RFC 4271 §9.2.1.1: "Two UPDATE messages sent by
            // a BGP speaker to a peer that advertise feasible routes and/or
            // withdrawal of unfeasible routes to some common set of
            // destinations MUST be separated by at least
            // MinRouteAdvertisementIntervalTimer", on every path that sends
            // (#180). The interval runs from the send of the first (the
            // Codex review of #180), whenever it was decided; a withdrawal
            // clears the stamp when it is decided (ADR-091's recorded
            // deviation), so not one after the target went to none, though the
            // withdrawal itself was never sent. It may have gone to none while
            // the first still waited to be sent: so since the first was made.
            let first_made = self.peers[j].held[fam.i()].get(&p).and_then(|g| g.made);
            if self.within_interval(j, fam, p, sent_at, sent_at)
                && let after = self.peers[j].last_sent_at[fam.i()][&p]
                && self
                    .model
                    .left(j, fam, p, sent_at)
                    .is_none_or(|n| n < first_made.unwrap_or(after))
            {
                return Err(format!(
                    "{at}: P{j} was sent {fam:?} {p} {attrs:?} inside its MRAI interval, at \
                     {:?}: the last announcement was sent at {:?}, and the interval is {:?} \
                     (RFC 4271 §9.2.1.1)",
                    self.model.time(sent_at),
                    self.model.time(after),
                    interval(&self.setup, j),
                ));
            }
            self.peers[j].last_sent_at[fam.i()].insert(p, sent_at);
            let Some(made) = self.model.made(j, fam, p, &attrs, sent_at) else {
                return Err(format!(
                    "{at}: P{j} was sent {fam:?} {p} {attrs:?}, which was never to be sent to it"
                ));
            };
            let held = &mut self.peers[j].held[fam.i()];
            held.insert(
                p,
                Got {
                    attrs: attrs.clone(),
                    wire: wire.clone(),
                    stale: false,
                    made: Some(made),
                },
            );
        }
        Ok(())
    }

    /// Invariant 4: why the model forbids `attrs` for `p` toward `j`, if it
    /// does. Judged from the rules alone, not from selection.
    fn forbidden(&self, j: usize, fam: Fam, p: usize, attrs: &Attrs) -> Option<&'static str> {
        let m = &self.model;
        if m.deferred[fam.i()] {
            return Some("selection deferral forbids (RFC 4724 §4.1)");
        }
        // ADR-022: "Re-evaluation and refresh passes start once the
        // Adj-RIB-Out is what the peer holds": an UPDATE decided under the
        // old export policy or VRPs, and pending, goes out first, and the
        // pass then withdraws it. Such a route was owed to the peer after it
        // last received the prefix; nothing else is let through.
        let decided = m
            .owed_before
            .get(&(j, fam, p))
            .is_some_and(|v| v.contains(attrs));
        if !m.export[j][fam.i()] && !decided {
            return Some("export policy rejects");
        }
        // Toward a Peer the OTC is the one egress 1 adds, ours: any other
        // was there already, and egress 2 forbids it.
        match our_role(j) {
            Some(Role::Customer) if attrs.otc.is_some() => {
                return Some("carries an OTC toward a Provider (RFC 9234 §5 egress 2)");
            }
            Some(Role::Peer) if attrs.otc.is_some_and(|o| o != PUBLIC_AS) => {
                return Some("carried an OTC already, toward a Peer (RFC 9234 §5 egress 2)");
            }
            Some(Role::Provider | Role::Peer) if attrs.otc.is_none() => {
                return Some("lacks the OTC toward a Customer or Peer (RFC 9234 §5 egress 1)");
            }
            _ => {}
        }
        if self.setup.confed
            && kind(&self.setup, j) == Kind::External
            && attrs
                .otc
                .is_some_and(|o| o == MEMBER_AS || o == OTHER_MEMBER_AS)
        {
            return Some("carries a Member-AS OTC out of the confederation (RFC 9234 §5)");
        }
        if self.setup.rov
            && !decided
            && validity(&m.roas, fam, p, origin_of(&attrs.path)) == Some(false)
        {
            return Some("is Invalid for its effective origin (RFC 8893 §3)");
        }
        let asns: Vec<u32> = attrs
            .path
            .iter()
            .flat_map(|s| match s {
                Seg::Seq(v) | Seg::Set(v) | Seg::ConfedSeq(v) | Seg::ConfedSet(v) => v.clone(),
            })
            .collect();
        if asns.contains(&first_as(&self.setup, j)) {
            return Some("came from that peer (ADR-066, source peer)");
        }
        let ours = usize::from(kind(&self.setup, j) == Kind::External);
        if asns.iter().filter(|&&a| a == PUBLIC_AS).count() > ours {
            return Some("has an AS loop (RFC 4271 §9.1.2)");
        }
        None
    }

    /// Invariant 6.
    fn end_of_rib(&mut self, j: usize, fam: Fam) -> Result<(), String> {
        let at = self.at;
        self.stats.eors += 1;
        if self.model.deferred[fam.i()] {
            return Err(format!(
                "{at}: P{j} was sent the {fam:?} End-of-RIB while selection is deferred"
            ));
        }
        if self.model.replay_pending {
            return Err(format!(
                "{at}: P{j} was sent the {fam:?} End-of-RIB before CompleteReplay"
            ));
        }
        let peer = &mut self.peers[j];
        peer.eors[fam.i()] += 1;
        if peer.eors[fam.i()] > 1 {
            return Err(format!(
                "{at}: P{j} was sent a second {fam:?} End-of-RIB in one session"
            ));
        }
        // The GR peer drops what is still stale (RFC 4724 §4.2).
        peer.held[fam.i()].retain(|_, g| !g.stale);
        let due = self.model.eor_due(j, fam);
        for p in 0..PREFIXES {
            // A route held back by `advertisement_interval` "needs no barrier"
            // (ADR-062 §3): the peer holds an older version of it, announced
            // on this session, which the sweep leaves.
            if let Some((Some(want), changed)) = self.model.targets.get(&(j, fam, p))
                && *changed < due
                && !self.peers[j].held[fam.i()].contains_key(&p)
            {
                return Err(format!(
                    "{at}: P{j} was sent the {fam:?} End-of-RIB without {p} ({want:?}), owed since \
                     tick {changed}, before the End-of-RIB was due at tick {due}"
                ));
            }
        }
        Ok(())
    }

    /// Brings everything up, lets the replay and every End-of-RIB come, and
    /// runs the daemon until it has nothing left to do.
    fn quiesce(&mut self) -> Result<(), String> {
        self.at = At::Quiesce;
        for peer in &mut self.peers {
            peer.stalled = false;
        }
        self.complete_replay()?;
        for k in 0..PEERS {
            self.up(k)?;
        }
        for k in 0..PEERS {
            for fam in FAMS {
                if graceful(k) && !self.model.eor_from[k][fam.i()] {
                    self.apply(&Event::PeerEndOfRib { peer: k, fam })?;
                }
            }
        }
        self.apply(&Event::DeferralTimer)?;
        // Every interval ends in the first of these; what that releases goes at
        // once, and nothing changes any more.
        for _ in 0..2 {
            self.elapse(Duration::from_secs(u64::from(LONGEST_INTERVAL)), false)?;
        }
        if self.state.has_outbound_work() || self.state.has_mrai_pending() {
            return Err("the daemon still owes something once every interval has ended".into());
        }
        Ok(())
    }

    /// Invariants 1 to 3.
    fn check_final(&self) -> Result<(), String> {
        for j in 0..PEERS {
            for fam in FAMS {
                let held = &self.peers[j].held[fam.i()];
                if let Some((p, _)) = held.iter().find(|(_, g)| g.stale) {
                    return Err(format!("end: P{j} still holds {fam:?} {p} stale"));
                }
                let got: BTreeMap<usize, Attrs> =
                    held.iter().map(|(&p, g)| (p, g.attrs.clone())).collect();
                let want: BTreeMap<usize, Attrs> = (0..PREFIXES)
                    .filter_map(|p| Some((p, self.model.target(j, fam, p)?)))
                    .collect();
                if got != want {
                    return Err(format!(
                        "end: P{j} {fam:?} holds {got:?}\n  the model says {want:?}"
                    ));
                }
                if self.peers[j].eors[fam.i()] != 1 {
                    return Err(format!(
                        "end: P{j} was sent {} {fam:?} End-of-RIBs in its session",
                        self.peers[j].eors[fam.i()]
                    ));
                }
            }
        }
        self.check_fib()
    }

    /// Invariant 2, at any moment: programming follows selection in the same
    /// hold.
    fn check_fib(&self) -> Result<(), String> {
        if self.setup.fault == Fault::TagUnseenFibUnchecked {
            return Ok(());
        }
        let selected = self.selected();
        for fam in FAMS {
            if self.model.deferred[fam.i()] || !selected[fam.i()] {
                continue;
            }
            let table = self.fib.table(fam);
            for p in 0..PREFIXES {
                let want = if self.model.null_routed(fam, p) {
                    Some(Slot::Null)
                } else {
                    self.model
                        .best(fam, p)
                        .filter(|b| b.source != Source::Local)
                        .map(|b| Slot::Route(b.path))
                };
                if table.get(&p) != want.as_ref() {
                    return Err(format!(
                        "{}: the {fam:?} FIB holds {:?} for {p}\n  the model says {want:?}",
                        self.at,
                        table.get(&p),
                    ));
                }
            }
        }
        Ok(())
    }
}

/// What the kernel has for a prefix of ours.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Slot {
    /// Forwarding by the route with this path.
    Route(Vec<Seg>),
    /// A null route (RFC 7999).
    Null,
}

/// The kernel as the daemon's calls leave it: one route for each prefix, in
/// the order of the calls. As with the real writer (`FibWriter::withdraw_v4`),
/// a withdrawal removes the prefix's route, unicast or null, whichever kind it
/// was meant for: not making a wrong one is the daemon's part.
#[derive(Default)]
struct Kernel(Mutex<[(usize, BTreeMap<usize, Slot>); 2]>);

impl Kernel {
    /// How many calls there were for `fam`.
    fn calls(&self, fam: Fam) -> usize {
        self.0.lock().unwrap()[fam.i()].0
    }

    fn table(&self, fam: Fam) -> BTreeMap<usize, Slot> {
        self.0.lock().unwrap()[fam.i()].1.clone()
    }

    fn call(&self, fam: Fam, change: impl FnOnce(&mut BTreeMap<usize, Slot>)) {
        let (calls, table) = &mut self.0.lock().unwrap()[fam.i()];
        *calls += 1;
        change(table);
    }

    fn unicast<A: ironbgp_types::IpAddress>(
        &self,
        fam: Fam,
        change: &BestPathChange<A>,
        index: impl Fn(&Nlri<A>) -> usize,
    ) {
        self.call(fam, |table| match change {
            BestPathChange::Announced(n, r) => {
                table.insert(index(n), Slot::Route(from_as_path(&r.as_path)));
            }
            BestPathChange::Withdrawn(n) => {
                table.remove(&index(n));
            }
            BestPathChange::Unchanged => {}
        });
    }

    fn null(&self, fam: Fam, p: usize, install: bool) {
        self.call(fam, |table| {
            if install {
                table.insert(p, Slot::Null);
            } else {
                table.remove(&p);
            }
        });
    }
}

impl crate::fib::ApplyFibChange for Kernel {
    fn apply_v4(&self, change: BestPathChange<Ipv4Addr>) {
        self.unicast(Fam::V4, &change, index_v4);
    }
    fn apply_v6(&self, change: BestPathChange<Ipv6Addr>) {
        self.unicast(Fam::V6, &change, index_v6);
    }
    fn apply_blackhole_v4(&self, nlri: Nlri<Ipv4Addr>) {
        self.null(Fam::V4, index_v4(&nlri), true);
    }
    fn withdraw_blackhole_v4(&self, nlri: Nlri<Ipv4Addr>) {
        self.null(Fam::V4, index_v4(&nlri), false);
    }
    fn apply_blackhole_v6(&self, nlri: Nlri<Ipv6Addr>) {
        self.null(Fam::V6, index_v6(&nlri), true);
    }
    fn withdraw_blackhole_v6(&self, nlri: Nlri<Ipv6Addr>) {
        self.null(Fam::V6, index_v6(&nlri), false);
    }
}

fn paused_clock() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
}

/// Runs `events` from a fresh daemon and checks every invariant.
fn run_case(setup: Setup, events: &[Event]) -> Result<Stats, String> {
    transcribe(setup, events).1
}

/// [`run_case`], with everything the peers were sent until it ended.
fn transcribe(setup: Setup, events: &[Event]) -> (Transcript, Result<Stats, String>) {
    let clock = paused_clock();
    let _clock = clock.enter();
    let _frozen = hold_trace::freeze();
    let mut driver = Driver::new(setup, &clock);
    let result = driver.run(events);
    (driver.transcript, result.map(|()| driver.stats))
}

// ── Generation ───────────────────────────────────────────────────────────────

fn fam() -> impl Strategy<Value = Fam> {
    prop_oneof![Just(Fam::V4), Just(Fam::V6)]
}

fn ann() -> impl Strategy<Value = Ann> {
    (
        0..3usize,
        prop_oneof![
            4 => Just(Otc::None),
            1 => Just(Otc::Sender),
            1 => Just(Otc::Member),
            1 => Just(Otc::Far),
        ],
        any::<bool>(),
        prop::bool::weighted(0.1),
        prop::bool::weighted(0.2),
    )
        .prop_map(|(v, otc, lp, looped, tag)| Ann {
            v,
            otc,
            lp,
            looped,
            tag,
        })
}

/// Seconds that end an interval, stop just short of its end, or run past it.
fn elapse() -> impl Strategy<Value = Event> {
    (
        prop::sample::select(vec![1u16, 4, 5, 6, 24, 25, 29, 30, 31]),
        prop::bool::weighted(0.2),
    )
        .prop_map(|(secs, starved)| Event::Elapse { secs, starved })
}

/// Each peer's `advertisement_interval`.
fn intervals() -> impl Strategy<Value = [Option<u16>; PEERS]> {
    prop::array::uniform5(prop_oneof![
        2 => Just(None),
        1 => Just(Some(0u16)),
        1 => Just(Some(5)),
        2 => Just(Some(LONGEST_INTERVAL)),
    ])
}

/// `strategy`'s cases, some peers with a `send_rate_limit`. Apart from the other
/// strategies, so that the cases the negative controls count stay what they are.
fn limited(
    strategy: impl Strategy<Value = (Setup, Vec<Event>)>,
) -> impl Strategy<Value = (Setup, Vec<Event>)> {
    let limit = prop_oneof![
        1 => Just(None),
        3 => Just(Some(2u32)),
        1 => Just(Some(50)),
        1 => Just(Some(100)),
    ];
    (strategy, prop::array::uniform5(limit))
        .prop_map(|((setup, events), limits)| (Setup { limits, ..setup }, events))
}

/// Each peer's BLACKHOLE agreement.
fn scopes() -> impl Strategy<Value = [Option<usize>; PEERS]> {
    prop::array::uniform5(prop_oneof![
        2 => Just(None),
        1 => Just(Some(0)),
        1 => Just(Some(1)),
        1 => Just(Some(2)),
    ])
}

fn event() -> impl Strategy<Value = Event> {
    let peer = 0..PEERS;
    let p = 0..PREFIXES;
    prop_oneof![
        8 => (peer.clone(), fam(), p.clone(), ann())
            .prop_map(|(peer, fam, p, ann)| Event::Announce { peer, fam, p, ann }),
        1 => (peer.clone(), p.clone(), ann()).prop_map(|(peer, p, ann)| Event::AnnounceBoth { peer, p, ann }),
        3 => (peer.clone(), fam(), p.clone()).prop_map(|(peer, fam, p)| Event::Withdraw { peer, fam, p }),
        3 => (fam(), p.clone(), any::<bool>())
            .prop_map(|(fam, p, tag)| Event::Originate { fam, p, tag }),
        2 => (fam(), p.clone()).prop_map(|(fam, p)| Event::WithdrawOriginated { fam, p }),
        2 => (fam(), p.clone(), any::<bool>())
            .prop_map(|(fam, p, tag)| Event::OriginateUrgent { fam, p, tag }),
        1 => (fam(), p.clone()).prop_map(|(fam, p)| Event::WithdrawUrgent { fam, p }),
        1 => (peer.clone(), fam(), any::<bool>())
            .prop_map(|(peer, fam, accept)| Event::SetImport { peer, fam, accept }),
        2 => (peer.clone(), fam(), any::<bool>())
            .prop_map(|(peer, fam, accept)| Event::SetExport { peer, fam, accept }),
        2 => (peer.clone(), any::<bool>()).prop_map(|(peer, unclean)| Event::Down { peer, unclean }),
        3 => peer.clone().prop_map(|peer| Event::Up { peer }),
        2 => (peer.clone(), fam()).prop_map(|(peer, fam)| Event::PeerEndOfRib { peer, fam }),
        1 => peer.clone().prop_map(|peer| Event::RestartTimeExpired { peer }),
        3 => (peer, any::<bool>()).prop_map(|(peer, stalled)| Event::Stall { peer, stalled }),
        3 => elapse(),
        3 => Just(Event::Pump),
        2 => Just(Event::Step),
        1 => Just(Event::DeferralTimer),
        1 => (fam(), p, 0..ROA_ASNS.len()).prop_map(|(fam, p, asn)| Event::RoaAdded { fam, p, asn }),
        1 => (any::<bool>(), any::<u16>())
            .prop_map(|(timeout, replayed)| Event::DaemonRestart { timeout, replayed }),
        1 => Just(Event::CompleteReplay),
    ]
}

impl Mix {
    /// `e` with its family forced to the one this mix allows.
    fn apply(self, e: Event) -> Event {
        let only = match self {
            Mix::Both => return e,
            Mix::OnlyV4 => Fam::V4,
            Mix::OnlyV6 => Fam::V6,
        };
        match e {
            Event::Announce { peer, p, ann, .. } | Event::AnnounceBoth { peer, p, ann } => {
                Event::Announce {
                    peer,
                    fam: only,
                    p,
                    ann,
                }
            }
            Event::Withdraw { peer, p, .. } => Event::Withdraw { peer, fam: only, p },
            Event::Originate { p, tag, .. } => Event::Originate { fam: only, p, tag },
            Event::WithdrawOriginated { p, .. } => Event::WithdrawOriginated { fam: only, p },
            Event::OriginateUrgent { p, tag, .. } => Event::OriginateUrgent { fam: only, p, tag },
            Event::WithdrawUrgent { p, .. } => Event::WithdrawUrgent { fam: only, p },
            Event::RoaAdded { p, asn, .. } => Event::RoaAdded { fam: only, p, asn },
            other => other,
        }
    }
}

fn setup() -> impl Strategy<Value = Setup> {
    (
        prop::bool::weighted(0.3),
        any::<bool>(),
        prop_oneof![Just(1usize), Just(2), Just(64)],
        prop_oneof![Just(1usize), Just(3), Just(4096)],
        1..5usize,
        prop_oneof![Just(Mix::Both), Just(Mix::OnlyV4), Just(Mix::OnlyV6)],
        intervals(),
        scopes(),
        any::<u64>(),
    )
        .prop_map(
            |(confed, rov, capacity, hold_prefixes, step, mix, intervals, scopes, hash_seed)| {
                Setup {
                    confed,
                    rov,
                    capacity,
                    hold_prefixes,
                    step,
                    mix,
                    intervals,
                    limits: [None; PEERS],
                    scopes,
                    hash_seed,
                    fault: Fault::None,
                }
            },
        )
}

fn case() -> impl Strategy<Value = (Setup, Vec<Event>)> {
    (setup(), proptest::collection::vec(event(), 0..40)).prop_map(|(setup, events)| {
        let events = events.into_iter().map(|e| setup.mix.apply(e)).collect();
        (setup, events)
    })
}

/// What invariant 9 is about, much more often than [`case`] makes it: one
/// family, in which the controller replaces overlapping routes by each other
/// while some peers do not read, with now and then a change of policy, a
/// session, or the daemon's restart.
fn replacing() -> impl Strategy<Value = (Setup, Vec<Event>)> {
    let peer = 0..PEERS;
    let p = 0..PREFIXES;
    let event = prop_oneof![
        12 => (p.clone(), any::<bool>())
            .prop_map(|(p, tag)| Event::Originate { fam: Fam::V4, p, tag }),
        10 => p.clone().prop_map(|p| Event::WithdrawOriginated { fam: Fam::V4, p }),
        5 => (p.clone(), any::<bool>())
            .prop_map(|(p, tag)| Event::OriginateUrgent { fam: Fam::V4, p, tag }),
        5 => p.clone().prop_map(|p| Event::WithdrawUrgent { fam: Fam::V4, p }),
        2 => (peer.clone(), p.clone()).prop_map(|(peer, p)| Event::Announce {
            peer,
            fam: Fam::V4,
            p,
            ann: plain(0),
        }),
        2 => (peer.clone(), p.clone())
            .prop_map(|(peer, p)| Event::Withdraw { peer, fam: Fam::V4, p }),
        4 => (peer.clone(), any::<bool>()).prop_map(|(peer, stalled)| Event::Stall { peer, stalled }),
        5 => Just(Event::Pump),
        4 => elapse(),
        1 => (peer.clone(), any::<bool>())
            .prop_map(|(peer, accept)| Event::SetExport { peer, fam: Fam::V4, accept }),
        1 => (p, 0..ROA_ASNS.len())
            .prop_map(|(p, asn)| Event::RoaAdded { fam: Fam::V4, p, asn }),
        1 => peer.clone().prop_map(|peer| Event::Down { peer, unclean: true }),
        2 => peer.prop_map(|peer| Event::Up { peer }),
        1 => any::<u16>()
            .prop_map(|replayed| Event::DaemonRestart { timeout: true, replayed }),
        1 => Just(Event::CompleteReplay),
        1 => Just(Event::DeferralTimer),
        1 => Just(Event::Step),
    ];
    let setup = (
        any::<bool>(),
        prop_oneof![3 => Just(1usize), 1 => Just(2)],
        prop_oneof![Just(1usize), Just(2), Just(4096)],
        prop_oneof![Just(Mix::OnlyV4), Just(Mix::OnlyV6)],
        intervals(),
        any::<u64>(),
    )
        .prop_map(
            |(rov, capacity, hold_prefixes, mix, intervals, hash_seed)| Setup {
                confed: false,
                rov,
                capacity,
                hold_prefixes,
                step: 1,
                mix,
                intervals,
                limits: [None; PEERS],
                scopes: [None; PEERS],
                hash_seed,
                fault: Fault::None,
            },
        );
    (setup, proptest::collection::vec(event, 10..60)).prop_map(|(setup, events)| {
        let events = events.into_iter().map(|e| setup.mix.apply(e)).collect();
        (setup, events)
    })
}

/// [`case`], with a hold of three prefixes and a daemon restart somewhere in the
/// sequence: what a table walk sends during the replay, in windows of a few
/// prefixes, much more often. The flush rule holds back only a walk's last
/// UPDATE with room for more, in a window of two or more UPDATEs that has sent
/// the oldest prefix already; a hold of one prefix makes every window one
/// UPDATE. Every case of `case` that exposed `HeldBackLost` had a hold of three
/// and a restart; it gives them in about 1 case in 200, and then only for a
/// session that the pump reaches with the hold's budget whole, which depends on
/// the order of a hash map (`pump_all`; the case's `hash_seed`). Here about 1 case in 11 exposes it.
fn holding_back() -> impl Strategy<Value = (Setup, Vec<Event>)> {
    let restart = (any::<bool>(), any::<u16>())
        .prop_map(|(timeout, replayed)| Event::DaemonRestart { timeout, replayed });
    (case(), any::<prop::sample::Index>(), restart).prop_map(
        |((setup, mut events), at, restart)| {
            events.insert(at.index(events.len() + 1), restart);
            let setup = Setup {
                hold_prefixes: 3,
                ..setup
            };
            (setup, events)
        },
    )
}

/// The number of cases: `IRONBGP_SYSTEM_MODEL_CASES`, or a default sized for
/// the PR budget.
fn cases() -> u32 {
    std::env::var("IRONBGP_SYSTEM_MODEL_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(96)
}

/// By default proptest shrinks for four times as many runs as there are cases,
/// so the same seed would end at another case under another
/// `IRONBGP_SYSTEM_MODEL_CASES`.
fn config(cases: u32) -> ProptestConfig {
    ProptestConfig {
        max_shrink_iters: 2000,
        ..ProptestConfig::with_cases(cases)
    }
}

proptest! {
    #![proptest_config(config(cases()))]

    /// The whole lifecycle against the model.
    #[test]
    fn the_daemon_matches_the_system_model((setup, events) in case()) {
        if let Err(e) = run_case(setup, &events) {
            prop_assert!(false, "{}\nsetup: {:?}", e, setup);
        }
    }

}

proptest! {
    #![proptest_config(config(4 * cases()))]

    /// The same model and invariants, with overlapping routes that replace
    /// each other behind a backlog (#607, ADR-101).
    #[test]
    fn replacing_overlapping_routes_matches_the_system_model((setup, events) in replacing()) {
        if let Err(e) = run_case(setup, &events) {
            prop_assert!(false, "{}\nsetup: {:?}", e, setup);
        }
    }
}

proptest! {
    #![proptest_config(config(cases()))]

    /// A `send_rate_limit` changes when a peer is sent things (ADR-123), and no
    /// invariant: not what it holds in the end, nor what is allowed on the way.
    #[test]
    fn limited_peers_match_the_system_model((setup, events) in limited(case())) {
        if let Err(e) = run_case(setup, &events) {
            prop_assert!(false, "{}\nsetup: {:?}", e, setup);
        }
    }

    #[test]
    fn replacing_routes_at_limited_peers_matches_the_system_model(
        (setup, events) in limited(replacing())
    ) {
        if let Err(e) = run_case(setup, &events) {
            prop_assert!(false, "{}\nsetup: {:?}", e, setup);
        }
    }
}

/// The two tests above are about something: most of their cases wait for a limit.
#[test]
fn limited_cases_wait_for_their_limits() {
    let mut runner = TestRunner::new_with_rng(
        Config::default(),
        TestRng::deterministic_rng(RngAlgorithm::ChaCha),
    );
    let strategy = limited(case());
    let waited = (0..100)
        .filter(|_| {
            let (setup, events) = strategy.new_tree(&mut runner).unwrap().current();
            run_case(setup, &events).unwrap().limit_waits > 0
        })
        .count();
    assert!(waited > 50, "{waited} of 100");
}

// ── Negative controls ────────────────────────────────────────────────────────

/// A fixed-seed run of the model with `mutant` on. Returns the shrunk
/// failure's message and sequence, or `None` if the model did not find it.
fn find(
    strategy: &impl Strategy<Value = (Setup, Vec<Event>)>,
    mutant: Mutant,
    cases: u32,
) -> Option<(String, Setup, Vec<Event>)> {
    let _on = activate(mutant);
    let mut runner = TestRunner::new_with_rng(
        Config {
            cases,
            failure_persistence: None,
            max_shrink_iters: 1_000,
            ..Config::default()
        },
        TestRng::deterministic_rng(RngAlgorithm::ChaCha),
    );
    match runner.run(strategy, |(setup, events)| {
        run_case(setup, &events)
            .map(|_| ())
            .map_err(proptest::test_runner::TestCaseError::fail)
    }) {
        Err(TestError::Fail(reason, (setup, events))) => {
            Some((reason.message().to_string(), setup, events))
        }
        Ok(()) => None,
        Err(other) => panic!("{other:?}"),
    }
}

/// `strategy`'s cases, with `fault` in the driver.
fn with_fault(
    strategy: impl Strategy<Value = (Setup, Vec<Event>)>,
    fault: Fault,
) -> impl Strategy<Value = (Setup, Vec<Event>)> {
    strategy.prop_map(move |(setup, events)| (Setup { fault, ..setup }, events))
}

/// Expects one of `strategy`'s first `cases` cases to fail by the check whose
/// message contains `check`, with the defect the caller has made. Not shrunk:
/// shrinking may end at another check that the same defect fails.
fn expect_check_fails(
    strategy: &impl Strategy<Value = (Setup, Vec<Event>)>,
    cases: u32,
    check: &str,
) {
    let mut runner = TestRunner::new_with_rng(
        Config::default(),
        TestRng::deterministic_rng(RngAlgorithm::ChaCha),
    );
    let found = (1..=cases).find(|_| {
        let (setup, events) = strategy.new_tree(&mut runner).unwrap().current();
        run_case(setup, &events).is_err_and(|e| e.contains(check))
    });
    let Some(found) = found else {
        panic!("no case of {cases} fails by \"{check}\"");
    };
    eprintln!("case {found} fails by \"{check}\"");
}

fn expect_found(mutant: Mutant, cases: u32, contains: &[&str]) {
    expect_found_in(&case(), mutant, cases, contains);
}

/// [`expect_found`], among the sequences of `strategy`.
fn expect_found_in(
    strategy: &impl Strategy<Value = (Setup, Vec<Event>)>,
    mutant: Mutant,
    cases: u32,
    contains: &[&str],
) {
    let Some((reason, setup, events)) = find(strategy, mutant, cases) else {
        panic!("the model did not find {mutant:?} in {cases} cases");
    };
    eprintln!("{mutant:?}: {reason}\n{setup:?}\n{events:#?}");
    assert!(
        contains.iter().any(|c| reason.contains(c)),
        "{mutant:?} was found, but not by the expected check: {reason}"
    );
}

/// How many of `strategy`'s first `cases` cases send the peers something else
/// when run again as `again` changes them.
fn differ(
    strategy: &impl Strategy<Value = (Setup, Vec<Event>)>,
    cases: u32,
    again: impl Fn(Setup) -> Setup,
) -> usize {
    let mut runner = TestRunner::new_with_rng(
        Config::default(),
        TestRng::deterministic_rng(RngAlgorithm::ChaCha),
    );
    (0..cases)
        .filter(|_| {
            let (setup, events) = strategy.new_tree(&mut runner).unwrap().current();
            transcribe(setup, &events).0 != transcribe(again(setup), &events).0
        })
        .count()
}

/// What a failure prints repeats it exactly: nothing outside the case, such as
/// the order of a hash map, changes what is sent, when, or in what order.
#[test]
fn a_case_is_the_same_run_every_time() {
    assert_eq!(differ(&case(), 60, |setup| setup), 0);
    assert_eq!(differ(&replacing(), 200, |setup| setup), 0);
    // The control: the order of the peers does change runs, and this sees it.
    let reseeded = |setup: Setup| Setup {
        hash_seed: !setup.hash_seed,
        ..setup
    };
    assert_ne!(differ(&replacing(), 50, reseeded), 0);
}

// ── Negative controls ───────────────────────────────────────────────────────
//
// Each switches on one deliberate defect and shows the randomized model finds
// it, by the check meant to: the deterministic runner makes the case count a
// fixed cost, chosen as a few times what finding it took.

/// #180, found by the extended model: P3 (iBGP, `advertisement_interval =
/// 5`) is sent a route; a change to it inside the interval is held; a ROA's
/// re-evaluation walk then sent it at once. Now the walk decides under the
/// gate, and the change waits for the interval.
#[test]
fn a_walk_does_not_send_a_change_mrai_holds_back() {
    let ann = |otc| Ann {
        v: 0,
        otc,
        lp: false,
        looped: false,
        tag: false,
    };
    let setup = Setup {
        rov: true,
        hold_prefixes: 4096,
        intervals: [None, None, None, Some(5), None],
        ..PLAIN
    };
    let events = [
        Event::Announce {
            peer: 1,
            fam: Fam::V6,
            p: 4,
            ann: ann(Otc::None),
        },
        Event::Announce {
            peer: 1,
            fam: Fam::V6,
            p: 4,
            ann: ann(Otc::Member),
        },
        Event::RoaAdded {
            fam: Fam::V4,
            p: 0,
            asn: 0,
        },
    ];
    expect_pass(setup, &events);
    let _on = activate(Mutant::MraiOnChangesOnly);
    let err = run_case(setup, &events).expect_err("the control");
    assert!(err.contains("inside its MRAI interval"), "{err}");
}

/// Found by the model at 20,000 cases: P4 (5 s) is owed P3's route when a ROA
/// rejects it. The route goes out before the walk reaches the prefix and
/// decides the withdrawal; our own route is originated before that is sent.
/// P4 gets one route and then the other, with no withdrawal between and no
/// wait: the withdrawal cleared the stamp when it was decided (ADR-091's
/// recorded deviation). Waiting would leave P4 on a route already rejected.
#[test]
fn a_route_that_overtakes_an_unsent_withdrawal_does_not_wait() {
    let setup = Setup {
        rov: true,
        capacity: 2,
        hold_prefixes: 3,
        intervals: [None, None, None, None, Some(5)],
        ..PLAIN
    };
    let withdraw = Event::WithdrawOriginated { fam: Fam::V4, p: 0 };
    let events = [
        Event::Announce {
            peer: 3,
            fam: Fam::V6,
            p: 2,
            ann: Ann {
                v: 0,
                otc: Otc::None,
                lp: false,
                looped: false,
                tag: false,
            },
        },
        Event::RoaAdded {
            fam: Fam::V6,
            p: 2,
            asn: 1,
        },
        withdraw.clone(),
        withdraw,
        Event::Originate {
            fam: Fam::V6,
            p: 2,
            tag: false,
        },
        Event::Pump,
    ];
    expect_pass(setup, &events);
}

/// Codex review of #180, found by the model with the stamp taken at the
/// decision (`Mutant::MraiStampsAtDecision`): P0 (5 s) has room for one
/// UPDATE, so its route for p2 is decided behind p0's and sent only after an
/// MRAI expiry; p2's change then is inside the interval of that send. With the
/// stamp taken at the send it is held; at the decision, it went at once.
#[test]
fn a_decision_sent_after_an_expiry_starts_the_interval() {
    let setup = Setup {
        intervals: [Some(5), None, None, None, None],
        ..PLAIN
    };
    let events = [
        Event::Announce {
            peer: 2,
            fam: Fam::V4,
            p: 0,
            ann: plain(0),
        },
        Event::Announce {
            peer: 1,
            fam: Fam::V4,
            p: 2,
            ann: plain(0),
        },
        Event::Elapse {
            secs: 6,
            starved: true,
        },
        Event::Down {
            peer: 2,
            unclean: false,
        },
        Event::Originate {
            fam: Fam::V4,
            p: 2,
            tag: false,
        },
    ];
    expect_pass(setup, &events);
    let _on = activate(Mutant::MraiStampsAtDecision);
    let err = run_case(setup, &events).expect_err("the control");
    assert!(err.contains("inside its MRAI interval"), "{err}");
}

/// A model error `the_daemon_matches_the_system_model` found on CI (#180):
/// P0, which does not read, is sent a route, its withdrawal and another route.
/// When it reads them, the first route is the target again, set at a tick
/// after it was sent. The check took that tick for its decision, and so held
/// the next announcement to an interval the daemon never started, though a
/// withdrawal had cleared it. Invariant 10 now measures from the tick the
/// UPDATE was sent, and a withdrawal read clears it.
#[test]
fn an_old_announcement_read_late_starts_no_interval() {
    let ann = Ann {
        v: 0,
        otc: Otc::None,
        lp: false,
        looped: false,
        tag: false,
    };
    expect_pass(
        Setup {
            capacity: 2,
            hold_prefixes: 3,
            intervals: [Some(5), None, None, None, None],
            ..PLAIN
        },
        &[
            Event::Stall {
                peer: 0,
                stalled: true,
            },
            Event::Announce {
                peer: 4,
                fam: Fam::V4,
                p: 0,
                ann,
            },
            Event::Down {
                peer: 4,
                unclean: false,
            },
            Event::Announce {
                peer: 1,
                fam: Fam::V4,
                p: 0,
                ann,
            },
            Event::Up { peer: 4 },
            Event::Down {
                peer: 1,
                unclean: false,
            },
        ],
    );
}

#[test]
fn negative_control_mrai_interval_ignored() {
    // #576: a peer's `advertisement_interval` ignored, so nothing is held
    // (RFC 4271 §9.2.1.1, invariant 10).
    expect_found(
        Mutant::MraiIntervalIgnored,
        400,
        &["inside its MRAI interval"],
    );
}

#[test]
fn negative_control_mrai_on_changes_only() {
    // #180: only the route-change paths gated, as before; the others send a
    // change inside the interval (invariant 10).
    expect_found(
        Mutant::MraiOnChangesOnly,
        400,
        &["inside its MRAI interval"],
    );
}

/// What a defect of invariant 12 is reported as.
const NOT_SETTLED: &str = "with nothing left to do";

#[test]
fn negative_control_loop_wakes_late() {
    // RFC 4271 §9.2.1.1: "SHALL be advertised at the end of" the interval; here
    // a second later (invariant 12).
    expect_check_fails(&with_fault(case(), Fault::LoopWakesLate), 400, NOT_SETTLED);
}

#[test]
fn negative_control_mrai_holds_withdrawals() {
    // ADR-091: a withdrawal does not wait for the interval (invariant 12).
    let _on = activate(Mutant::MraiHoldsWithdrawals);
    expect_check_fails(&case(), 400, NOT_SETTLED);
}

#[test]
fn negative_control_communities_not_sent() {
    // A block that reaches the peer without BLACKHOLE blocks nothing.
    let _on = activate(Mutant::CommunitiesNotSent);
    expect_check_fails(&case(), 200, "communities: []");
}

#[test]
fn negative_control_originated_well_known_suppressed() {
    // #695: a block sent to no external peer, for its NO_EXPORT.
    let _on = activate(Mutant::OriginatedWellKnownSuppressed);
    expect_check_fails(&case(), 200, NOT_SETTLED);
}

#[test]
fn negative_control_unblocked_by_a_removal() {
    // A withdrawal goes ahead of the block that replaces it (invariant 11).
    let _on = activate(Mutant::RemovalsDoNotWait);
    expect_check_fails(&replacing(), 2000, "was unblocked by the loss of");
}

#[test]
fn negative_control_blackhole_agreement_assumed() {
    // RFC 7999 §3.3: honored with no agreement on the session.
    let cases = with_fault(case(), Fault::AgreementAssumed);
    expect_check_fails(&cases, 200, "FIB holds Some(Null)");
}

#[test]
fn negative_control_blackhole_scope_widened() {
    // RFC 7999 §3.3: honored for a prefix the peer is not authorized for.
    let cases = with_fault(case(), Fault::ScopeWidened);
    expect_check_fails(&cases, 200, "FIB holds Some(Null)");
}

#[test]
fn negative_control_blackhole_agreement_lost() {
    // An agreed request not honored.
    let cases = with_fault(case(), Fault::AgreementLost);
    expect_check_fails(&cases, 200, "the model says Some(Null)");
}

#[test]
fn negative_control_blackhole_tag_unseen() {
    // A request taken for a unicast route: forwarded, and sent to peers.
    let cases = with_fault(case(), Fault::TagUnseen);
    expect_check_fails(&cases, 200, "FIB holds Some(Route(");
    let cases = with_fault(case(), Fault::TagUnseenFibUnchecked);
    expect_check_fails(&cases, 200, "never to be sent to it");
}

#[test]
fn negative_control_selection_not_deferred() {
    // #546: deferral held back advertisement while selection went on.
    expect_found(
        Mutant::SelectionNotDeferred,
        200,
        &["selected while selection is deferred"],
    );
}

#[test]
fn negative_control_forwarding_not_held() {
    // #546: a deferred family's changes reached the FIB.
    expect_found(
        Mutant::ForwardingNotHeld,
        200,
        &["FIB programmed while selection is deferred"],
    );
}

#[test]
fn negative_control_ipv4_origination_skips_fib() {
    // #323: a route displaced by an originated IPv4 one stayed installed.
    expect_found(Mutant::Ipv4OriginationSkipsFib, 200, &["the V4 FIB holds"]);
}

#[test]
fn negative_control_configured_members_ignored() {
    // #527: the RFC 9234 egress check missed configured Member-AS Numbers.
    expect_found(Mutant::ConfiguredMembersIgnored, 200, &["Member-AS OTC"]);
}

#[test]
fn negative_control_empty_family_charges_step() {
    // #570: at a step of one, IPv6 was never selected.
    expect_found(Mutant::EmptyFamilyChargesStep, 100, &["did not settle"]);
}

#[test]
fn negative_control_no_egress_rov_term() {
    // RFC 8893 egress validation configured but never applied.
    expect_found(Mutant::NoEgressRovTerm, 200, &["Invalid", "holds"]);
}

#[test]
fn negative_control_unchanged_resent() {
    // #440: a route the peer holds, unchanged, sent again.
    expect_found(Mutant::UnchangedResent, 200, &["again, unchanged"]);
}

#[test]
fn negative_control_partial_bits_not_sent() {
    // #511: an attribute we attached was sent as if the originator had.
    expect_found(
        Mutant::PartialBitsNotSent,
        200,
        &["otc: Some(64496), partial: PartialBits(0)"],
    );
}

#[test]
fn negative_control_owed_ignores_peer() {
    // A change back to the route the peer holds, before the change was
    // sent, sends it again (RFC 4271 §9.2). 40 of 4000 cases expose it.
    expect_found(Mutant::OwedIgnoresPeer, 2000, &["again, unchanged"]);
}

#[test]
fn negative_control_egress_local_pref_off() {
    // #369: no LOCAL_PREF toward an internal peer (RFC 4271 §5.1.5).
    let Some((reason, ..)) = find(&case(), Mutant::EgressLocalPrefOff, 200) else {
        panic!("the model did not find EgressLocalPrefOff in 200 cases");
    };
    assert!(
        reason.contains("lp: None") && reason.contains("never to be sent to it"),
        "EgressLocalPrefOff was found, but not by the LOCAL_PREF check: {reason}"
    );
}

/// #789: a route in the table again is not the list's to withdraw.
#[test]
fn withdrawing_a_route_that_is_in_the_table_again_is_found() {
    expect_found(
        Mutant::WithdrawnThoughInTheTable,
        2000,
        &["End-of-RIB without"],
    );
}

#[test]
fn negative_control_reevaluation_drops_withdrawals() {
    // A policy change's pass never sends the withdrawals it decides.
    expect_found(Mutant::ReevaluationDropsWithdrawals, 200, &["holds"]);
}

#[test]
fn negative_control_end_of_rib_at_timeout() {
    // ADR-062: End-of-RIB sent at the replay timeout, before CompleteReplay.
    expect_found(Mutant::EndOfRibAtTimeout, 400, &["before CompleteReplay"]);
}

#[test]
fn negative_control_held_back_lost() {
    // Among the 200 cases of `case`, one exposed this, in 94% of runs (#674).
    // Among those of `holding_back`, 13 or more did in each of 300 runs, and 8
    // did in every run.
    expect_found_in(
        &holding_back(),
        Mutant::HeldBackLost,
        200,
        &["End-of-RIB without", "holds", "left uncovered"],
    );
}

#[test]
fn negative_control_nothing_behind_the_cursor() {
    expect_found(
        Mutant::NothingBehindTheCursor,
        200,
        &["holds", "left uncovered"],
    );
}

#[test]
fn negative_control_end_of_rib_ignores_refresh() {
    expect_found(
        Mutant::EndOfRibIgnoresRefresh,
        400,
        &["holds", "left uncovered"],
    );
}

#[test]
#[ignore = "takes about 8 s in a debug build; run with --ignored"]
fn negative_control_end_of_rib_ignores_barrier() {
    // Among the 2000 cases of `case`, none exposed this after the generator
    // gained `Stall` (#674). Among those of `holding_back`, cases 778, 862,
    // 1346 and 1715 did, in each of 64 runs.
    expect_found_in(
        &holding_back(),
        Mutant::EndOfRibIgnoresBarrier,
        2000,
        &["End-of-RIB without"],
    );
}

// ── Shrunk failures, fixed ───────────────────────────────────────────────────
//
// Each sequence below is a minimal failing input the property shrank to while
// the model was built, kept so it runs on every build. The first two were
// the model's own errors; the others are the daemon's, tolerated or open.

const PLAIN: Setup = Setup {
    confed: false,
    rov: false,
    capacity: 1,
    hold_prefixes: 1,
    step: 1,
    mix: Mix::Both,
    intervals: [None; PEERS],
    limits: [None; PEERS],
    scopes: [None; PEERS],
    hash_seed: 0,
    fault: Fault::None,
};

fn plain(v: usize) -> Ann {
    Ann {
        v,
        otc: Otc::None,
        lp: false,
        looped: false,
        tag: false,
    }
}

fn expect_pass(setup: Setup, events: &[Event]) {
    if let Err(e) = run_case(setup, events) {
        panic!("{e}");
    }
}

/// A model error `limited_peers_match_the_system_model` found on CI. P2 announces
/// a route without an OTC, which we attach (RFC 9234 §5), so its Partial bit is
/// set; then the same route with that OTC, whose bit is clear. That is a change,
/// and is sent (ADR-119). It waits for P4's limit while a ROA makes the route
/// Invalid, goes out as already decided (ADR-022), and is withdrawn. The model
/// did not know the bit, so saw no change and nothing decided.
#[test]
fn a_change_of_the_partial_bit_alone_is_owed() {
    let ann = |v, otc| Ann { otc, ..plain(v) };
    let announce = |peer, p, ann| Event::Announce {
        peer,
        fam: Fam::V6,
        p,
        ann,
    };
    expect_pass(
        Setup {
            rov: true,
            hold_prefixes: 3,
            mix: Mix::OnlyV6,
            limits: [Some(2), None, Some(2), Some(2), Some(2)],
            ..PLAIN
        },
        &[
            Event::Up { peer: 0 },
            announce(2, 3, ann(1, Otc::None)),
            Event::Elapse {
                secs: 1,
                starved: false,
            },
            announce(0, 0, ann(0, Otc::None)),
            announce(2, 3, ann(1, Otc::Sender)),
            announce(0, 0, ann(1, Otc::None)),
            Event::RoaAdded {
                fam: Fam::V6,
                p: 1,
                asn: 0,
            },
            Event::Up { peer: 0 },
        ],
    );
}

/// The one exception to invariant 11, and its limits. P0's changes wait 5 s and
/// P1's do not. The /26 is sent without BLACKHOLE at 0 s, and its first /28
/// with it. At 2 s the /26 becomes a block and the /28, no longer needed, goes.
/// RFC 4271 §9.2.1.1 forbids sending P0 the new /26 before 5 s, and a
/// withdrawal does not wait (ADR-091), so P0 unblocks the /28 until 5 s, and
/// not a moment longer. It holds a route for it throughout. P1 never
/// unblocks it.
#[test]
fn a_block_held_back_by_the_interval_starts_when_it_ends() {
    let clock = paused_clock();
    let _clock = clock.enter();
    let setup = Setup {
        intervals: [Some(5), None, None, None, None],
        ..PLAIN
    };
    let mut d = Driver::new(setup, &clock);
    let blocks = |d: &Driver, k: usize| d.peers[k].blocks(Fam::V4).into_iter().collect::<Vec<_>>();
    d.up(0).unwrap();
    d.up(1).unwrap();
    d.originate(Fam::V4, 0, false).unwrap();
    d.originate(Fam::V4, 3, true).unwrap();
    d.elapse(Duration::from_secs(2), false).unwrap();
    assert_eq!((blocks(&d, 0), blocks(&d, 1)), (vec![3], vec![3]));

    d.originate(Fam::V4, 0, true).unwrap();
    d.apply(&Event::WithdrawOriginated { fam: Fam::V4, p: 3 })
        .unwrap();
    d.elapse(Duration::from_millis(2999), false).unwrap();
    assert_eq!((blocks(&d, 0), blocks(&d, 1)), (vec![], vec![0]));
    assert!(d.peers[0].held[0].contains_key(&0), "still covered");

    d.elapse(Duration::from_millis(1), false).unwrap();
    assert_eq!((blocks(&d, 0), blocks(&d, 1)), (vec![0], vec![0]));
}

/// RFC 7999 §3.3: P1 may have `p` discarded, and asks for it. Whatever then
/// becomes of P0's ordinary route for `p`, `p` stays a null route: P0 withdraws
/// it, or announces and withdraws it afterwards. The random cases seldom have
/// two peers do this to one prefix. Fails if the daemon passes on the unicast
/// withdrawal, which removes the prefix's route whatever its kind.
#[test]
fn a_null_route_outlives_another_peers_route() {
    let clock = paused_clock();
    let _clock = clock.enter();
    for fam in FAMS {
        let setup = Setup {
            scopes: [None, Some(0), None, None, None],
            ..PLAIN
        };
        let mut d = Driver::new(setup, &clock);
        let route = |peer, ann| Event::Announce {
            peer,
            fam,
            p: 0,
            ann,
        };
        let request = Ann {
            tag: true,
            ..plain(0)
        };
        let withdrawn = |peer| Event::Withdraw { peer, fam, p: 0 };
        d.up(0).unwrap();
        d.up(1).unwrap();
        d.apply(&route(0, plain(0))).unwrap();
        assert!(matches!(d.fib.table(fam).get(&0), Some(Slot::Route(_))));
        for event in [
            route(1, request),
            withdrawn(0),
            route(0, plain(0)),
            withdrawn(0),
        ] {
            d.apply(&event).unwrap();
            assert_eq!(d.fib.table(fam).get(&0), Some(&Slot::Null), "{event:?}");
        }
        d.apply(&withdrawn(1)).unwrap();
        assert_eq!(d.fib.table(fam).get(&0), None);
    }
}

/// An originated route reaches every peer. Toward a Peer it carries the OTC
/// egress rule 1 adds (RFC 9234 §5: "If a route is to be advertised to a
/// Customer, a Peer, or an RS-Client ... an OTC Attribute MUST be added with
/// a value equal to the AS number of the local AS"), which the model first
/// forbade. Toward an internal peer it carries LOCAL_PREF (#369, below).
#[test]
fn an_originated_route_reaches_every_peer() {
    for fam in FAMS {
        expect_pass(
            PLAIN,
            &[Event::Originate {
                fam,
                p: 0,
                tag: false,
            }],
        );
    }
}

/// #369. RFC 4271 §5.1.5: "LOCAL_PREF is a well-known attribute that SHALL
/// be included in all UPDATE messages that a given BGP speaker sends to
/// other internal peers." An originated route has none of its own; the
/// iBGP peer P3 is sent the degree of preference it was selected with, 100.
/// Failed before #369 was fixed, and fails with `EgressLocalPrefOff`
/// (`negative_control_egress_local_pref_off`).
#[test]
fn issue_369_local_pref_is_sent_to_internal_peers() {
    for fam in FAMS {
        expect_pass(
            PLAIN,
            &[Event::Originate {
                fam,
                p: 0,
                tag: false,
            }],
        );
    }
}

/// An announcement decided before an export policy change and pending when
/// it comes goes out first, and the re-evaluation pass then withdraws it
/// (ADR-022: "Re-evaluation and refresh passes start once the Adj-RIB-Out is
/// what the peer holds"). In the IPv6 case the pending route is older than
/// the selection the peer is owed when the policy changes.
#[test]
fn an_announcement_pending_at_an_export_change_goes_out_and_is_withdrawn() {
    expect_pass(
        PLAIN,
        &[
            Event::Originate {
                fam: Fam::V4,
                p: 0,
                tag: false,
            },
            Event::SetExport {
                peer: 1,
                fam: Fam::V4,
                accept: false,
            },
        ],
    );
    expect_pass(
        PLAIN,
        &[
            Event::Announce {
                peer: 0,
                fam: Fam::V4,
                p: 0,
                ann: plain(0),
            },
            Event::Announce {
                peer: 0,
                fam: Fam::V4,
                p: 1,
                ann: plain(0),
            },
            Event::SetExport {
                peer: 3,
                fam: Fam::V4,
                accept: false,
            },
        ],
    );
    expect_pass(
        Setup {
            mix: Mix::OnlyV6,
            ..PLAIN
        },
        &[
            Event::Announce {
                peer: 1,
                fam: Fam::V6,
                p: 0,
                ann: plain(1),
            },
            Event::Announce {
                peer: 0,
                fam: Fam::V6,
                p: 0,
                ann: plain(0),
            },
            Event::SetExport {
                peer: 4,
                fam: Fam::V6,
                accept: false,
            },
        ],
    );
}

/// End-of-RIB may pass a route MRAI holds back (ADR-062 §3: "A route held
/// back by MRAI (RFC 4271 §9.2.1.1) needs no barrier"): the route came back
/// less than an interval after it was announced on this session, so the peer
/// holds nothing of it stale for the sweep to remove.
#[test]
fn end_of_rib_may_pass_a_route_mrai_holds_back() {
    expect_pass(
        Setup {
            intervals: [Some(LONGEST_INTERVAL); PEERS],
            ..PLAIN
        },
        &[
            Event::DaemonRestart {
                timeout: true,
                replayed: 0,
            },
            Event::DeferralTimer,
            Event::Up { peer: 0 },
            Event::Up { peer: 4 },
            Event::Announce {
                peer: 4,
                fam: Fam::V4,
                p: 0,
                ann: plain(0),
            },
            Event::Down {
                peer: 4,
                unclean: false,
            },
            Event::Up { peer: 4 },
        ],
    );
}

/// A → B → A for P1: it holds P4's route (A), is owed P0's (B) while MRAI
/// and then its full queue hold it back, and is owed P4's again when P4's
/// session goes. RFC 4271 §9.2: "A BGP speaker SHOULD NOT advertise a given
/// feasible BGP route from its Adj-RIB-Out if it would produce an UPDATE
/// message containing the same BGP route as was previously advertised." The
/// Adj-RIB-Out recorded the pending B, so A was compared with B and sent
/// again; it now knows what the peer holds (`AdjRibOut`'s "what the peer
/// holds"). Failed before the fix, and fails with `OwedIgnoresPeer`
/// (`negative_control_owed_ignores_peer`).
const COALESCED: &[Event] = &[
    Event::Announce {
        peer: 4,
        fam: Fam::V4,
        p: 0,
        ann: Ann {
            v: 0,
            otc: Otc::None,
            lp: false,
            looped: false,
            tag: false,
        },
    },
    Event::WithdrawOriginated { fam: Fam::V4, p: 0 },
    Event::Announce {
        peer: 0,
        fam: Fam::V4,
        p: 0,
        ann: Ann {
            v: 1,
            otc: Otc::None,
            lp: false,
            looped: false,
            tag: false,
        },
    },
    Event::Elapse {
        secs: 30,
        starved: false,
    },
    Event::Down {
        peer: 4,
        unclean: false,
    },
];

#[test]
fn coalesced_change_back_to_the_held_route_sends_nothing() {
    expect_pass(PLAIN, COALESCED);
}

/// The withdrawal variant: an announcement the peer was never sent, still
/// pending (the session's queue holds one UPDATE, the IPv4 one went first),
/// is withdrawn. The peer holds nothing, so it is sent nothing: no
/// withdrawal of a route it never had. Fails with `OwedIgnoresPeer`, which
/// sends one whenever the peer may have held the prefix.
const WITHDRAWN_UNSENT: &[Event] = &[
    Event::AnnounceBoth {
        peer: 0,
        p: 0,
        ann: Ann {
            v: 0,
            otc: Otc::None,
            lp: false,
            looped: false,
            tag: false,
        },
    },
    Event::Withdraw {
        peer: 0,
        fam: Fam::V6,
        p: 0,
    },
];

#[test]
fn a_withdrawn_announcement_never_sent_sends_no_withdrawal() {
    let stats = run_case(PLAIN, WITHDRAWN_UNSENT).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(stats.needless_withdrawals, 0, "{stats:?}");
    let _on = activate(Mutant::OwedIgnoresPeer);
    let stats = run_case(PLAIN, WITHDRAWN_UNSENT).unwrap_or_else(|e| panic!("{e}"));
    assert!(stats.needless_withdrawals > 0, "the control: {stats:?}");
}

/// ADR-101: a withdrawal waits for what overlaps it and was unsent when it was
/// made, not when an earlier withdrawal of the prefix was. Between the two, the
/// prefix is announced again, and what stood in for it comes and goes. Found by
/// the model.
const WITHDRAWN_TWICE_UNSENT: &[Event] = &[
    Event::WithdrawOriginated { fam: Fam::V4, p: 0 },
    Event::Stall {
        peer: 0,
        stalled: true,
    },
    Event::Originate {
        fam: Fam::V4,
        p: 3,
        tag: true,
    },
    Event::Originate {
        fam: Fam::V4,
        p: 2,
        tag: false,
    },
    Event::WithdrawUrgent { fam: Fam::V4, p: 3 },
    Event::WithdrawOriginated { fam: Fam::V4, p: 0 },
    Event::Originate {
        fam: Fam::V4,
        p: 0,
        tag: false,
    },
    Event::Originate {
        fam: Fam::V4,
        p: 0,
        tag: true,
    },
    Event::Originate {
        fam: Fam::V4,
        p: 3,
        tag: false,
    },
    Event::WithdrawUrgent { fam: Fam::V4, p: 3 },
];

#[test]
fn a_second_withdrawal_waits_from_when_it_was_made() {
    expect_pass(PLAIN, WITHDRAWN_TWICE_UNSENT);
    let _on = activate(Mutant::WithdrawalTimedFirst);
    let failed = run_case(PLAIN, WITHDRAWN_TWICE_UNSENT)
        .expect_err("the control: the first withdrawal's time is kept");
    assert!(failed.contains("was unblocked by the loss of"), "{failed}");
}

/// #323. An originated IPv4 route never reached the FIB port
/// (`originate_routes` dropped `rib_insert_v4`'s best-path change), so a
/// learned route it displaced stayed installed. The kernel holds the selected
/// route where it is installable, and otherwise none of ours (ADR-109). IPv6
/// removed it already (#305).
#[test]
fn issue_323_an_originated_ipv4_route_displaces_the_installed_one() {
    expect_pass(
        PLAIN,
        &[
            Event::Announce {
                peer: 1,
                fam: Fam::V4,
                p: 0,
                ann: plain(0),
            },
            Event::Originate {
                fam: Fam::V4,
                p: 0,
                tag: false,
            },
        ],
    );
}

/// A withdrawal that waits sends a route ahead of the initial walk, and then
/// export policy refuses that route: the walk, when it gets there, has to
/// withdraw it. Found by `replacing_overlapping_routes_matches_the_system_model`.
fn refused_after_it_was_sent_ahead_of_the_walk() -> Result<Stats, String> {
    let setup = Setup {
        confed: false,
        rov: false,
        capacity: 1,
        hold_prefixes: 1,
        step: 1,
        mix: Mix::OnlyV4,
        ..PLAIN
    };
    let fam = Fam::V4;
    let events = [
        Event::DaemonRestart {
            timeout: true,
            replayed: 0,
        },
        Event::Originate {
            fam,
            p: 0,
            tag: false,
        },
        Event::Originate {
            fam,
            p: 5,
            tag: false,
        },
        Event::DeferralTimer,
        // Selects the two pending prefixes (ADR-089), so that the session's
        // initial walk starts at once.
        Event::Step,
        Event::Step,
        Event::Up { peer: 0 },
        Event::Originate {
            fam,
            p: 2,
            tag: false,
        },
        Event::WithdrawOriginated { fam, p: 2 },
        Event::WithdrawOriginated { fam, p: 0 },
        Event::SetExport {
            peer: 0,
            fam,
            accept: false,
        },
        Event::Originate {
            fam,
            p: 0,
            tag: false,
        },
    ];
    run_case(setup, &events)
}

/// The same, refused by a ROA: found by [`replacing`], without urgent changes,
/// with `Mutant::EarlyVisitForgotten` on.
fn invalid_after_a_withdrawal_sent_it_ahead_of_the_walk() -> Result<Stats, String> {
    let fam = Fam::V6;
    let setup = Setup {
        rov: true,
        hold_prefixes: 2,
        mix: Mix::OnlyV6,
        ..PLAIN
    };
    let originate = || Event::Originate {
        fam,
        p: 0,
        tag: false,
    };
    let events = [
        Event::Down {
            peer: 0,
            unclean: true,
        },
        originate(),
        originate(),
        Event::Up { peer: 0 },
        Event::WithdrawOriginated { fam, p: 1 },
        Event::RoaAdded { fam, p: 0, asn: 2 },
        originate(),
        Event::CompleteReplay,
        originate(),
        originate(),
    ];
    run_case(setup, &events)
}

/// The same for a route sent ahead because it was made urgent (#789), with the
/// daemon's own holds.
fn invalid_after_it_was_sent_ahead_as_urgent() -> Result<Stats, String> {
    let fam = Fam::V6;
    let setup = Setup {
        rov: true,
        hold_prefixes: 4096,
        mix: Mix::OnlyV6,
        ..PLAIN
    };
    let events = [
        Event::Down {
            peer: 4,
            unclean: false,
        },
        Event::OriginateUrgent {
            fam,
            p: 0,
            tag: false,
        },
        Event::Announce {
            peer: 4,
            fam,
            p: 1,
            ann: plain(0),
        },
        Event::Up { peer: 4 },
        Event::RoaAdded { fam, p: 0, asn: 2 },
    ];
    run_case(setup, &events)
}

#[test]
fn a_route_sent_ahead_of_the_walk_is_withdrawn_once_refused() {
    refused_after_it_was_sent_ahead_of_the_walk().unwrap();
    invalid_after_a_withdrawal_sent_it_ahead_of_the_walk().unwrap();
    invalid_after_it_was_sent_ahead_as_urgent().unwrap();
}

#[test]
fn negative_control_early_visit_forgotten() {
    let _on = activate(Mutant::EarlyVisitForgotten);
    let found = invalid_after_a_withdrawal_sent_it_ahead_of_the_walk().unwrap_err();
    assert!(found.contains("P0 holds V6 0"), "{found}");
    let found = invalid_after_it_was_sent_ahead_as_urgent().unwrap_err();
    assert!(found.contains("P4 holds V6 0"), "{found}");
}

// The limits are several times the cases that it takes to find each.

#[test]
fn negative_control_removals_do_not_wait() {
    // #673: the withdrawal of a block went ahead of what replaced it.
    let mutant = Mutant::RemovalsDoNotWait;
    expect_found_in(&replacing(), mutant, 400, &["left uncovered"]);
}

#[test]
fn negative_control_loss_not_inherited() {
    // ADR-101, rule 2: what replaces an unsent replacement takes its time.
    let mutant = Mutant::LossNotInherited;
    expect_found_in(&replacing(), mutant, 8000, &["left uncovered"]);
}

#[test]
fn negative_control_walk_not_consulted() {
    // A withdrawal overtook the walk that was to send what replaced it.
    let mutant = Mutant::WalkNotConsulted;
    expect_found_in(&replacing(), mutant, 8000, &["left uncovered"]);
}

#[test]
fn negative_control_walked_left_out() {
    // #706: a walked announcement not yet sent was left out of the index, so a
    // withdrawal went ahead of it.
    let mutant = Mutant::WalkedLeftOut;
    expect_found_in(&replacing(), mutant, 8000, &["left uncovered"]);
}
