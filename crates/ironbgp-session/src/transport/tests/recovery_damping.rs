//! Issue #611: reconnect damping counts failed attempts to recover the peer,
//! not the duplicate connections a collision discards.
//!
//! RFC 4271 §8.2.2 has a connection that is closed for a collision "(optionally)
//! [perform] peer oscillation damping" and §8.1.1 leaves the accounting open, so
//! the rule is the owner's, recorded in the issue:
//!
//! - A duplicate discarded while another usable connection survives does not
//!   count.
//! - If the retained connection then fails as well, that is one failed attempt.
//! - A retained connection that still waits for its OPEN or KEEPALIVE is not
//!   yet a survivor: what it comes to settles the count.
//!
//! The oracle is [`hold`]: after `n` failed attempts the next dial waits
//! 2ⁿ s, at most 60 s (ADR-023). It is checked against the times of the
//! session's dials, on a paused clock. BGP Identifiers: 10.0.0.1 here,
//! 10.0.0.2 the peer's, so the connection the peer initiates wins (§6.8).

use proptest::prelude::*;
use tokio::time::Instant;

use super::collision_failures::{
    Bench, SECOND, expect_cease, expect_fsm_error_in_open_sent, expect_keepalive, expect_open,
    open, open_confirm, say,
};
use super::*;
use crate::fsm::State;

/// The wait before the next dial once `failures` attempts in a row have failed
/// before it and this one has too.
fn hold(failures: u32) -> Duration {
    Duration::from_secs(2u64.saturating_pow(failures).min(60))
}

fn cease(subcode: CeaseError) -> BgpMessage {
    BgpMessage::Notification(NotificationMessage {
        error: NotificationError::Cease(subcode),
        data: vec![],
    })
}

/// The peer closes the connection because it keeps the other one (§6.8).
fn discard(peer: MockPeer) {
    say(&peer, cease(CeaseError::ConnectionCollisionResolution));
    drop(peer);
}

/// How a collision leaves the session with one connection of two.
#[derive(Debug, Clone, Copy)]
enum Duplicate {
    /// Our own late dial loses to the peer's connection.
    OurDialLoses,
    /// The session's connection loses to the candidate in `OpenConfirm`.
    OursClosedHere,
    /// The peer closes the session's connection before its OPEN, with the
    /// candidate's OPEN already in.
    ClosedByPeerInOpenSent,
    /// The same, with the candidate's OPEN still to come.
    ClosedByPeerBeforeTheCandidatesOpen,
    /// The same, in `OpenConfirm`.
    ClosedByPeerInOpenConfirm,
    /// The same, once Established on this side and not on the peer's: the
    /// asymmetric race.
    ClosedByPeerInEstablished,
    /// The same as `ClosedByPeerBeforeTheCandidatesOpen`, but the candidate's
    /// OPEN comes only after the next dial has started.
    SlowCandidate,
    /// The same, but that next dial has connected when the candidate's OPEN
    /// comes: the session goes on over the candidate (#791), and the peer
    /// closes the new connection.
    SlowCandidateAfterRedial,
    /// The peer ends the connection without a NOTIFICATION.
    EndedByPeer,
    /// The candidate goes before its OPEN.
    CandidateClosedByPeer,
    /// The candidate has its OPEN in first, and the session goes on over it
    /// (#791). The peer closes that one, and only then sends its OPEN on the
    /// session's first connection.
    CandidateAheadClosedByPeer,
}

const EVERY_DUPLICATE: [Duplicate; 11] = [
    Duplicate::OurDialLoses,
    Duplicate::OursClosedHere,
    Duplicate::ClosedByPeerInOpenSent,
    Duplicate::ClosedByPeerBeforeTheCandidatesOpen,
    Duplicate::ClosedByPeerInOpenConfirm,
    Duplicate::ClosedByPeerInEstablished,
    Duplicate::SlowCandidate,
    Duplicate::SlowCandidateAfterRedial,
    Duplicate::EndedByPeer,
    Duplicate::CandidateClosedByPeer,
    Duplicate::CandidateAheadClosedByPeer,
];

impl Duplicate {
    /// From the session's next dial to the end of the duplicate: the retained
    /// connection, in `OpenConfirm`, and when that dial was made.
    #[allow(clippy::too_many_lines)] // one short arm for each case
    async fn resolve(self, bench: &mut Bench) -> (MockPeer, Instant) {
        let (dial, dialled) = bench.dial().await;
        let mut retained = match self {
            Self::OurDialLoses => {
                let mut theirs = bench.incoming().await;
                expect_open(&mut theirs).await;
                say(&theirs, open(90, &[]));
                expect_keepalive(&mut theirs).await;
                let mut ours = bench.connect(dial).await;
                say(&ours, open(90, &[]));
                expect_cease(&mut ours, CeaseError::ConnectionCollisionResolution).await;
                return (theirs, dialled);
            }
            Self::OursClosedHere => {
                let mut ours = bench.connect(dial).await;
                say(&ours, open(90, &[]));
                expect_keepalive(&mut ours).await;
                let theirs = bench.candidate().await;
                say(&theirs, open(90, &[]));
                expect_cease(&mut ours, CeaseError::ConnectionCollisionResolution).await;
                theirs
            }
            Self::ClosedByPeerInOpenSent => {
                let ours = bench.connect(dial).await;
                let theirs = bench.candidate().await;
                say(&theirs, open(90, &[]));
                assert_eq!(bench.validated().await, State::OpenSent);
                discard(ours);
                theirs
            }
            Self::ClosedByPeerBeforeTheCandidatesOpen => {
                let ours = bench.connect(dial).await;
                let theirs = bench.candidate().await;
                discard(ours);
                bench.reaches(State::Idle).await;
                say(&theirs, open(90, &[]));
                theirs
            }
            Self::ClosedByPeerInOpenConfirm => {
                let mut ours = bench.connect(dial).await;
                say(&ours, open(90, &[]));
                expect_keepalive(&mut ours).await;
                let theirs = bench.candidate().await;
                discard(ours);
                bench.reaches(State::Idle).await;
                say(&theirs, open(90, &[]));
                theirs
            }
            Self::ClosedByPeerInEstablished => {
                let mut ours = bench.connect(dial).await;
                say(&ours, open(90, &[]));
                expect_keepalive(&mut ours).await;
                let theirs = bench.candidate().await;
                say(&ours, BgpMessage::Keepalive);
                bench.expect_established().await;
                discard(ours);
                let ended = bench.event().await;
                assert!(matches!(ended, SessionEvent::Terminated(_)), "{ended:?}");
                say(&theirs, open(90, &[]));
                theirs
            }
            Self::SlowCandidate => {
                let ours = bench.connect(dial).await;
                let theirs = bench.candidate().await;
                discard(ours);
                let _unanswered = bench.dial().await;
                say(&theirs, open(90, &[]));
                theirs
            }
            Self::SlowCandidateAfterRedial => {
                let ours = bench.connect(dial).await;
                let mut theirs = bench.candidate().await;
                discard(ours);
                let (dial, _) = bench.dial().await;
                let mut again = bench.connect(dial).await;
                say(&theirs, open(90, &[]));
                expect_keepalive(&mut theirs).await;
                say(&again, cease(CeaseError::ConnectionCollisionResolution));
                expect_fsm_error_in_open_sent(&mut again).await;
                return (theirs, dialled);
            }
            Self::EndedByPeer => {
                let ours = bench.connect(dial).await;
                let theirs = bench.candidate().await;
                drop(ours);
                bench.reaches(State::Active).await;
                say(&theirs, open(90, &[]));
                theirs
            }
            Self::CandidateClosedByPeer => {
                let ours = bench.connect(dial).await;
                let theirs = bench.candidate().await;
                discard(theirs);
                say(&ours, open(90, &[]));
                ours
            }
            Self::CandidateAheadClosedByPeer => {
                let ours = bench.connect(dial).await;
                let mut theirs = bench.candidate().await;
                say(&theirs, open(90, &[]));
                expect_keepalive(&mut theirs).await;
                discard(theirs);
                bench.reaches(State::Idle).await;
                say(&ours, open(90, &[]));
                ours
            }
        };
        expect_keepalive(&mut retained).await;
        (retained, dialled)
    }
}

/// What becomes of the retained connection.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Retained {
    /// It fails before Established.
    Fails,
    /// It establishes, and is lost within `DAMPING_RESET_AFTER`.
    Flaps,
    /// It establishes and stays up for that long.
    StaysUp,
}

/// Runs one attempt with a collision in it. When the attempt ended.
async fn attempt(bench: &mut Bench, duplicate: Duplicate, retained: Retained) -> Instant {
    let (peer, _) = duplicate.resolve(bench).await;
    if retained != Retained::Fails {
        say(&peer, BgpMessage::Keepalive);
        bench.expect_established().await;
        if retained == Retained::StaysUp {
            let up = Instant::now() + crate::fsm::DAMPING_RESET_AFTER;
            while Instant::now() < up {
                tokio::time::sleep(20 * SECOND).await;
                say(&peer, BgpMessage::Keepalive);
            }
        }
    }
    drop(peer);
    if retained != Retained::Fails {
        let ended = bench.event().await;
        assert!(matches!(ended, SessionEvent::Terminated(_)), "{ended:?}");
    }
    Instant::now()
}

/// An attempt on one connection that fails in `OpenConfirm`.
async fn fail_plainly(bench: &mut Bench) -> Instant {
    drop(open_confirm(bench, 90).await);
    Instant::now()
}

/// Two failed attempts; then a collision whose retained connection does
/// `retained`; then one more failed attempt. The waits after the last two.
async fn waits_around(duplicate: Duplicate, retained: Retained) -> [Duration; 2] {
    let mut bench = Bench::start(test_config()).await;
    for _ in 0..2 {
        fail_plainly(&mut bench).await;
    }
    let ended = attempt(&mut bench, duplicate, retained).await;
    let (dial, at) = bench.dial().await;
    let first = at - ended;
    let mut peer = bench.connect(dial).await;
    say(&peer, open(90, &[]));
    expect_keepalive(&mut peer).await;
    drop(peer);
    let ended = Instant::now();
    [first, bench.dial().await.1 - ended]
}

/// Every collision, with the waits it gives, against `expected`.
async fn check_every_duplicate(retained: Retained, expected: [Duration; 2]) {
    let mut wrong = vec![];
    for duplicate in EVERY_DUPLICATE {
        let waits = waits_around(duplicate, retained).await;
        if waits != expected {
            wrong.push((duplicate, waits));
        }
    }
    assert!(wrong.is_empty(), "expected {expected:?}, got {wrong:#?}");
}

/// Case 1. The session is then lost within a minute, which shows the count as
/// it was: neither raised by the duplicate nor reset by its disposal (case 5).
#[tokio::test(start_paused = true)]
async fn a_duplicate_is_not_counted_when_the_other_connection_establishes() {
    check_every_duplicate(Retained::Flaps, [hold(2), hold(3)]).await;
}

/// Case 1, to the end: staying up for a minute resets the count, as ever.
#[tokio::test(start_paused = true)]
async fn a_survivor_that_stays_up_resets_the_count() {
    check_every_duplicate(Retained::StaysUp, [hold(0), hold(1)]).await;
}

/// Case 2.
#[tokio::test(start_paused = true)]
async fn a_duplicate_and_a_retained_connection_that_fails_are_one_failure() {
    check_every_duplicate(Retained::Fails, [hold(2), hold(3)]).await;
}

/// Which of the two connections the peer's end comes first on.
#[derive(Debug, Clone, Copy)]
enum First {
    Ours,
    Theirs,
}

/// Which side is behind in the race of cases 3 and 4.
#[derive(Debug, Clone, Copy)]
enum Race {
    /// This side is in `OpenConfirm` and keeps the peer's connection, while
    /// the peer is already Established on the other one and closes it.
    PeerAhead,
    /// The other way round: this side is Established, and the peer closes
    /// that connection while this side closes the peer's.
    PeerBehind,
    /// The peer closes both with neither decided here: the candidate has sent
    /// its OPEN, and the session has gone on over it; the session's first
    /// connection has not.
    Undecided(First),
    /// The same, with the candidate silent.
    Silent(First),
}

const EVERY_RACE: [Race; 6] = [
    Race::PeerAhead,
    Race::PeerBehind,
    Race::Undecided(First::Ours),
    Race::Undecided(First::Theirs),
    Race::Silent(First::Ours),
    Race::Silent(First::Theirs),
];

impl Race {
    /// One attempt, from its dial to the end of both connections. When it was
    /// dialled and when it ended.
    async fn run(self, bench: &mut Bench) -> (Instant, Instant) {
        let (dial, dialled) = bench.dial().await;
        let mut ours = bench.connect(dial).await;
        match self {
            Self::PeerAhead => {
                say(&ours, open(90, &[]));
                expect_keepalive(&mut ours).await;
                let mut theirs = bench.candidate().await;
                say(&theirs, open(90, &[]));
                expect_cease(&mut ours, CeaseError::ConnectionCollisionResolution).await;
                expect_keepalive(&mut theirs).await;
                discard(theirs);
            }
            Self::PeerBehind => {
                say(&ours, open(90, &[]));
                expect_keepalive(&mut ours).await;
                let mut theirs = bench.candidate().await;
                say(&ours, BgpMessage::Keepalive);
                bench.expect_established().await;
                say(&theirs, open(90, &[]));
                expect_cease(&mut theirs, CeaseError::ConnectionCollisionResolution).await;
                discard(ours);
                let ended = bench.event().await;
                assert!(matches!(ended, SessionEvent::Terminated(_)), "{ended:?}");
            }
            Self::Undecided(first) => {
                let theirs = bench.candidate().await;
                say(&theirs, open(90, &[]));
                assert_eq!(bench.validated().await, State::OpenSent);
                match first {
                    First::Ours => {
                        say(&ours, cease(CeaseError::ConnectionCollisionResolution));
                        expect_fsm_error_in_open_sent(&mut ours).await;
                        discard(theirs);
                        bench.reaches(State::Idle).await;
                    }
                    First::Theirs => {
                        discard(theirs);
                        bench.reaches(State::Idle).await;
                        discard(ours);
                    }
                }
            }
            Self::Silent(first) => {
                let theirs = bench.candidate().await;
                match first {
                    First::Ours => {
                        discard(ours);
                        bench.reaches(State::Idle).await;
                        discard(theirs);
                    }
                    First::Theirs => {
                        discard(theirs);
                        discard(ours);
                    }
                }
            }
        }
        (dialled, Instant::now())
    }
}

/// Cases 3, 4 and 5: each race in which both connections close, in either
/// order, is one failure. Repeated, the waits double to the maximum, so the
/// dials are bounded: at most 7 in the first two minutes, then one a minute.
#[tokio::test(start_paused = true)]
async fn a_race_that_closes_both_connections_is_one_failure_each_time() {
    let mut wrong = vec![];
    for race in EVERY_RACE {
        let mut bench = Bench::start(test_config()).await;
        let mut waits = vec![];
        let mut dials = vec![];
        let mut ended = None;
        for _ in 0..9 {
            let (dialled, end) = race.run(&mut bench).await;
            waits.extend(ended.map(|e| dialled - e));
            dials.push(dialled);
            ended = Some(end);
        }
        let expected: Vec<_> = (0..8).map(hold).collect();
        let early = dials.iter().filter(|&&d| d - dials[0] < 120 * SECOND);
        if waits != expected || early.count() > 7 {
            wrong.push((race, waits));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// An operator's start in Idle resets damping, also while a candidate is still
/// to settle the failure before it.
#[tokio::test(start_paused = true)]
async fn a_start_by_the_operator_is_not_undone_by_a_candidate() {
    let mut bench = Bench::start(test_config()).await;
    for _ in 0..3 {
        fail_plainly(&mut bench).await;
    }
    let (dial, _) = bench.dial().await;
    let ours = bench.connect(dial).await;
    let mut theirs = bench.candidate().await;
    discard(ours);
    bench.reaches(State::Idle).await;
    bench.handle.start().await;
    let _unanswered = bench.dial().await;
    say(&theirs, open(90, &[]));
    expect_keepalive(&mut theirs).await;
    drop(theirs);
    let ended = Instant::now();
    assert_eq!(bench.dial().await.1 - ended, hold(0));
}

/// A new connection from a restarted peer (RFC 4724 §5) is no duplicate of
/// the Established session it replaces. That session's end counts as any
/// other's that did not stay up, and the failure of the new connection is the
/// next.
#[tokio::test(start_paused = true)]
async fn the_end_of_a_session_is_counted_though_its_peer_reconnects() {
    let gr = [Capability::GracefulRestart {
        restart_flags: 0,
        restart_time: 120,
        families: vec![crate::message::GracefulRestartFamily {
            afi_safi: ironbgp_types::AfiSafi::IPV4_UNICAST,
            forwarding_preserved: false,
        }],
    }];
    let mut bench = Bench::start(test_config()).await;
    let (dial, _) = bench.dial().await;
    let mut before = bench.connect(dial).await;
    say(&before, open(90, &gr));
    expect_keepalive(&mut before).await;
    say(&before, BgpMessage::Keepalive);
    bench.expect_established().await;
    let mut after = bench.incoming().await;
    // The session takes commands before it reads its peer, so the new
    // connection is staged when the old one ends.
    drop(before);
    let ended = bench.event().await;
    assert!(matches!(ended, SessionEvent::Terminated(_)), "{ended:?}");
    say(&after, open(90, &gr));
    expect_open(&mut after).await;
    expect_keepalive(&mut after).await;
    drop(after);
    let ended = Instant::now();
    assert_eq!(bench.dial().await.1 - ended, hold(1));
}

fn any_attempt() -> impl Strategy<Value = (Duplicate, Retained)> {
    (
        prop::sample::select(&EVERY_DUPLICATE[..]),
        prop_oneof![
            4 => Just(Retained::Fails),
            2 => Just(Retained::Flaps),
            1 => Just(Retained::StaysUp),
        ],
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Any sequence of attempts with a collision in each: the wait after each
    /// is that of the failed attempts since the last session that stayed up,
    /// whatever the collisions were.
    #[test]
    fn waits_follow_the_failed_attempts_alone(
        attempts in prop::collection::vec(any_attempt(), 1..12)
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut bench = Bench::start(test_config()).await;
            let mut failures = 0;
            let mut ended: Option<Instant> = None;
            for (duplicate, retained) in attempts {
                let (peer, dialled) = duplicate.resolve(&mut bench).await;
                if let Some(ended) = ended {
                    prop_assert_eq!(dialled - ended, hold(failures), "before {:?}", duplicate);
                    failures += 1;
                }
                if retained != Retained::Fails {
                    say(&peer, BgpMessage::Keepalive);
                    bench.expect_established().await;
                }
                if retained == Retained::StaysUp {
                    for _ in 0..3 {
                        tokio::time::sleep(20 * SECOND).await;
                        say(&peer, BgpMessage::Keepalive);
                    }
                    failures = 0;
                }
                drop(peer);
                if retained != Retained::Fails {
                    let event = bench.event().await;
                    prop_assert!(matches!(event, SessionEvent::Terminated(_)));
                }
                ended = Some(Instant::now());
            }
            Ok(())
        })?;
    }
}
